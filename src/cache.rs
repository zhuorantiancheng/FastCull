use eframe::egui;
use fastcull::{
    arw::ArwInfo,
    imaging::{self, Level},
    session::Session,
    xmp::{self, Values},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, RwLock},
    thread,
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Task {
    pub index: usize,
    pub level: Level,
    pub generation: u64,
}
pub struct Decoded {
    pub task: Task,
    pub result: Result<(ArwInfo, egui::ColorImage), String>,
    pub ms: f64,
}
pub struct Metadata {
    pub index: usize,
    version: u64,
    pub result: Result<Values, String>,
}
pub struct Indexed {
    pub index: usize,
    pub result: Result<ArwInfo, String>,
}
#[derive(Clone, Copy)]
struct MetaTask {
    index: usize,
    version: u64,
    retry: bool,
}
const MIB: usize = 1024 * 1024;

// CPU-side results awaiting a visible loupe, separate from the displayed
// texture cache and the RAW editor's linear frame.
fn full_budget() -> usize {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: valid writable buffer with the documented size.
        if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
            return match status.ullAvailPhys >> 30 {
                0..=3 => 96 * MIB,
                4..=7 => 256 * MIB,
                _ => 512 * MIB,
            };
        }
    }
    256 * MIB
}

struct Queue {
    reference: Option<usize>,
    tasks: Vec<Task>,
    pending: HashSet<Task>,
    idle_full: HashSet<usize>,
    results: Vec<Decoded>,
    full_sizes: BTreeMap<usize, [usize; 2]>,
    current: usize,
    forward: bool,
    full_budget: usize,
    generation: u64,
    stop: bool,
    meta: BTreeMap<usize, MetaTask>,
    metadata: Vec<Metadata>,
    versions: Vec<u64>,
    index_started: bool,
    index_tasks: BTreeSet<usize>,
    indexed: Vec<Indexed>,
}
impl Queue {
    fn new(count: usize) -> Self {
        Self {
            reference: None,
            tasks: Vec::new(),
            pending: HashSet::new(),
            idle_full: HashSet::new(),
            results: Vec::new(),
            full_sizes: BTreeMap::new(),
            current: 0,
            forward: true,
            full_budget: full_budget(),
            generation: 0,
            stop: false,
            meta: (0..count)
                .map(|index| {
                    (
                        index,
                        MetaTask {
                            index,
                            version: 0,
                            retry: false,
                        },
                    )
                })
                .collect(),
            metadata: Vec::new(),
            versions: vec![0; count],
            index_started: false,
            index_tasks: BTreeSet::new(),
            indexed: Vec::new(),
        }
    }
    fn navigate(&mut self, index: usize) {
        if index != self.current {
            self.forward = index > self.current;
        }
        self.full_budget = full_budget();
        self.current = index;
        self.generation = self.generation.wrapping_add(1);
        let idle = std::mem::take(&mut self.idle_full);
        // Keep useful queued neighbours as well as in-flight decodes.
        self.tasks.retain(|task| {
            let stale_warmup = task.level == Level::Full
                && idle.contains(&task.index)
                && task.index != index
                && Some(task.index) != self.reference;
            let keep = !stale_warmup
                && (task.index.abs_diff(index) <= 3 || Some(task.index) == self.reference);
            if !keep {
                self.pending.remove(task);
            }
            keep
        });
        self.results.retain(|d| {
            let keep = d.task.index.abs_diff(index) <= 3 || Some(d.task.index) == self.reference;
            if !keep {
                self.pending.remove(&d.task);
            }
            keep
        });
        self.trim_results();
    }
    fn publish(&mut self, decoded: Decoded) {
        if self.stop || !self.pending.contains(&decoded.task) {
            return;
        }
        if decoded.task.generation != self.generation
            && decoded.task.index.abs_diff(self.current) > 3
            && Some(decoded.task.index) != self.reference
        {
            self.pending.remove(&decoded.task);
            return;
        }
        self.results.push(decoded);
        self.trim_results();
    }
    fn request_intermediate(&mut self, parent: Task, edge: u32) -> bool {
        let level = Level::Fit(edge);
        if self.stop
            || !self.pending.contains(&parent)
            || !matches!(parent.level, Level::Fit(wanted) if wanted > edge)
            || (self.current != parent.index && self.reference != Some(parent.index))
            || self
                .pending
                .iter()
                .any(|t| t.index == parent.index && t.level == level)
        {
            return false;
        }
        // A different worker can paint the intermediate without delaying the
        // final fit. UI fit_edge_loaded prevents a late preview downgrading it.
        let task = Task { level, ..parent };
        self.pending.insert(task);
        self.tasks.push(task);
        true
    }
    fn decode_rank(&self, task: Task) -> (usize, bool, usize) {
        let (class, distance) = rank(task, self.current, self.reference);
        let behind = task.level == Level::Full
            && task.index != self.current
            && Some(task.index) != self.reference
            && (task.index > self.current) != self.forward;
        (class, behind, distance)
    }
    fn trim_results(&mut self) {
        // A 25.6 MP RGBA image alone exceeds the old shared 96 MiB cap.
        // Allow one oversized result per class so neither can starve.
        loop {
            let mut counts = [0usize; 2];
            let mut bytes = [0usize; 2];
            for d in &self.results {
                let group = usize::from(d.task.level == Level::Full);
                counts[group] += 1;
                bytes[group] += d
                    .result
                    .as_ref()
                    .map_or(0, |(_, p)| p.pixels.capacity() * 4);
            }
            let full = if counts[1] > 3 || (counts[1] > 1 && bytes[1] > self.full_budget) {
                true
            } else if counts[0] > 64 || (counts[0] > 1 && bytes[0] > 96 * MIB) {
                false
            } else {
                break;
            };
            let worst = self
                .results
                .iter()
                .enumerate()
                .filter(|(_, d)| (d.task.level == Level::Full) == full)
                .max_by_key(|(_, d)| self.decode_rank(d.task))
                .unwrap()
                .0;
            let removed = self.results.swap_remove(worst);
            self.pending.remove(&removed.task);
        }
    }
}
pub struct Pool {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    locations: Arc<Vec<RwLock<PathBuf>>>,
    metadata_workers: Vec<thread::JoinHandle<()>>,
}
// Serialize only the first probe for one photo, not independent photos. Failed
// probes remain retryable (unlike caching Result in OnceLock).
fn read_info(
    cache: &Mutex<Option<ArwInfo>>,
    path: &std::path::Path,
) -> anyhow::Result<(ArwInfo, bool)> {
    let mut cached = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(info) = cached.as_ref() {
        return Ok((info.clone(), false));
    }
    let info = ArwInfo::read(path)?;
    *cached = Some(info.clone());
    Ok((info, true))
}
/// `egui::Color32` is `#[repr(C)] [u8; 4]`, so an opaque RGBA8 buffer can be
/// moved instead of copied pixel by pixel (25 MP costs ~27 ms on the reference
/// machine). Pixel order, alpha and colour interpretation stay unchanged:
/// `Color32::from_rgba_premultiplied` is a plain byte constructor.
fn color_image(width: usize, height: usize, rgba: Vec<u8>) -> egui::ColorImage {
    if width == 0
        || height == 0
        || rgba.len() != width * height * 4
        || !rgba.capacity().is_multiple_of(4)
        || !(rgba.as_ptr() as usize).is_multiple_of(std::mem::align_of::<egui::Color32>())
    {
        return egui::ColorImage::from_rgba_premultiplied([width, height], &rgba);
    }
    let mut rgba = std::mem::ManuallyDrop::new(rgba);
    let len = rgba.len() / 4;
    let cap = rgba.capacity() / 4;
    // The block was allocated for `u8` (align 1). The Windows heap and the macOS
    // allocator return 16-byte aligned blocks and ignore the layout on release;
    // the alignment check above keeps the conversion itself from misaligning.
    let pixels =
        unsafe { Vec::from_raw_parts(rgba.as_mut_ptr().cast::<egui::Color32>(), len, cap) };
    egui::ColorImage::new([width, height], pixels)
}
fn priority(task: Task, current: usize) -> (usize, usize) {
    let class = match (task.index == current, task.level) {
        (true, Level::FastThumb) => 0,
        (true, Level::Fit(_)) => 1,
        (true, Level::Full) => 2,
        (true, Level::Thumb) => 3,
        (false, Level::FastThumb) => 4,
        (false, Level::Thumb) => 5,
        (false, Level::Fit(_)) => 6,
        (false, Level::Full) => 7,
    };
    (class, task.index.abs_diff(current))
}
fn rank(task: Task, current: usize, reference: Option<usize>) -> (usize, usize) {
    if Some(task.index) == reference && !matches!(task.level, Level::Thumb | Level::FastThumb) {
        (if task.level == Level::Full { 1 } else { 0 }, 1)
    } else {
        priority(task, current)
    }
}
fn eligible(worker: usize, task: &Task, queue: &Queue) -> bool {
    // Camera thumbnails are sub-millisecond work: any background worker may
    // pick them up so grid and filmstrip cells never wait behind a 100% decode.
    // Worker 0 stays reserved for the current photo's fit/full work.
    if task.level == Level::FastThumb {
        return worker != 0;
    }
    (worker != 0
        || (task.index == queue.current
            && task.level != Level::Thumb
            && !(task.level == Level::Full && queue.idle_full.contains(&task.index))))
        && (worker < 2 || task.level != Level::Full)
}
impl Pool {
    pub fn new(
        paths: Arc<Vec<PathBuf>>,
        ctx: egui::Context,
        session: Option<Arc<Session>>,
    ) -> Self {
        let paths: Arc<Vec<RwLock<PathBuf>>> =
            Arc::new(paths.iter().cloned().map(RwLock::new).collect());
        let queue = Arc::new((Mutex::new(Queue::new(paths.len())), Condvar::new()));
        let infos: Arc<Vec<Mutex<Option<ArwInfo>>>> =
            Arc::new((0..paths.len()).map(|_| Mutex::new(None)).collect());
        let count = thread::available_parallelism()
            .map_or(2, usize::from)
            // 12 workers measured ~4.5x the 1-worker thumbnail throughput and
            // 1.9x the old cap of 4; 16+ workers add nothing. Full-size work
            // stays limited to the first two workers, so the extra threads only
            // shorten grid/filmstrip and preview queues.
            .clamp(2, 12);
        for worker in 0..count {
            let (queue, paths, ctx, infos) =
                (queue.clone(), paths.clone(), ctx.clone(), infos.clone());
            thread::Builder::new()
                .name(format!("decode-{worker}"))
                .spawn(move || {
                    loop {
                        let task = {
                            let (lock, wake) = &*queue;
                            let mut q = lock.lock().unwrap();
                            loop {
                                if q.stop {
                                    return;
                                }
                                // Reserve one worker for CURRENT fit/full, not background prefetch.
                                let candidate = q
                                    .tasks
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, t)| eligible(worker, t, &q))
                                    .min_by_key(|(_, t)| q.decode_rank(**t))
                                    .map(|(i, _)| i);
                                if let Some(i) = candidate {
                                    break q.tasks.swap_remove(i);
                                }
                                q = wake.wait(q).unwrap();
                            }
                        };
                        let start = Instant::now();
                        // The context is only used to request a repaint; no UI
                        // state is changed inside the decoder's panic boundary.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || -> anyhow::Result<_> {
                                let path =
                                    paths[task.index].read().unwrap_or_else(|e| e.into_inner());
                                let (info, fresh) = read_info(&infos[task.index], &path)?;
                                // Before the first metadata result reaches the UI it cannot
                                // know the file has an icon. Publish it ahead of the 200px job.
                                if fresh
                                    && task.level == Level::Thumb
                                    && info.has_fast_thumb()
                                    && let Ok(p) =
                                        imaging::decode_level(&path, &info, Level::FastThumb)
                                {
                                    let icon = Task {
                                        level: Level::FastThumb,
                                        ..task
                                    };
                                    let mut q = queue.0.lock().unwrap();
                                    if !q.stop
                                        && q.pending.contains(&task)
                                        && q.pending.insert(icon)
                                    {
                                        q.publish(Decoded {
                                            task: icon,
                                            result: Ok((
                                                info.clone(),
                                                color_image(p.width, p.height, p.rgba),
                                            )),
                                            ms: start.elapsed().as_secs_f64() * 1000.,
                                        });
                                        drop(q);
                                        ctx.request_repaint();
                                    }
                                }
                                if matches!(task.level, Level::Fit(_))
                                    && let Some(edge) = info.native_fit_edge(&path)
                                    && queue.0.lock().unwrap().request_intermediate(task, edge)
                                {
                                    queue.1.notify_all();
                                }
                                let p = imaging::decode_level_with_geometry(
                                    &path,
                                    &info,
                                    task.level,
                                    &mut |size| {
                                        if task.level == Level::Full {
                                            let mut q = queue.0.lock().unwrap();
                                            if !q.stop && q.pending.contains(&task) {
                                                q.full_sizes.insert(task.index, size);
                                            }
                                            drop(q);
                                            ctx.request_repaint();
                                        }
                                    },
                                )?;
                                // All supported camera/JPEG decoders return opaque
                                // RGBA. Hand the buffer over without rewriting it:
                                // a 25 MP copy costs ~27 ms per 100% view.
                                let color = color_image(p.width, p.height, p.rgba);
                                Ok((info, color))
                            },
                        ))
                        .map_err(|_| "JPEG worker panicked".to_owned())
                        .and_then(|r| r.map_err(|e| format!("{e:#}")));
                        let mut q = queue.0.lock().unwrap();
                        q.publish(Decoded {
                            task,
                            result,
                            ms: start.elapsed().as_secs_f64() * 1000.,
                        });
                        drop(q);
                        ctx.request_repaint();
                    }
                })
                .expect("spawn decoder");
        }
        let (index_queue, index_paths, index_ctx) = (queue.clone(), paths.clone(), ctx.clone());
        thread::Builder::new()
            .name("capture-index".into())
            .spawn(move || {
                loop {
                    let index = {
                        let (lock, wake) = &*index_queue;
                        let mut q = lock.lock().unwrap();
                        loop {
                            if q.stop {
                                return;
                            }
                            if !q.index_tasks.is_empty() {
                                let current = q.current;
                                break if q.index_tasks.remove(&current) {
                                    current
                                } else {
                                    q.index_tasks.pop_first().unwrap()
                                };
                            }
                            q = wake.wait(q).unwrap();
                        }
                    };
                    let result = std::panic::catch_unwind(|| -> anyhow::Result<ArwInfo> {
                        let path = index_paths[index].read().unwrap_or_else(|e| e.into_inner());
                        read_info(&infos[index], &path).map(|(info, _)| info)
                    })
                    .map_err(|_| "capture index panicked".to_owned())
                    .and_then(|v| v.map_err(|e| format!("{e:#}")));
                    index_queue
                        .0
                        .lock()
                        .unwrap()
                        .indexed
                        .push(Indexed { index, result });
                    index_ctx.request_repaint();
                }
            })
            .expect("spawn capture index");
        let mut metadata_workers = Vec::new();
        for worker in 0..count.min(4) {
            let (meta_queue, meta_ctx, meta_paths, session) =
                (queue.clone(), ctx.clone(), paths.clone(), session.clone());
            let metadata_worker = thread::Builder::new()
                .name(format!("photo-metadata-{worker}"))
                .spawn(move || {
                    let start = Instant::now();
                    loop {
                        let task = {
                            let (lock, wake) = &*meta_queue;
                            let mut q = lock.lock().unwrap();
                            loop {
                                if !q.meta.is_empty() {
                                    let current = q.current;
                                    break q
                                        .meta
                                        .remove(&current)
                                        .unwrap_or_else(|| q.meta.pop_first().unwrap().1);
                                }
                                if q.stop {
                                    return;
                                }
                                q = wake.wait(q).unwrap();
                            }
                        };
                        let result = std::panic::catch_unwind(|| -> anyhow::Result<Values> {
                            let path = meta_paths[task.index]
                                .read()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(session) = &session {
                                (if task.retry {
                                    session.retry(task.index)
                                } else {
                                    session.initialize(task.index)
                                })
                                .map_err(anyhow::Error::msg)?;
                            }
                            xmp::read(&path)
                        })
                        .map_err(|_| "metadata worker panicked".into())
                        .and_then(|r| r.map_err(|e| format!("{e:#}")));
                        let mut q = meta_queue.0.lock().unwrap();
                        if q.versions[task.index] == task.version {
                            q.metadata.push(Metadata {
                                index: task.index,
                                version: task.version,
                                result,
                            });
                        }
                        if q.meta.is_empty()
                            && let Some(s) = &session
                        {
                            let stats = s.stats();
                            log::info!(
                                "LR state complete {:.1}ms wrote={} kept={} error={}",
                                start.elapsed().as_secs_f64() * 1000.,
                                stats.wrote,
                                stats.kept,
                                stats.error
                            );
                        }
                        drop(q);
                        meta_ctx.request_repaint();
                    }
                })
                .expect("spawn metadata worker");
            metadata_workers.push(metadata_worker);
        }
        Self {
            queue,
            locations: paths,
            metadata_workers,
        }
    }
    pub fn locations(&self) -> Arc<Vec<RwLock<PathBuf>>> {
        self.locations.clone()
    }
    pub fn write_xmp(&self, index: usize, updates: &xmp::Updates) -> anyhow::Result<()> {
        let path = self.locations[index]
            .read()
            .unwrap_or_else(|e| e.into_inner());
        write_xmp(&path, updates)
    }
    pub fn navigate(&self, index: usize) {
        self.queue.0.lock().unwrap().navigate(index);
        self.queue.1.notify_all();
    }
    pub fn cancel(&self, index: usize) {
        let mut q = self.queue.0.lock().unwrap();
        q.tasks.retain(|t| t.index != index);
        q.pending.retain(|t| t.index != index);
        q.results.retain(|d| d.task.index != index);
    }
    pub fn reference(&self, index: Option<usize>) {
        self.queue.0.lock().unwrap().reference = index;
    }
    pub fn start_index(&self) {
        let mut q = self.queue.0.lock().unwrap();
        if !q.index_started {
            q.index_started = true;
            q.index_tasks = (0..q.versions.len()).collect();
            self.queue.1.notify_all();
        }
    }
    pub fn take_indexed(&self) -> Vec<Indexed> {
        std::mem::take(&mut self.queue.0.lock().unwrap().indexed)
    }
    pub fn request(&self, index: usize, level: Level) {
        self.enqueue(index, level, false);
    }
    pub fn warm_full(&self, index: usize) {
        self.enqueue(index, Level::Full, true);
    }
    /// For Sony's separate medium and large JPEGs start preparing the loupe
    /// after a short pause. Keep the slower policy under memory pressure.
    pub fn warm_delay(
        &self,
        path: &std::path::Path,
        info: Option<&ArwInfo>,
    ) -> std::time::Duration {
        let early = path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("arw"))
            && info.is_some_and(|i| {
                i.raw_size.is_none()
                    && i.jpeg.offset != i.preview.offset
                    && i.image_size.is_some_and(|(w, h)| {
                        u64::from(w) * u64::from(h) * 4
                            <= self.queue.0.lock().unwrap().full_budget as u64
                    })
            });
        std::time::Duration::from_millis(if early { 100 } else { 300 })
    }
    pub fn loupe_offsets(&self, frame_bytes: Option<usize>) -> &'static [isize] {
        let budget = self.queue.0.lock().unwrap().full_budget;
        loupe_offsets(budget, frame_bytes)
    }
    #[cfg(any(windows, target_os = "macos"))]
    pub fn raw_cache_budget(&self, discrete: bool) -> usize {
        // Only offscreen RAW pixels. The preview pool refreshes the host
        // memory tier on navigation. Leave room for the visible frame(s).
        let tier = self.queue.0.lock().unwrap().full_budget;
        match (discrete, tier / MIB) {
            (_, 0..=96) => 0,
            (true, 512..) => 1536 * MIB,
            (true, _) => 1024 * MIB,
            (false, _) => 512 * MIB,
        }
    }
    fn enqueue(&self, index: usize, level: Level, idle: bool) {
        let mut q = self.queue.0.lock().unwrap();
        if level == Level::Full {
            if idle {
                q.idle_full.insert(index);
            } else {
                q.idle_full.remove(&index);
            }
        }
        let t = Task {
            index,
            level,
            generation: q.generation,
        };
        if !q
            .pending
            .iter()
            .any(|p| p.index == index && p.level == level)
        {
            q.pending.insert(t);
            q.tasks.push(t);
            self.queue.1.notify_all();
        }
    }
    #[cfg(test)]
    pub fn take_decoded(&self) -> Option<Decoded> {
        self.take_decoded_matching(|_| true)
    }
    /// Keep predecoded full images on the CPU until a visible loupe needs them.
    /// Uploading neighbour/warm textures can otherwise stall navigation for a
    /// whole large RAW texture even though it is never drawn in that frame.
    pub fn take_decoded_for(&self, full_indices: &[usize]) -> Option<Decoded> {
        self.take_decoded_matching(|task| {
            task.level != Level::Full || full_indices.contains(&task.index)
        })
    }
    fn take_decoded_matching(&self, accept: impl Fn(&Task) -> bool) -> Option<Decoded> {
        let mut q = self.queue.0.lock().unwrap();
        let i = q
            .results
            .iter()
            .enumerate()
            .filter(|(_, d)| accept(&d.task))
            .min_by_key(|(_, d)| rank(d.task, q.current, q.reference))?
            .0;
        let d = q.results.swap_remove(i);
        q.pending.remove(&d.task);
        Some(d)
    }
    pub fn take_full_sizes(&self) -> BTreeMap<usize, [usize; 2]> {
        std::mem::take(&mut self.queue.0.lock().unwrap().full_sizes)
    }
    pub fn take_metadata(&self) -> Vec<Metadata> {
        let mut q = self.queue.0.lock().unwrap();
        let results = std::mem::take(&mut q.metadata);
        results
            .into_iter()
            .filter(|m| m.version == q.versions[m.index])
            .collect()
    }
    pub fn retry_metadata(&self, index: usize) {
        let mut q = self.queue.0.lock().unwrap();
        q.versions[index] += 1;
        let version = q.versions[index];
        q.meta.insert(
            index,
            MetaTask {
                index,
                version,
                retry: true,
            },
        );
        self.queue.1.notify_all();
    }
    #[cfg(test)]
    pub fn requested(&self, index: usize, level: Level) -> bool {
        self.queue
            .0
            .lock()
            .unwrap()
            .pending
            .iter()
            .any(|t| t.index == index && t.level == level)
    }
}

// Until the current texture is ready, don't start extra speculative work.
// The actual results are still bounded separately for mixed camera sizes.
fn loupe_offsets(budget: usize, frame_bytes: Option<usize>) -> &'static [isize] {
    match frame_bytes {
        Some(n) if n > 0 && n <= budget / 3 => &[1, 2, -1],
        Some(n) if n > budget / 2 => &[1],
        _ => &[1, -1],
    }
}

pub(crate) fn write_xmp(path: &std::path::Path, updates: &xmp::Updates) -> anyhow::Result<()> {
    // Adobe or the metadata worker can briefly hold the sidecar open.
    for _ in 0..3 {
        if xmp::write(path, updates).is_ok() {
            return Ok(());
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    xmp::write(path, updates).map(|_| ())
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.queue.0.lock().unwrap().stop = true;
        self.queue.1.notify_all();
        // Preserve all LR initialization even if the user closes immediately.
        for worker in self.metadata_workers.drain(..) {
            let _ = worker.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quick_sony_warmup_respects_budget_and_drops_stale_work() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.jpg");
        let mut info = ArwInfo::read(&path).unwrap();
        info.preview.offset = 20;
        info.image_size = Some((6192, 4128));
        let pool = Pool {
            queue: Arc::new((Mutex::new(Queue::new(3)), Condvar::new())),
            locations: Arc::new(Vec::new()),
            metadata_workers: Vec::new(),
        };
        let arw = path.with_extension("ArW");
        pool.queue.0.lock().unwrap().full_budget = 512 * MIB;
        assert_eq!(pool.warm_delay(&arw, Some(&info)).as_millis(), 100);
        assert_eq!(pool.warm_delay(&path, Some(&info)).as_millis(), 300);
        pool.queue.0.lock().unwrap().full_budget = 96 * MIB;
        assert_eq!(pool.warm_delay(&arw, Some(&info)).as_millis(), 300);
        pool.warm_full(0);
        pool.request(2, Level::Full);
        pool.navigate(1);
        assert!(!pool.requested(0, Level::Full));
        assert!(pool.requested(2, Level::Full));
    }
    #[test]
    fn intermediate_fit_is_visible_only_and_cannot_complete_the_larger_request() {
        let mut q = Queue::new(5);
        let parent = result(1, Level::Fit(2560), 0).task;
        q.pending.insert(parent);
        assert!(!q.request_intermediate(parent, 1620));
        q.reference = Some(1);
        assert!(!q.request_intermediate(parent, 2560));
        assert!(q.request_intermediate(parent, 1620));
        assert!(!q.request_intermediate(parent, 1620));
        let small = q.tasks.pop().unwrap();
        assert_eq!(small.level, Level::Fit(1620));
        assert!(!q.request_intermediate(small, 1620));
        assert!(q.pending.remove(&small));
        assert!(q.pending.remove(&parent));
        assert!(!q.request_intermediate(parent, 1620));
    }
    #[test]
    fn warm_full_waits_for_loupe_without_blocking_previews_or_redecoding() {
        let mut q = Queue::new(3);
        for (i, level) in [(0, Level::Full), (1, Level::Full), (2, Level::Thumb)] {
            let d = result(i, level, 0);
            q.pending.insert(d.task);
            q.publish(d);
        }
        let pool = Pool {
            queue: Arc::new((Mutex::new(q), Condvar::new())),
            locations: Arc::new(Vec::new()),
            metadata_workers: Vec::new(),
        };
        assert_eq!(pool.take_decoded_for(&[]).unwrap().task.level, Level::Thumb);
        assert!(pool.take_decoded_for(&[]).is_none());
        pool.warm_full(0);
        assert!(
            pool.queue.0.lock().unwrap().tasks.is_empty(),
            "ready warm pixels must not be decoded twice"
        );
        assert_eq!(pool.take_decoded_for(&[1]).unwrap().task.index, 1);
        assert!(pool.requested(0, Level::Full));
        assert_eq!(pool.take_decoded_for(&[0]).unwrap().task.index, 0);
        assert!(!pool.requested(0, Level::Full));
    }
    #[test]
    fn parallel_thumbnail_batch_survives_a_busy_ui_frame() {
        let mut q = Queue::new(32);
        for index in 0..32 {
            let decoded = result(index, Level::Thumb, 0);
            q.pending.insert(decoded.task);
            q.publish(decoded);
        }
        assert_eq!(
            q.results.len(),
            32,
            "completed small previews must not be thrown away while the UI is busy"
        );
    }
    #[test]
    fn navigation_keeps_useful_queued_preloads_and_cancels_distant_work() {
        let mut q = Queue::new(12);
        let next = result(1, Level::Fit(1600), 0).task;
        let far = result(10, Level::Fit(1600), 0).task;
        q.tasks.extend([next, far]);
        q.pending.extend([next, far]);
        q.navigate(1);
        assert_eq!(q.tasks, [next]);
        assert!(q.pending.contains(&next));
        assert!(!q.pending.contains(&far));
    }
    #[test]
    fn color_image_reuses_the_rgba_buffer_without_changing_pixels() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|v| (v * 37) as u8).collect();
        let expected = egui::ColorImage::from_rgba_premultiplied([3, 2], &rgba);
        let actual = color_image(3, 2, rgba);
        assert_eq!(actual.size, [3, 2]);
        assert_eq!(actual.source_size, expected.source_size);
        assert_eq!(actual.pixels, expected.pixels);
    }
    #[test]
    fn color_image_falls_back_for_empty_images() {
        let actual = color_image(0, 0, Vec::new());
        assert!(actual.pixels.is_empty());
    }
    #[test]
    fn camera_thumb_precedes_preview_and_ignores_the_foreground_worker() {
        let fast = Task {
            index: 8,
            level: Level::FastThumb,
            generation: 0,
        };
        let thumb = Task {
            index: 8,
            level: Level::Thumb,
            generation: 0,
        };
        assert!(priority(fast, 8) < priority(thumb, 8));
        // Worker 0 stays reserved for the current photo's fit/full decode.
        assert!(!eligible(0, &fast, &Queue::new(10)));
        assert!(eligible(1, &fast, &Queue::new(10)));
    }
    #[test]
    fn fit_worker_delivers_source_dimensions_with_rounded_preview() {
        let paths = Arc::new(vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.jpg"),
        ]);
        let pool = Pool::new(paths, egui::Context::default(), None);
        pool.request(0, Level::Fit(7));
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        let decoded = loop {
            if let Some(value) = pool.take_decoded() {
                break value;
            }
            assert!(Instant::now() < deadline, "fit decoder did not finish");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let (info, pixels) = decoded.result.unwrap();
        assert_eq!(info.image_size, Some((16, 12)));
        assert_eq!(pixels.size, [7, 5]);
        assert!(
            pool.take_full_sizes().is_empty(),
            "fit must not claim it decoded full resolution"
        );
    }
    #[test]
    fn worker_publishes_actual_full_geometry_before_pixels_are_consumed() {
        let paths = Arc::new(vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.jpg"),
        ]);
        let pool = Pool::new(paths, egui::Context::default(), None);
        pool.request(0, Level::Full);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        let decoded = loop {
            if let Some(value) = pool.take_decoded() {
                break value;
            }
            assert!(Instant::now() < deadline, "decoder did not finish");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let (_, pixels) = decoded.result.unwrap();
        assert_eq!(pool.take_full_sizes().get(&0), Some(&pixels.size));
    }
    fn tiny_arw(path: &std::path::Path) {
        let jpeg = include_bytes!("../tests/fixtures/tiny.jpg");
        let mut raw = vec![0u8; 64];
        raw[..8].copy_from_slice(&[b'I', b'I', 42, 0, 8, 0, 0, 0]);
        raw[8..10].copy_from_slice(&2u16.to_le_bytes());
        for (n, tag, value) in [(0, 0x0201u16, 64u32), (1, 0x0202u16, jpeg.len() as u32)] {
            let o = 10 + n * 12;
            raw[o..o + 2].copy_from_slice(&tag.to_le_bytes());
            raw[o + 2..o + 4].copy_from_slice(&4u16.to_le_bytes());
            raw[o + 4..o + 8].copy_from_slice(&1u32.to_le_bytes());
            raw[o + 8..o + 12].copy_from_slice(&value.to_le_bytes());
        }
        raw.extend_from_slice(jpeg);
        std::fs::write(path, raw).unwrap();
    }
    #[test]
    fn move_queue_serializes_file_access_and_decoder_and_rating_use_relocated_path() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("one.ARW");
        tiny_arw(&raw);
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let paths = Arc::new(vec![raw.clone()]);
        let ctx = egui::Context::default();
        let pool = Pool::new(paths.clone(), ctx.clone(), None);
        let mut mover =
            crate::move_jobs::Mover::new(pool.locations(), ctx, dir.path().join("journal"));
        mover
            .enqueue(fastcull::relocating::prepare(&paths, &[0], &target).unwrap())
            .unwrap();
        pool.start_index();
        pool.request(0, Level::Full);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut decoded = false;
        while !decoded || mover.jobs > 0 {
            if let Some(d) = pool.take_decoded() {
                assert!(d.result.is_ok(), "{:?}", d.result.err());
                decoded = true;
            }
            for event in mover.take() {
                if let crate::move_jobs::Event::Finished { error, .. } = event {
                    assert!(error.is_none(), "{error:?}");
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(std::time::Duration::from_millis(2));
        }
        pool.write_xmp(
            0,
            &xmp::Updates {
                rating: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(xmp::read(&target.join("one.ARW")).unwrap().rating, Some(5));
        assert!(!raw.exists());
        assert!(!raw.with_extension("xmp").exists());
    }
    #[test]
    fn invalid_sidecar_does_not_prevent_image_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.ARW");
        tiny_arw(&path);
        std::fs::write(path.with_extension("xmp"), "<broken>").unwrap();
        let session = Arc::new(Session::new(vec![fastcull::state::Item {
            path: path.clone(),
            updates: fastcull::xmp::Updates {
                rating: Some(3),
                ..Default::default()
            },
        }]));
        let pool = Pool::new(
            Arc::new(vec![path]),
            egui::Context::default(),
            Some(session),
        );
        pool.request(0, Level::Full);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Some(d) = pool.take_decoded() {
                assert!(d.result.is_ok(), "{:?}", d.result.err());
                break;
            }
            assert!(Instant::now() < deadline, "image decode timed out");
            thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    fn result(index: usize, level: Level, generation: u64) -> Decoded {
        Decoded {
            task: Task {
                index,
                level,
                generation,
            },
            result: Err("fixture".into()),
            ms: 0.,
        }
    }
    fn publish_pixels(q: &mut Queue, index: usize, level: Level) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.jpg");
        let mut d = result(index, level, q.generation);
        d.result = Ok((
            ArwInfo::read(&path).unwrap(),
            egui::ColorImage::filled([8, 8], egui::Color32::WHITE),
        ));
        q.pending.insert(d.task);
        q.publish(d);
    }
    #[test]
    fn oversized_full_and_thumbnail_can_wait_together_in_either_order() {
        for levels in [[Level::Full, Level::Thumb], [Level::Thumb, Level::Full]] {
            let mut q = Queue::new(2);
            q.full_budget = 1;
            for level in levels {
                publish_pixels(&mut q, usize::from(level == Level::Full), level);
            }
            assert_eq!(q.results.len(), 2);
            assert_eq!(q.pending.len(), 2);
        }
    }
    #[test]
    fn full_budget_follows_direction_and_preserves_foreground() {
        let mut q = Queue::new(8);
        for (current, ahead, behind) in [(4, 5, 3), (3, 2, 4)] {
            q.navigate(current);
            q.full_budget = 8 * 8 * 4;
            publish_pixels(&mut q, ahead, Level::Full);
            publish_pixels(&mut q, behind, Level::Full);
            assert_eq!(q.results.len(), 1);
            assert_eq!(q.results[0].task.index, ahead);
            assert!(!q.pending.iter().any(|t| t.index == behind));
            publish_pixels(&mut q, current, Level::Full);
            assert_eq!(q.results[0].task.index, current);
            q.pending.clear();
            q.results.clear();
        }
    }
    #[test]
    fn loupe_lookahead_is_bounded_by_frame_cost() {
        assert_eq!(loupe_offsets(512 * MIB, None), &[1, -1]);
        assert_eq!(loupe_offsets(512 * MIB, Some(100 * MIB)), &[1, 2, -1]);
        assert_eq!(loupe_offsets(512 * MIB, Some(233 * MIB)), &[1, -1]);
        assert_eq!(loupe_offsets(96 * MIB, Some(100 * MIB)), &[1]);
    }
    #[test]
    fn full_batch_protects_reference_and_drops_old_pending_keys() {
        let mut q = Queue::new(8);
        q.navigate(3);
        q.reference = Some(0);
        for i in [0, 2, 3, 4] {
            publish_pixels(&mut q, i, Level::Full);
        }
        assert_eq!(q.results.len(), 3);
        assert_eq!(q.pending.len(), 3);
        assert!(!q.pending.iter().any(|t| t.index == 2));
    }
    #[test]
    fn stale_results_cannot_block_latest_current_photo() {
        let mut q = Queue::new(10);
        let stale = result(0, Level::Full, 0);
        q.pending.insert(stale.task);
        q.navigate(5);
        q.publish(stale);
        assert!(q.results.is_empty());
        let current = result(5, Level::Full, 1);
        q.pending.insert(current.task);
        q.publish(current);
        for i in 0..10 {
            let thumbnail = result(i, Level::Thumb, 1);
            q.pending.insert(thumbnail.task);
            q.publish(thumbnail);
        }
        assert!(q.results.len() <= 64);
        assert!(
            q.results
                .iter()
                .any(|d| d.task.index == 5 && d.task.level == Level::Full)
        );
    }
    #[test]
    fn navigation_reuses_inflight_next_photo_and_ready_neighbours() {
        let mut q = Queue::new(20);
        let next = result(1, Level::Full, 0);
        q.pending.insert(next.task);
        let ready = result(2, Level::Fit(2560), 0);
        q.pending.insert(ready.task);
        q.publish(ready);
        q.navigate(1);
        q.publish(next);
        assert_eq!(q.results.len(), 2);
        assert!(
            q.pending
                .iter()
                .any(|t| t.index == 1 && t.level == Level::Full)
        );
        q.navigate(19);
        assert!(q.results.is_empty());
        assert!(q.pending.is_empty());
    }
    #[test]
    fn cancelled_inflight_result_cannot_overwrite_retry() {
        let mut q = Queue::new(1);
        let old = result(0, Level::Full, 0);
        q.pending.insert(old.task);
        q.pending.clear();
        q.navigate(0);
        q.publish(old);
        assert!(q.results.is_empty());
    }
    #[test]
    fn idle_full_never_occupies_the_reserved_foreground_worker() {
        let mut q = Queue::new(2);
        q.idle_full.insert(0);
        let full = result(0, Level::Full, 0).task;
        assert!(!eligible(0, &full, &q));
        assert!(eligible(1, &full, &q));
        assert!(!eligible(2, &full, &q));
        assert!(eligible(0, &result(0, Level::Fit(1024), 0).task, &q));
        q.idle_full.remove(&0);
        assert!(eligible(0, &full, &q));
    }
    #[test]
    fn main_preview_precedes_background_full_and_visible_thumbs() {
        assert!(
            priority(
                Task {
                    index: 8,
                    level: Level::Fit(2560),
                    generation: 0
                },
                8
            ) < priority(
                Task {
                    index: 9,
                    level: Level::Full,
                    generation: 0
                },
                8
            )
        );
        assert!(
            priority(
                Task {
                    index: 9,
                    level: Level::Thumb,
                    generation: 0
                },
                8
            ) < priority(
                Task {
                    index: 9,
                    level: Level::Full,
                    generation: 0
                },
                8
            )
        );
    }
}

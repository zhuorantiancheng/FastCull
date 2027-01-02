//! One decode in flight. Visible scenes take priority over bounded, in-memory
//! preloads and recent results. Never queue work for the entire strip.
use crate::raw_preview::{LinearImage, LinearTexture, Preview, Settings};
use anyhow::{Result, ensure};
use eframe::egui;
use fastcull::{local_raw, xmp};
#[path = "cull_alignment.rs"]
mod alignment;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const SETTLE: Duration = Duration::from_millis(75);
const SCROLL_SETTLE: Duration = Duration::from_millis(160);
const MAX_CACHED: usize = 4;

type Stamp = (u64, std::time::SystemTime);
fn stamp(path: &std::path::Path) -> std::io::Result<Stamp> {
    let m = std::fs::metadata(path)?;
    Ok((m.len(), m.modified()?))
}
fn sidecar(path: &std::path::Path) -> std::io::Result<Option<Stamp>> {
    match stamp(&path.with_extension("xmp")) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub index: usize,
    pub path: PathBuf,
    pub balance: Option<xmp::WhiteBalance>,
    pub edge: u32,
}

pub const FULL_LIMIT: u64 = 60_000_000;
impl Target {
    pub fn estimated_bytes(&self, pixels: u64) -> Option<usize> {
        // Never speculate on unknown dimensions or a full-size panorama.
        // A fit request always has a known upper bound.
        let pixels = if self.edge == 0 {
            pixels
        } else {
            pixels.min(u64::from(self.edge).pow(2))
        };
        (1..=FULL_LIMIT)
            .contains(&pixels)
            .then(|| pixels as usize * std::mem::size_of::<[f32; 4]>())
    }
}

/// Prioritize the next visible frame, a reversal, then a second forward step.
/// Don't clamp at either end or count filtered-out photos against the budget.
pub fn preload_targets(
    visible: &[usize],
    current: usize,
    direction: isize,
    mut bytes: usize,
    target: impl Fn(usize) -> Option<(Target, u64)>,
) -> Vec<Target> {
    let mut result = Vec::new();
    let Some(at) = visible.iter().position(|&index| index == current) else {
        return result;
    };
    for offset in [1, -1, 2] {
        if let Some(pos) = at.checked_add_signed(direction * offset)
            && let Some(&i) = visible.get(pos)
            && let Some((frame, pixels)) = target(i)
            && let Some(size) = frame.estimated_bytes(pixels)
            && size <= bytes
        {
            result.push(frame);
            bytes -= size;
        }
    }
    result
}

pub struct Scene {
    pub texture: Arc<LinearTexture>,
    pub full: bool,
    pub exposure_limit: Option<i32>,
    pub modern_tone: bool,
    settings: Settings,
    source: Stamp,
    sidecar: Option<Stamp>,
}

impl Scene {
    fn current(&self, target: &Target) -> bool {
        stamp(&target.path).is_ok_and(|s| s == self.source)
            && sidecar(&target.path).is_ok_and(|s| s == self.sidecar)
    }
    pub fn display(&self, exposure: Option<i32>, basic: xmp::BasicAdjustments) -> Settings {
        // The scene is linear. These absolute values replace the packet
        // defaults on each draw, including an explicit reset to zero.
        let mut settings = apply_exposure(self.settings, exposure);
        for (i, control) in xmp::BasicControl::ALL.into_iter().enumerate() {
            if let Some(value) = basic.get(control) {
                settings.basic[i] = value as f32 / 100.;
            }
        }
        settings
    }
    pub fn saved_metadata(&mut self, path: &std::path::Path, updates: &xmp::Updates) {
        self.settings = self.display(updates.exposure, updates.basic);
        if let Ok(new) = sidecar(path) {
            self.sidecar = new;
        }
        // DNG grading can also update embedded XMP. A regular RAW's
        // source stamp must never change through a sidecar write.
        if (updates.rating.is_some() || updates.flag.is_some())
            && fastcull::formats::is_dng(path)
            && let Ok(new) = stamp(path)
        {
            self.source = new;
        }
    }
}

fn apply_exposure(mut settings: Settings, exposure: Option<i32>) -> Settings {
    if let Some(ev) = exposure {
        settings.exposure = (f64::from(ev) / 1_000_000.) as f32;
    }
    settings
}

fn develop(
    target: &Target,
    preview: &Preview,
    stop: &AtomicBool,
    guide: Option<egui::TextureId>,
) -> Result<Scene> {
    let cancelled = || stop.load(Ordering::Acquire);
    let before = stamp(&target.path)?;
    let xmp_before = sidecar(&target.path)?;
    let packet = crate::raw_editor::initial_packet(&target.path)?;
    let values = xmp::parse_values(&packet)?;
    let exposure_limit = xmp::exposure_range(&packet).ok().map(|r| *r.end());
    let modern_tone = xmp::basic_range(&packet, xmp::BasicControl::Highlights).is_ok();
    ensure!(!cancelled(), "已切换照片");
    let rendered = local_raw::render_culling_scene(
        &local_raw::SceneRequest {
            source: target.path.clone(),
            xmp: packet,
            max_edge: target.edge,
        },
        target.balance,
        &cancelled,
    )?;
    ensure!(
        !cancelled() && stamp(&target.path)? == before,
        "显影期间原片已更改"
    );
    let (image, _) = LinearImage::from_frame(rendered.frame);
    let mut settings = apply_exposure(
        Settings {
            basic: xmp::BasicControl::ALL
                .map(|c| values.basic.get(c).unwrap_or_default() as f32 / 100.),
            ..Default::default()
        },
        values.exposure,
    );
    let texture = preview.prepare_linear(image).map_err(anyhow::Error::msg)?;
    let started = Instant::now();
    if !cancelled()
        && let Some(samples) = preview.cull_samples(&texture)
        && !cancelled()
    {
        let size = texture.size_vec2();
        let reference = guide
            .and_then(|id| preview.preview_guide(id))
            .or_else(|| fastcull::imaging::culling_guide(&target.path));
        ensure!(!cancelled(), "已切换照片");
        let crop = values
            .crop
            .filter(|_| fastcull::formats::is_dng(&target.path));
        settings.cull = alignment::measure(reference, size, crop, &samples);
        log::info!(
            "cull RAW radial_noise={:?} analysis_ms={:.2}",
            settings.cull,
            started.elapsed().as_secs_f64() * 1000.
        );
    }
    ensure!(
        !cancelled() && stamp(&target.path)? == before,
        "显影已取消或原片已更改"
    );
    Ok(Scene {
        texture,
        full: target.edge == 0,
        exposure_limit,
        modern_tone,
        settings,
        source: before,
        sidecar: xmp_before,
    })
}

type Outcome = Result<Scene, String>;
struct Slot {
    target: Target,
    since: Instant,
    result: Option<Outcome>,
    speculative: bool,
}
struct Job {
    target: Target,
    stop: Arc<AtomicBool>,
    receive: mpsc::Receiver<Outcome>,
    speculative: bool,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub struct Scenes {
    slots: Vec<Slot>,
    job: Option<Job>,
    changed: Vec<usize>,
    warmed: bool,
    last: Option<(usize, Instant)>,
    scrolling: bool,
}
impl Scenes {
    pub fn take_changed(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.changed)
    }
    pub fn ready(&self, target: &Target) -> bool {
        self.slots
            .iter()
            .any(|s| s.target == *target && matches!(s.result, Some(Ok(_))))
    }
    pub fn running(&self, target: &Target) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.target == *target && !job.stop.load(Ordering::Acquire))
    }
    pub fn pending(&self, index: usize) -> bool {
        self.slots
            .iter()
            .any(|s| !s.speculative && s.target.index == index && s.result.is_none())
    }
    pub fn neighbor_ready(&self, index: usize) -> bool {
        self.slots
            .iter()
            .any(|s| s.target.index == index && s.speculative && matches!(s.result, Some(Ok(_))))
    }
    pub fn get(&self, index: usize) -> Option<&Scene> {
        self.slots
            .iter()
            .find(|s| !s.speculative && s.target.index == index)?
            .result
            .as_ref()?
            .as_ref()
            .ok()
    }
    // Check both stamps *before* saving, so a subsequent local edit cannot
    // bless an already stale frame. Exposure and basic tone are display-only.
    pub fn before_save(
        &mut self,
        index: usize,
        path: &std::path::Path,
        updates: &xmp::Updates,
    ) -> Option<&mut Scene> {
        if updates.white_balance.is_some()
            || updates.camera_profile.is_some()
            || updates.crop.is_some()
        {
            return None;
        }
        let slot = self
            .slots
            .iter_mut()
            .find(|s| !s.speculative && s.target.index == index && s.target.path == path)?;
        let scene = slot.result.as_mut()?.as_mut().ok()?;
        scene.current(&slot.target).then_some(scene)
    }
    pub fn status(&self, index: usize, zoom: bool) -> Option<&'static str> {
        let slot = self
            .slots
            .iter()
            .find(|s| !s.speculative && s.target.index == index)?;
        Some(match &slot.result {
            Some(Ok(scene)) if scene.full => "RAW 已显影",
            Some(Ok(_)) if zoom => "100% 原预览",
            Some(Ok(_)) => "RAW 适屏",
            Some(Err(_)) => "原预览 · RAW 失败，按 R 重试",
            None if self
                .job
                .as_ref()
                .is_some_and(|job| job.target == slot.target) =>
            {
                "预览 · RAW 显影中"
            }
            None => "快速预览",
        })
    }
    pub fn invalidate(&mut self, index: usize) {
        self.slots.retain(|s| s.target.index != index);
        if let Some(job) = &self.job
            && job.target.index == index
        {
            job.stop.store(true, Ordering::Release);
        }
    }
    fn retain(&mut self, wanted: &[Target], now: Instant) {
        if let Some(job) = &self.job
            && !wanted.contains(&job.target)
        {
            job.stop.store(true, Ordering::Release);
        }
        // Keep completed frames when they leave the viewport. A failed or
        // unfinished job outside the plan must never turn into pending work.
        self.slots
            .retain(|s| wanted.contains(&s.target) || matches!(s.result, Some(Ok(_))));
        for target in wanted {
            if !self.slots.iter().any(|s| s.target == *target) {
                self.slots.push(Slot {
                    target: target.clone(),
                    since: now,
                    result: None,
                    speculative: false,
                });
            }
        }
    }
    fn trim(&mut self, neighbors: &[Target], mut bytes: usize) {
        let mut left = MAX_CACHED;
        self.slots.retain_mut(|slot| {
            if slot.speculative
                && let Some(Ok(scene)) = &slot.result
            {
                let size = scene.texture.pixel_bytes();
                if left == 0 || size > bytes {
                    // The decoded sensor can be larger than the metadata
                    // predicted. Don't keep restarting it on every repaint.
                    if neighbors.contains(&slot.target) {
                        slot.result = Some(Err("超出预加载预算".into()));
                        return true;
                    }
                    return false;
                }
                left -= 1;
                bytes -= size;
            }
            true
        });
    }
    fn plan(&mut self, visible: &[Target], neighbors: &[Target], now: Instant) {
        if let Some(active) = visible.first()
            && self.last.is_none_or(|(id, _)| id != active.index)
        {
            self.scrolling = self
                .last
                .is_some_and(|(_, at)| now.duration_since(at) < SCROLL_SETTLE);
            self.last = Some((active.index, now));
        }
        let neighbors = if visible.len() == 1 { neighbors } else { &[] };
        if neighbors.is_empty() {
            self.retain(visible, now);
        } else {
            let mut wanted = visible.to_vec();
            wanted.extend_from_slice(neighbors);
            self.retain(&wanted, now);
        }
        for slot in &mut self.slots {
            let speculative = !visible.contains(&slot.target);
            if slot.speculative && !speculative {
                slot.since = now;
                if let Some(outcome) = &slot.result {
                    match outcome {
                        Ok(scene) if scene.current(&slot.target) => {
                            log::info!("cull RAW cache hit index={}", slot.target.index);
                        }
                        Ok(_) => {
                            self.changed.push(slot.target.index);
                            slot.result = None;
                        }
                        // A failed speculative job must not suppress a visible retry.
                        Err(_) => slot.result = None,
                    }
                }
            }
            slot.speculative = speculative;
        }
        // Test foreground readiness after promoting a cache hit. Stepping
        // onto a warmed frame must not restart its still-useful successor.
        if let Some(job) = &self.job
            && !visible.contains(&job.target)
            && (!job.speculative || visible.iter().any(|target| !self.ready(target)))
        {
            job.stop.store(true, Ordering::Release);
        }
        // Order both scheduling and eviction by the current direction.
        // Stable ordering preserves recent frames outside that window.
        self.slots.sort_by_key(|slot| {
            if !slot.speculative {
                0
            } else {
                1 + neighbors
                    .iter()
                    .position(|n| n == &slot.target)
                    .unwrap_or(neighbors.len())
            }
        });
    }
    fn receive(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.receive.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("显影任务提前退出".into()),
        };
        // Even A -> B -> A must reject the first A after it was cancelled.
        if !job.stop.load(Ordering::Acquire)
            && let Some(slot) = self.slots.iter_mut().find(|s| s.target == job.target)
        {
            if !slot.speculative {
                if result
                    .as_ref()
                    .is_ok_and(|scene| !scene.current(&slot.target))
                {
                    self.changed.push(slot.target.index);
                    self.job = None;
                    return;
                }
                if job.speculative && result.is_err() {
                    self.job = None;
                    return;
                }
            }
            match &result {
                Ok(_) if slot.speculative => {
                    log::info!("cull RAW prefetched index={}", slot.target.index)
                }
                Ok(scene) => log::info!(
                    "cull RAW ready index={} size={:?} since_preview_ms={:.1}",
                    slot.target.index,
                    scene.texture.size_vec2(),
                    slot.since.elapsed().as_secs_f64() * 1000.
                ),
                Err(e) => log::warn!("cull RAW fallback index={} {e}", slot.target.index),
            }
            slot.result = Some(result);
        }
        self.job = None;
    }
    fn candidate(&self, wanted: &[Target]) -> Option<usize> {
        let visible = wanted.iter().find_map(|key| {
            self.slots
                .iter()
                .position(|s| s.target == *key && s.result.is_none())
        });
        if visible.is_some() {
            return visible;
        }
        if wanted.len() != 1 || self.get(wanted[0].index).is_none() {
            return None;
        }
        self.slots
            .iter()
            .position(|s| s.speculative && s.result.is_none())
    }
    pub fn update(
        &mut self,
        ctx: &egui::Context,
        preview: &Arc<Preview>,
        wanted: &[Target],
        neighbors: &[Target],
        cache_bytes: usize,
        guide: impl FnOnce(usize) -> Option<egui::TextureHandle>,
    ) {
        let now = Instant::now();
        self.plan(wanted, neighbors, now);
        if !self.warmed && !wanted.is_empty() {
            self.warmed = true;
            preview.prewarm();
        }
        self.receive();
        self.trim(neighbors, cache_bytes);
        if !self.changed.is_empty() {
            ctx.request_repaint();
            return;
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
            return;
        }
        let Some(index) = self.candidate(wanted) else {
            return;
        };
        let slot = &mut self.slots[index];
        let delay = if self.scrolling {
            SCROLL_SETTLE
        } else {
            SETTLE
        };
        let since = if slot.speculative {
            self.last.map_or(slot.since, |(_, time)| time)
        } else {
            slot.since
        };
        let remaining = delay.saturating_sub(now.duration_since(since));
        if !remaining.is_zero() {
            ctx.request_repaint_after(remaining);
            return;
        }
        let (send, receive) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let job = Job {
            target: slot.target.clone(),
            stop: stop.clone(),
            receive,
            speculative: slot.speculative,
        };
        let target = slot.target.clone();
        // Keep egui's handle alive until the worker has submitted its read.
        // Cache eviction can otherwise destroy the underlying GPU texture.
        let reference = guide(target.index);
        let repaint = ctx.clone();
        let preview = preview.clone();
        log::info!(
            "cull RAW start index={} edge={} prefetch={} wait_ms={:.1}",
            target.index,
            target.edge,
            slot.speculative,
            slot.since.elapsed().as_secs_f64() * 1000.
        );
        match std::thread::Builder::new()
            .name("cull-raw".into())
            .spawn(move || {
                let id = reference.as_ref().map(egui::TextureHandle::id);
                let result = develop(&target, &preview, &stop, id).map_err(|e| format!("{e:#}"));
                let _ = send.send(result);
                repaint.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(job);
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            Err(e) => {
                slot.result = Some(Err(e.to_string()));
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(index: usize) -> Target {
        Target {
            index,
            path: PathBuf::from(format!("{index}.NEF")),
            balance: None,
            edge: 0,
        }
    }
    fn running(scenes: &mut Scenes) -> (Arc<AtomicBool>, mpsc::Sender<Outcome>) {
        let (send, receive) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        scenes.job = Some(Job {
            target: key(0),
            stop: stop.clone(),
            receive,
            speculative: false,
        });
        (stop, send)
    }
    #[test]
    fn cull_raw_preloads_follow_visible_order_and_fit_the_pixel_budget() {
        let visible = [1, 4, 7, 11, 12];
        let frame = 25_000_000 * 16;
        let eligible = |i| Some((key(i), 25_000_000));
        let picks = |index, dir, bytes| preload_targets(&visible, index, dir, bytes, eligible);
        assert_eq!(picks(7, 1, frame * 3), [key(11), key(4), key(12)]);
        assert_eq!(picks(7, -1, frame * 3), [key(4), key(11), key(1)]);
        assert_eq!(picks(7, -1, frame * 2), [key(4), key(11)]);
        assert_eq!(picks(7, 1, frame), [key(11)]);
        assert!(picks(7, 1, frame - 1).is_empty());
        assert!(picks(0, 1, frame * 4).is_empty());
        assert_eq!(picks(12, 1, frame * 3), [key(11)]);
        // A 45 MP frame fits when there is enough space. Never speculate
        // on a full-size panorama, but allow the same bounded fit as the UI.
        let targets = preload_targets(&visible, 7, 1, 1024 * 1024 * 1024, |i| {
            let mut t = key(i);
            if i == 12 {
                t.edge = 4096;
            }
            Some((t, if i == 11 { 45_000_000 } else { 100_000_000 }))
        });
        assert_eq!(
            targets.iter().map(|t| t.index).collect::<Vec<_>>(),
            [11, 12]
        );
    }
    #[test]
    fn cull_raw_exposure_is_absolute_and_does_not_rebake_the_scene() {
        let initial = Settings {
            exposure: -0.75,
            basic: [0.12; 7],
            ..Default::default()
        };
        assert_eq!(apply_exposure(initial, None), initial);
        let mut display = initial;
        for ev in [250_000, 250_000, -750_000, 0, 333333] {
            display = apply_exposure(display, Some(ev));
            assert_eq!(display.exposure, (f64::from(ev) / 1_000_000.) as f32);
            assert_eq!(display.basic, initial.basic);
        }
    }
    #[test]
    fn cull_raw_rejects_late_a_after_navigating_a_b_a_and_keeps_the_other_pane() {
        let mut scenes = Scenes::default();
        let now = Instant::now();
        scenes.retain(&[key(0), key(2)], now);
        let (stop, send) = running(&mut scenes);
        scenes.retain(&[key(1), key(2)], now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
        scenes.retain(&[key(0), key(2)], now + SETTLE);
        send.send(Err("stale".into())).ok().unwrap();
        scenes.receive();
        assert!(scenes.job.is_none());
        assert_eq!(scenes.slots.len(), 2);
        assert_eq!(scenes.slots[0].since, now);
        assert_eq!(scenes.slots[1].since, now + SETTLE);
        assert!(scenes.slots[1].result.is_none());
        scenes.retain(&[], now + SETTLE);
        assert!(scenes.slots.is_empty());
    }
    #[test]
    fn cull_raw_failed_scene_waits_for_retry_and_balance_changes_cancel_work() {
        let mut scenes = Scenes::default();
        let now = Instant::now();
        scenes.retain(&[key(0)], now);
        let (_, send) = running(&mut scenes);
        send.send(Err("invalid data".into())).ok().unwrap();
        scenes.receive();
        scenes.retain(&[key(0)], now + SETTLE);
        assert!(scenes.slots[0].result.as_ref().unwrap().is_err());
        assert!(scenes.get(0).is_none());
        scenes.invalidate(0);
        scenes.retain(&[key(0)], now + SETTLE);
        assert!(scenes.slots[0].result.is_none());
        let (stop, _send) = running(&mut scenes);
        let mut changed = key(0);
        changed.balance = Some(xmp::WhiteBalance::AsShot);
        scenes.retain(&[changed], now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn cull_raw_neighbor_is_hidden_retried_and_superseded_by_comparison() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(1)], &[key(2)], now);
        assert_eq!(s.slots.len(), 2);
        assert_eq!(s.candidate(&[key(1)]), Some(0));
        assert_eq!(s.status(2, false), None);
        s.slots[1].result = Some(Err("unavailable".into()));
        s.plan(&[key(2)], &[key(3)], now + SETTLE);
        assert!(s.scrolling);
        assert_eq!(s.status(2, false), Some("快速预览"));
        assert_eq!(s.candidate(&[key(2)]), Some(0));
        s.plan(&[key(2), key(4)], &[key(3)], now + SCROLL_SETTLE);
        assert_eq!(s.slots.len(), 2);
        assert!(s.slots.iter().all(|slot| !slot.speculative));
        assert!(s.status(3, false).is_none());
        s.plan(&[], &[key(3)], now + SCROLL_SETTLE);
        assert!(s.slots.is_empty());
    }

    #[test]
    fn cull_raw_inflight_neighbor_is_promoted_only_for_the_same_target() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(1)], &[key(0)], now);
        let (stop, _send) = running(&mut s);
        s.job.as_mut().unwrap().speculative = true;
        s.plan(&[key(0)], &[key(2)], now + SCROLL_SETTLE);
        assert!(!stop.load(Ordering::Acquire));
        assert!(!s.scrolling);
        assert_eq!(s.status(0, false), Some("预览 · RAW 显影中"));
        let mut changed = key(0);
        changed.path = "renamed.NEF".into();
        s.plan(&[changed], &[key(2)], now + SCROLL_SETTLE);
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn cull_raw_fast_reversal_cancels_old_foreground_even_if_now_adjacent() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(0)], &[key(1)], now);
        let (stop, send) = running(&mut s);
        s.plan(&[key(1)], &[key(0)], now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
        send.send(Err("stale".into())).ok().unwrap();
        s.receive();
        assert_eq!(s.slots[s.candidate(&[key(1)]).unwrap()].target, key(1));
        assert!(s.slots.iter().all(|s| s.result.is_none()));
    }
}

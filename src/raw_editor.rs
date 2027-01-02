//! On-demand Local RAW workspace. Only the newest preview is queued; saves are
//! explicit, asynchronous and never discarded. Speculative scenes are read-only.
use anyhow::{Context, Result, ensure};
use eframe::egui::{self, Color32, TextureHandle, Vec2};
use fastcull::{
    local_raw, platform,
    xmp::{self, BasicAdjustments, BasicControl, Updates, Values, WhiteBalance},
};
use std::{
    collections::{VecDeque, hash_map::DefaultHasher},
    fs,
    hash::{Hash, Hasher},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

#[path = "raw_prime.rs"]
mod prime;
pub use prime::Prime;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use prime::initial_packet;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}
fn stamp(path: &Path) -> Result<Stamp> {
    let m = fs::metadata(path)?;
    Ok(Stamp {
        len: m.len(),
        modified: m.modified()?,
    })
}
pub fn supported(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        ["arw", "nef", "cr2", "dng"]
            .iter()
            .any(|v| e.eq_ignore_ascii_case(v))
    })
}
fn cache_directory() -> PathBuf {
    std::env::var_os("FASTCULL_RAW_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| platform::data_directory().join("raw-editor/scene-cache-v1"))
}
const PREVIEW_MARKER: &str = "FastCull RAW preview cache v1\n";
fn is_preview_cache(directory: &Path) -> bool {
    let marker = directory.join(".fastcull-previews");
    fs::symlink_metadata(directory).is_ok_and(|m| m.is_dir() && !is_link(&m))
        && fs::symlink_metadata(&marker)
            .is_ok_and(|m| m.is_file() && !is_link(&m) && m.len() == PREVIEW_MARKER.len() as u64)
        && fs::read_to_string(marker).ok().as_deref() == Some(PREVIEW_MARKER)
}
fn prepare_preview_cache(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    ensure!(
        !is_link(&fs::symlink_metadata(directory)?),
        "预览缓存不能使用链接目录"
    );
    if fs::read_dir(directory)?.next().is_none() {
        use std::io::Write;
        let marker = directory.join(".fastcull-previews");
        if let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
        {
            file.write_all(PREVIEW_MARKER.as_bytes())?;
        }
    }
    ensure!(is_preview_cache(directory), "未识别的缓存目录，跳过写入");
    Ok(())
}
fn cache_file(path: &Path, source: &Stamp, packet: &str, edge: u32, nonce: u64) -> PathBuf {
    let mut h = DefaultHasher::new();
    (
        fastcull::raw_color::PIPELINE_VERSION,
        env!("CARGO_PKG_VERSION"),
        path,
        source,
        packet,
        edge,
        nonce,
    )
        .hash(&mut h);
    cache_directory().join(format!("{:016x}.fcr", h.finish()))
}
fn owned_preview(path: &Path) -> bool {
    if path.extension().is_some_and(|ext| ext == "png") {
        let mut magic = [0u8; 8];
        fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok()
            && &magic == b"\x89PNG\r\n\x1a\n"
    } else {
        fastcull::raw_float_cache::has_signature(path)
    }
}
fn cache_preview(path: &Path, frame: &fastcull::raw_color::Frame) -> Result<()> {
    prepare_preview_cache(path.parent().context("缓存目录缺失")?)?;
    match fs::symlink_metadata(path) {
        Ok(m) => ensure!(
            m.is_file() && !is_link(&m) && owned_preview(path),
            "缓存文件名冲突，已跳过"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fastcull::raw_float_cache::write(path, frame)
}
/// Only our hashed preview files are eligible. Never follow links or recurse into
/// Photoshop work copies, Lightroom exports or the user's photo directories.
fn trim_previews(directory: &Path, keep: Option<&Path>) {
    if !is_preview_cache(directory) {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|s| s != "png" && s != "fcr")
            || stem.len() != 16
            || !stem.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file() && !is_link(&metadata) {
            files.push((
                metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                path,
                metadata.len(),
            ));
        }
    }
    const LIMIT: u64 = 256 * 1024 * 1024;
    if files.len() <= 64 && files.iter().map(|entry| entry.2).sum::<u64>() <= LIMIT {
        return;
    }
    files.retain(|(_, path, _)| owned_preview(path));
    files.sort_by_key(|entry| entry.0);
    let mut bytes: u64 = files.iter().map(|entry| entry.2).sum();
    let mut count = files.len();
    for (_, path, len) in files {
        if count <= 64 && bytes <= LIMIT {
            break;
        }
        if keep != Some(path.as_path()) && fs::remove_file(path).is_ok() {
            bytes = bytes.saturating_sub(len);
            count -= 1;
        }
    }
}
#[derive(Clone)]
struct PreviewJob {
    generation: u64,
    ticket: fastcull::raw_recipe::SceneTicket,
    source: PathBuf,
    source_stamp: Stamp,
    identity_source: PathBuf,
    identity_stamp: Stamp,
    packet: String,
    edge: u32,
    nonce: u64,
}
struct SaveJob {
    revision: fastcull::raw_recipe::Revision,
    source: PathBuf,
    source_stamp: Stamp,
    expected: Option<String>,
    base: String,
    prepared_source: PathBuf,
    updates: Updates,
}
#[derive(PartialEq)]
struct RecipeDraft {
    base: String,
    render_source: PathBuf,
    nonce: u64,
    updates: Updates,
    light: bool,
    color: bool,
    crop: bool,
}
struct PrepareJob {
    source: PathBuf,
    mailbox: PathBuf,
    id: String,
}
enum Job {
    Quick(PathBuf),
    Profiles(PathBuf, String),
    Preview(PreviewJob),
    Save(SaveJob),
    Prepare(PrepareJob),
}
enum Event {
    QuickFailed,
    Profiles(Vec<fastcull::raw_profiles::Choice>),
    Dimensions {
        size: Vec2,
        orientation: u16,
    },
    Quick {
        image: egui::ColorImage,
        ms: f64,
        size: Vec2,
        orientation: u16,
    },
    Scene {
        generation: u64,
        ticket: fastcull::raw_recipe::SceneTicket,
        image: Result<Box<fastcull::raw_color::Frame>, String>,
        ms: f64,
        cached: bool,
    },
    Saved {
        revision: fastcull::raw_recipe::Revision,
        result: Result<(Values, Updates), String>,
        packet: Option<String>,
        source_stamp: Option<Stamp>,
    },
    Prepared(Result<(PathBuf, String, Values), String>),
}
/// A simple ORIGINAL export is reusable only for this editor's lifetime. Leave
/// directories containing masks, extra resources or external edits untouched.
#[derive(PartialEq, Eq)]
struct CatalogExport {
    raw: PathBuf,
    files: Vec<(PathBuf, Stamp)>,
}
impl CatalogExport {
    fn snapshot(raw: &Path) -> Option<Vec<(PathBuf, Stamp)>> {
        let directory = raw.parent()?;
        let root = directory.parent()?;
        if root.file_name()? != "raw-cache"
            || !directory.file_name()?.to_str()?.starts_with("lr-")
            || [root, directory]
                .into_iter()
                .any(|dir| !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !is_link(&m)))
        {
            return None;
        }
        let marker = directory.join(".fastcull-adobe-export");
        let sidecar = raw.with_extension("xmp");
        let mut files = vec![];
        for entry in fs::read_dir(directory).ok()? {
            let path = entry.ok()?.path();
            let metadata = fs::symlink_metadata(&path).ok()?;
            if !metadata.is_file()
                || is_link(&metadata)
                || !(path == raw || path == sidecar || (path == marker && metadata.len() == 0))
            {
                return None;
            }
            files.push((path.clone(), stamp(&path).ok()?));
        }
        if !files.iter().any(|(p, _)| p == raw) || !files.iter().any(|(p, _)| p == &marker) {
            return None;
        }
        files.sort_by_key(|(path, _)| (path == &marker, path != raw));
        Some(files)
    }
    fn track(raw: &Path, original: &Path) -> Option<Self> {
        if raw.canonicalize().ok()? == original.canonicalize().ok()? {
            return None;
        }
        Some(Self {
            raw: raw.to_owned(),
            files: Self::snapshot(raw)?,
        })
    }
}
impl Drop for CatalogExport {
    fn drop(&mut self) {
        if Self::snapshot(&self.raw).as_ref() != Some(&self.files) {
            return;
        }
        for (file, _) in &self.files {
            if let Err(e) = fs::remove_file(file) {
                log::warn!("LR 临时导出未能回收：{e}");
                return;
            }
        }
        if let Some(parent) = self.raw.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

fn prepare_catalog(
    job: &PrepareJob,
    stop: &AtomicBool,
    owned: &mut Option<CatalogExport>,
) -> Result<(PathBuf, String, Values)> {
    let _mailbox_guard = crate::raw_gate::acquire(&job.mailbox, stop)?;
    use std::io::Write;
    let parent = job.mailbox.parent().context("LR 会话目录缺失")?;
    let cache = parent
        .parent()
        .context("LR 数据目录缺失")?
        .join("raw-cache");
    fs::create_dir_all(&cache)?;
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let target = cache.join(format!("lr-{}-{nonce}", job.id));
    ensure!(
        target.parent() == Some(cache.as_path())
            && fs::symlink_metadata(&target)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "LR 显影导出目录无效或已存在"
    );
    let response = job.mailbox.with_extension("raw-result");
    match fs::remove_file(&response) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut request = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(
        request,
        "{}\n{}\n{}",
        job.id,
        fastcull::handoff::encode(job.source.to_str().context("LR 原片路径必须为 Unicode")?),
        fastcull::handoff::encode(target.to_str().context("LR 缓存路径必须为 Unicode")?)
    )?;
    request.as_file().sync_all()?;
    request.persist(&job.mailbox).map_err(|e| e.error)?;
    let started = Instant::now();
    loop {
        ensure!(!stop.load(Ordering::Relaxed), "LR 显影加载已取消");
        if let Ok(text) = fs::read_to_string(&response) {
            let mut lines = text.lines();
            if lines.next() == Some(job.id.as_str())
                && lines.next()
                    == Some(fastcull::handoff::encode(job.source.to_str().unwrap()).as_str())
                && let Some(line) = lines.next()
            {
                if let Some(message) = line.strip_prefix("ERROR\t") {
                    anyhow::bail!("LR 显影读取：{}", fastcull::handoff::decode(message)?);
                }
                if let Some(path) = line.strip_prefix("OK\t") {
                    let path = PathBuf::from(fastcull::handoff::decode(path)?);
                    let mut expected_name =
                        PathBuf::from(job.source.file_name().context("LR 原片文件名缺失")?);
                    expected_name.set_extension(
                        job.source
                            .extension()
                            .unwrap()
                            .to_string_lossy()
                            .to_ascii_lowercase(),
                    );
                    ensure!(
                        path.parent() == Some(target.as_path())
                            && path.file_name() == expected_name.file_name(),
                        "LR 返回了本次请求以外的文件"
                    );
                    let (values, packet) = xmp::read_with_packet(&path)?;
                    let packet = packet.context("LR 导出没有完整 XMP 显影设置")?;
                    *owned = CatalogExport::track(&path, &job.source);
                    return Ok((path, packet, values));
                }
            }
        }
        ensure!(
            started.elapsed() < Duration::from_secs(90),
            "等待读取 LR 显影设置超时；请重新载入最新版插件并保持 Lightroom 运行"
        );
        thread::sleep(Duration::from_millis(100));
    }
}
fn write_packet(
    source: &Path,
    expected: Option<&str>,
    base: &str,
    updates: &Updates,
) -> Result<String> {
    use std::io::Write;
    ensure!(
        xmp::packet(source)?.as_deref() == expected,
        "XMP 已被其他程序修改，请重新加载后再保存"
    );
    let sidecar = source.with_extension("xmp");
    let before = match fs::read_to_string(&sidecar) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let merged = if expected == Some(base) {
        base.to_owned()
    } else {
        xmp::merge_develop(expected.unwrap_or(&xmp::template()), base)?
    };
    let packet = xmp::patch(&merged, updates)?;
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(packet.as_bytes())?;
    temp.as_file().sync_all()?;
    ensure!(
        fs::read_to_string(&sidecar).ok() == before,
        "XMP 保存期间已改变，请重试"
    );
    temp.persist(sidecar).map_err(|e| e.error)?;
    Ok(packet)
}
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
fn same_file_bytes(a: &Path, b: &Path) -> Result<bool> {
    if fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (
        BufReader::new(fs::File::open(a)?),
        BufReader::new(fs::File::open(b)?),
    );
    let (mut left, mut right) = ([0; 65536], [0; 65536]);
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}
fn resource_parent(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut parent = root.to_path_buf();
    for component in relative.parent().into_iter().flat_map(Path::components) {
        ensure!(
            matches!(component, std::path::Component::Normal(_)),
            "LR 资源路径无效"
        );
        parent.push(component);
        match fs::symlink_metadata(&parent) {
            Ok(m) => ensure!(
                m.is_dir() && !is_link(&m),
                "LR 资源目标包含链接或非目录：{}",
                parent.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&parent)?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(parent)
}
fn preserve_resources(prepared: &Path, source: &Path) -> Result<()> {
    let Some(root) = prepared
        .parent()
        .filter(|p| p.join(".fastcull-adobe-export").is_file())
    else {
        return Ok(());
    };
    let destination = source.parent().context("RAW 资源目录不存在")?;
    let sidecar = prepared.with_extension("xmp");
    let mut directories = vec![root.to_path_buf()];
    let mut count = 0;
    while let Some(directory) = directories.pop() {
        ensure!(
            !is_link(&fs::symlink_metadata(&directory)?),
            "LR 资源目录包含链接，未保存"
        );
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            ensure!(!is_link(&entry.metadata()?), "LR 资源包含符号链接，未保存");
            if path == prepared || path == sidecar || path == root.join(".fastcull-adobe-export") {
                continue;
            }
            count += 1;
            ensure!(count <= 4096, "LR 资源数量超出保存限制");
            let relative = path.strip_prefix(root)?;
            ensure!(
                relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "LR 资源路径无效"
            );
            let target = destination.join(relative);
            if kind.is_dir() {
                directories.push(path);
                continue;
            }
            ensure!(kind.is_file(), "LR 资源不是普通文件");
            let parent = resource_parent(destination, relative)?;
            if let Ok(metadata) = fs::symlink_metadata(&target) {
                ensure!(
                    !is_link(&metadata) && metadata.is_file(),
                    "LR 资源目标不是普通文件"
                );
            }
            if target.exists() {
                // Existing resources can be shared by other photos: never replace
                // a different mask/profile merely because this photo references it.
                ensure!(
                    same_file_bytes(&path, &target)?,
                    "已有 LR 资源内容冲突：{}；请先在 LR 保存元数据后重新加载",
                    target.display()
                );
            } else {
                let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                std::io::copy(&mut fs::File::open(&path)?, &mut temp)?;
                temp.as_file().sync_all()?;
                temp.persist_noclobber(target).map_err(|e| e.error)?;
            }
        }
    }
    Ok(())
}
struct Worker {
    thread: Option<thread::JoinHandle<()>>,
    queue: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    stop: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    receive: mpsc::Receiver<Event>,
}
impl Worker {
    fn new(ctx: egui::Context, mut prime: Option<Prime>) -> Self {
        let queue = Arc::new((Mutex::new(VecDeque::<Job>::new()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let (send, receive) = mpsc::channel();
        let (q, s, g) = (queue.clone(), stop.clone(), generation.clone());
        let thread = thread::Builder::new()
            .name("local-raw-editor".into())
            .spawn(move || {
                // The last preview/save using LR resources must finish before cleanup.
                let mut catalog_export = None;
                loop {
                    let job = {
                        let (lock, wake) = &*q;
                        let mut jobs = lock.lock().unwrap();
                        while jobs.is_empty() && !s.load(Ordering::Relaxed) {
                            jobs = wake.wait(jobs).unwrap();
                        }
                        if s.load(Ordering::Relaxed) {
                            return;
                        }
                        jobs.pop_front().unwrap()
                    };
                    let event = match job {
                        Job::Quick(path) => {
                            let quick_started = Instant::now();
                            let quick = (|| -> Result<_> {
                                let info = match prime.as_mut().and_then(|p| p.metadata(&path)) {
                                    Some(info) => info,
                                    None => fastcull::arw::ArwInfo::read(&path)?,
                                };
                                // Publish the embedded image before opening/parsing
                                // installed profiles, even on a cold profile disk.
                                q.0.lock().unwrap().push_back(Job::Profiles(
                                    path.clone(),
                                    info.capture.camera.clone().unwrap_or_default(),
                                ));
                                if let Some((w, h)) = info.image_size.or(info.raw_size) {
                                    let _ = send.send(Event::Dimensions {
                                        size: Vec2::new(w as f32, h as f32),
                                        orientation: info.orientation,
                                    });
                                    ctx.request_repaint();
                                    // The exact full scene is already available. Avoid
                                    // decoding/uploading a JPEG just to replace it.
                                    if prime.as_ref().is_some_and(Prime::ready) {
                                        return Ok(None);
                                    }
                                }
                                let pixels = fastcull::imaging::decode_level(
                                    &path,
                                    &info,
                                    fastcull::imaging::Level::Fit(1280),
                                )?;
                                let pixels = fastcull::imaging::orient(pixels, info.orientation);
                                let size = info
                                    .image_size
                                    .or(info.raw_size)
                                    .map(|(w, h)| Vec2::new(w as f32, h as f32))
                                    .unwrap_or(Vec2::new(
                                        pixels.width as f32,
                                        pixels.height as f32,
                                    ));
                                Ok(Some((
                                    egui::ColorImage::from_rgba_premultiplied(
                                        [pixels.width, pixels.height],
                                        &pixels.rgba,
                                    ),
                                    size,
                                    info.orientation,
                                )))
                            })();
                            match quick {
                                Ok(None) => continue,
                                Ok(Some((image, size, orientation))) => Event::Quick {
                                    image,
                                    ms: quick_started.elapsed().as_secs_f64() * 1000.,
                                    size,
                                    orientation,
                                },
                                Err(_) => Event::QuickFailed,
                            }
                        }
                        Job::Profiles(path, model) => {
                            if g.load(Ordering::Relaxed) == 0 {
                                let mut jobs = q.0.lock().unwrap();
                                jobs.push_back(Job::Profiles(path, model));
                                if g.load(Ordering::Relaxed) == 0 {
                                    let _ =
                                        q.1.wait_timeout(jobs, Duration::from_millis(50)).unwrap();
                                }
                                continue;
                            }
                            Event::Profiles(fastcull::raw_profiles::choices(&path, &model))
                        }
                        Job::Prepare(job) => Event::Prepared(
                            prepare_catalog(&job, &s, &mut catalog_export)
                                .map_err(|e| format!("{e:#}")),
                        ),
                        Job::Preview(mut job) => {
                            let started = Instant::now();
                            let output = cache_file(
                                &job.identity_source,
                                &job.identity_stamp,
                                &job.packet,
                                job.edge,
                                job.nonce,
                            );
                            let mut cached = false;
                            let result = (|| -> Result<Box<fastcull::raw_color::Frame>> {
                                ensure!(
                                    stamp(&job.source)? == job.source_stamp,
                                    "RAW 已被其他程序修改，请重新加载"
                                );
                                let existing = prime
                                    .take()
                                    .and_then(|p| p.consume(&job))
                                    .or_else(|| {
                                        (job.edge != 0
                                            && job.nonce == 0
                                            && is_preview_cache(output.parent().unwrap())
                                            && fs::symlink_metadata(&output)
                                                .is_ok_and(|m| m.is_file() && !is_link(&m)))
                                        .then(|| fastcull::raw_float_cache::read(&output).ok())
                                        .flatten()
                                    })
                                    .filter(|frame| {
                                        xmp::parse_values(&job.packet)
                                            .and_then(|values| {
                                                fastcull::raw_color::find_profile_for_source(
                                                    &job.source,
                                                    &frame.make,
                                                    &frame.model,
                                                    &values,
                                                )
                                            })
                                            .is_ok_and(|p| {
                                                p.map_or(0, |p| p.fingerprint)
                                                    == frame.profile_fingerprint
                                            })
                                    });
                                let image = if let Some(image) = existing {
                                    cached = true;
                                    image
                                } else {
                                    let rendered =
                                        local_raw::render_scene(&local_raw::SceneRequest {
                                            source: job.source.clone(),
                                            xmp: std::mem::take(&mut job.packet),
                                            max_edge: job.edge,
                                        })?;
                                    // Cache is optional; a full disk must not hide an otherwise valid RAW frame.
                                    // Interactive full-size WB/profile edits would
                                    // otherwise synchronously flush hundreds of MB
                                    // for every unique slider position. The live GPU
                                    // texture and camera-RGB cache retain full detail;
                                    // persist only the reusable fit preview.
                                    if job.edge != 0
                                        && job.nonce == 0
                                        && let Err(error) = cache_preview(&output, &rendered.frame)
                                    {
                                        log::warn!("linear preview cache: {error:#}");
                                    }
                                    rendered.frame
                                };
                                ensure!(
                                    g.load(Ordering::Relaxed) == job.generation,
                                    "superseded preview"
                                );
                                ensure!(
                                    stamp(&job.source)? == job.source_stamp,
                                    "RAW 已被其他程序修改，请重新加载"
                                );
                                Ok(Box::new(image))
                            })()
                            .map_err(|e| format!("{e:#}"));
                            if g.load(Ordering::Relaxed) != job.generation {
                                continue;
                            }
                            if job.edge != 0 || job.generation == 1 {
                                trim_previews(
                                    output.parent().unwrap(),
                                    (job.edge != 0).then_some(output.as_path()),
                                );
                            }
                            Event::Scene {
                                generation: job.generation,
                                ticket: job.ticket,
                                image: result,
                                ms: started.elapsed().as_secs_f64() * 1000.,
                                cached,
                            }
                        }
                        Job::Save(job) => {
                            let mut committed_packet = None;
                            let result = (|| -> Result<(Values, Updates)> {
                                ensure!(
                                    stamp(&job.source)? == job.source_stamp,
                                    "RAW 已被其他程序修改，请重新加载后再保存"
                                );
                                ensure!(
                                    xmp::packet(&job.source)? == job.expected,
                                    "XMP 已被其他程序修改，请重新加载后再保存"
                                );
                                preserve_resources(&job.prepared_source, &job.source)?;
                                committed_packet = Some(write_packet(
                                    &job.source,
                                    job.expected.as_deref(),
                                    &job.base,
                                    &job.updates,
                                )?);
                                if fastcull::formats::is_dng(&job.source) {
                                    let packet = xmp::packet(&job.source)?
                                        .context("saved DNG XMP missing")?;
                                    fastcull::dng::write_xmp(&job.source, &packet).context(
                                        "旁车已保存，但 DNG 内嵌 XMP 同步失败；可重试保存",
                                    )?;
                                }
                                Ok((xmp::read(&job.source)?, job.updates))
                            })()
                            .map_err(|e| format!("{e:#}"));
                            let source_stamp = committed_packet
                                .as_ref()
                                .and_then(|_| stamp(&job.source).ok());
                            Event::Saved {
                                revision: job.revision,
                                result,
                                packet: committed_packet,
                                source_stamp,
                            }
                        }
                    };
                    if send.send(event).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            })
            .expect("spawn local RAW editor");
        Self {
            thread: Some(thread),
            queue,
            stop,
            generation,
            receive,
        }
    }
    fn preview(&self, mut job: PreviewJob) -> u64 {
        job.generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        // The first job can adopt an in-flight decode of this very photo.
        if job.generation > 1 {
            local_raw::cancel_pending();
        }
        let generation = job.generation;
        let mut q = self.queue.0.lock().unwrap();
        q.retain(|j| !matches!(j, Job::Preview(_)));
        let at = q
            .iter()
            .position(|j| matches!(j, Job::Profiles(..)))
            .unwrap_or(q.len());
        q.insert(at, Job::Preview(job));
        self.queue.1.notify_one();
        generation
    }
    fn save(&self, job: SaveJob) {
        let mut q = self.queue.0.lock().unwrap();
        q.retain(|j| !matches!(j, Job::Preview(_)));
        q.push_front(Job::Save(job));
        self.queue.1.notify_one();
    }
    fn cancel_preview(&self) -> u64 {
        local_raw::cancel_pending();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.queue
            .0
            .lock()
            .unwrap()
            .retain(|j| !matches!(j, Job::Preview(_)));
        generation
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let queue = self.queue.0.lock().unwrap();
        self.stop.store(true, Ordering::Relaxed);
        local_raw::cancel_pending();
        self.queue.1.notify_one();
        drop(queue);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Balance {
    Original,
    AsShot,
    Custom,
}
fn exposure_limits(packet: &str) -> std::result::Result<(i32, i32), String> {
    xmp::exposure_range(packet)
        .map(|range| (*range.start(), *range.end()))
        .map_err(|error| format!("{error:#}"))
}
pub enum Action {
    None,
    Close,
    Reload,
}
/// A completed write and a click can arrive during the same UI frame.
/// The receipt must reach the culler even when the editor is about to close.
pub struct Response {
    pub action: Action,
    pub saved: Option<Updates>,
}
pub struct Editor {
    recipe_clock: fastcull::raw_recipe::Clock,
    recipe_source: String,
    frame_ticket: Option<(fastcull::raw_recipe::SceneTicket, u64, u64)>,
    last_saved_revision: Option<fastcull::raw_recipe::Revision>,
    last_frame_provenance: Option<fastcull::raw_recipe::FrameProvenance>,
    last_recipe_draft: Option<RecipeDraft>,
    focus_overlay: crate::focus_overlay::Overlay,
    pub path: PathBuf,
    original: Values,
    draft_crop: fastcull::crop::Crop,
    draft_orientation: u16,
    base_orientation: u16,
    rating: u8,
    source_size: Option<Vec2>,
    crop_editor: Option<crate::crop_ui::Editor>,
    crop_ready: bool,
    packet: Option<String>,
    source_stamp: Stamp,
    source_orientation: Option<u16>,
    render_source: PathBuf,
    render_packet: String,
    pub(crate) local_tone: crate::exposure::ToneEdits,
    preparing: bool,
    ready: bool,
    exposure: f64,
    basic: BasicAdjustments,
    enable_light: bool,
    enable_color: bool,
    basic_ranges: [Option<(i32, i32)>; 7],
    exposure_limits: std::result::Result<(i32, i32), String>,
    sample: Option<crate::raw_sample::SampleMap>,
    histogram: Option<crate::raw_histogram::Histogram>,
    picking: bool,
    confirm_reload: bool,
    effective_wb: Option<WhiteBalance>,
    rendered_wb: Option<(f64, f64)>,
    balance: Balance,
    temperature: String,
    tint: String,
    worker: Worker,
    generation: u64,
    texture: Option<TextureHandle>,
    linear_texture: Option<Arc<crate::raw_preview::LinearTexture>>,
    grey_sampler: Option<fastcull::raw_color::GreySampler>,
    profile_status: String,
    profile_choice: String,
    initial_choice: String,
    profile_choices: Vec<fastcull::raw_profiles::Choice>,
    profile_materialize: bool,
    color_warning: Option<String>,
    changed_at: Option<Instant>,
    error: Option<String>,
    status: String,
    rendering: bool,
    saving: bool,
    save_error: Option<String>,
    full: bool,
    initial_pending: bool,
    initial_full_fallback: bool,
    prefetch_at: Option<Instant>,
    prefetching: bool,
    view: crate::raw_view::View,
    nonce: u64,
    preview: Option<Arc<crate::raw_preview::Preview>>,
    rendered_exposure: f64,
    smoke_step: u8,
    smoke_at: Instant,
    drag_index: u8,
    last_display: Option<crate::raw_preview::Settings>,
    confirmed: bool,
}
impl Editor {
    pub fn new(
        path: PathBuf,
        ctx: &egui::Context,
        preview: Option<Arc<crate::raw_preview::Preview>>,
        catalog: Option<(PathBuf, String)>,
    ) -> Result<Self> {
        Self::with_nonce(path, ctx, preview, catalog, 0)
    }
    fn with_nonce(
        path: PathBuf,
        ctx: &egui::Context,
        preview: Option<Arc<crate::raw_preview::Preview>>,
        catalog: Option<(PathBuf, String)>,
        nonce: u64,
    ) -> Result<Self> {
        Self::with_prime(path, ctx, preview, catalog, nonce, None)
    }
    pub fn with_prime(
        path: PathBuf,
        ctx: &egui::Context,
        preview: Option<Arc<crate::raw_preview::Preview>>,
        catalog: Option<(PathBuf, String)>,
        nonce: u64,
        prime: Option<Prime>,
    ) -> Result<Self> {
        ensure!(supported(&path), "RAW 编辑支持 ARW、NEF、CR2 和 DNG");
        let path = std::path::absolute(path)?;
        let init_started = Instant::now();
        let source_stamp = stamp(&path)?;
        let (original, packet) = xmp::read_with_packet(&path)?;
        fastcull::raw_trace::event(
            "editor_xmp_read",
            vec![(
                "ms",
                format!("{:.3}", init_started.elapsed().as_secs_f64() * 1000.),
            )],
        );
        let temperature = original
            .white_balance
            .as_ref()
            .and_then(|v| v.temperature)
            .map(|v| v.to_string())
            .unwrap_or_default();
        let tint = original
            .white_balance
            .as_ref()
            .and_then(|v| v.tint)
            .map(|v| v.to_string())
            .unwrap_or_default();
        let initial_exposure = f64::from(original.exposure.unwrap_or(0)) / 1_000_000.;
        let profile_choice = initial_profile(&path, &original);
        let profile_materialize = needs_payload(&profile_choice, packet.as_deref());
        ensure!(
            stamp(&path)? == source_stamp,
            "读取期间 RAW 已改变，请重新读取"
        );
        let recipe_source = format!("{}|{:?}|{nonce}", path.display(), source_stamp);
        let mut editor = Self {
            recipe_clock: fastcull::raw_recipe::Clock::new(fastcull::raw_trace::unix_us()),
            recipe_source,
            frame_ticket: None,
            last_saved_revision: None,
            last_frame_provenance: None,
            last_recipe_draft: None,
            focus_overlay: Default::default(),
            packet: packet.clone(),
            source_stamp,
            path,
            render_source: PathBuf::new(),
            render_packet: packet.clone().unwrap_or_else(xmp::template),
            local_tone: Default::default(),
            preparing: catalog.is_some(),
            ready: catalog.is_none(),
            exposure: initial_exposure,
            basic: original.basic,
            enable_light: true,
            enable_color: true,
            basic_ranges: BasicControl::ALL.map(|c| {
                xmp::basic_range(packet.as_deref().unwrap_or(&xmp::template()), c)
                    .ok()
                    .map(|r| (*r.start(), *r.end()))
            }),
            exposure_limits: exposure_limits(packet.as_deref().unwrap_or(&xmp::template())),
            sample: None,
            histogram: None,
            picking: false,
            confirm_reload: false,
            effective_wb: original.white_balance.as_ref().and_then(|w| w.edit()),
            rendered_wb: None,
            source_orientation: original.orientation,
            draft_crop: original.crop.unwrap_or_default(),
            draft_orientation: original.orientation.unwrap_or(1),
            base_orientation: original.orientation.unwrap_or(1),
            rating: original.rating.unwrap_or(0),
            source_size: None,
            crop_editor: None,
            crop_ready: false,
            original,
            balance: Balance::Original,
            temperature,
            tint,
            worker: Worker::new(ctx.clone(), prime),
            generation: 0,
            texture: None,
            linear_texture: None,
            grey_sampler: None,
            profile_status: "正在读取配置文件…".into(),
            initial_choice: profile_choice.clone(),
            profile_choice,
            profile_choices: Vec::new(),
            profile_materialize,
            color_warning: None,
            changed_at: None,
            error: None,
            status: "正在加载本地 RAW 显影…".into(),
            rendered_exposure: initial_exposure,
            rendering: preview.is_some(),
            saving: false,
            save_error: None,
            full: false,
            initial_pending: preview.is_some(),
            initial_full_fallback: false,
            prefetch_at: None,
            prefetching: false,
            view: Default::default(),
            nonce,
            preview,
            smoke_step: 0,
            smoke_at: Instant::now(),
            drag_index: 0,
            last_display: None,
            confirmed: false,
        };
        editor.render_source = editor.path.clone();
        let mut recipe = DefaultHasher::new();
        editor.render_packet.hash(&mut recipe);
        editor.packet.hash(&mut recipe);
        fastcull::raw_trace::event(
            "editor_init",
            vec![
                ("nonce", editor.nonce.to_string()),
                ("recipe", recipe.finish().to_string()),
                (
                    "packet_bytes",
                    editor
                        .render_packet
                        .len()
                        .saturating_add(editor.packet.as_ref().map_or(0, String::len))
                        .to_string(),
                ),
                ("initial_pending", editor.initial_pending.to_string()),
                ("preparing", editor.preparing.to_string()),
                (
                    "exposure_uev",
                    (editor.exposure * 1_000_000.).round().to_string(),
                ),
                (
                    "init_ms",
                    format!("{:.3}", init_started.elapsed().as_secs_f64() * 1000.),
                ),
            ],
        );
        editor
            .worker
            .queue
            .0
            .lock()
            .unwrap()
            .push_back(Job::Quick(editor.path.clone()));
        editor.worker.queue.1.notify_one();
        if let Some((mailbox, id)) = catalog {
            editor
                .worker
                .queue
                .0
                .lock()
                .unwrap()
                .push_back(Job::Prepare(PrepareJob {
                    source: editor.path.clone(),
                    mailbox,
                    id,
                }));
            editor.worker.queue.1.notify_one();
            editor.status = "正在读取 Lightroom 目录显影设置…".into();
        } else if !editor.initial_pending {
            editor.render()?;
        }
        Ok(editor)
    }
    fn updates(&self) -> Result<Updates> {
        ensure!(
            self.exposure.is_finite() && (-5.0..=5.0).contains(&self.exposure),
            "曝光须在 -5 到 +5 EV"
        );
        let exposure = (self.exposure * 1_000_000.).round() as i32;
        let white_balance = match self.balance {
            Balance::Original => None,
            Balance::AsShot => Some(WhiteBalance::AsShot),
            Balance::Custom => {
                let temperature = self
                    .temperature
                    .trim()
                    .parse()
                    .context("请输入有效色温（K）")?;
                let tint = self.tint.trim().parse().context("请输入有效色调")?;
                let wb = WhiteBalance::Custom { temperature, tint };
                ensure!(wb.valid(), "色温范围为 2000–50000 K，色调为 -150–150");
                Some(wb)
            }
        };
        let exposure = (exposure != self.original.exposure.unwrap_or(0)).then_some(exposure);
        let mut basic = BasicAdjustments::default();
        for c in BasicControl::ALL {
            let value = self.basic.get(c).unwrap_or(0);
            if value != self.original.basic.get(c).unwrap_or(0) {
                basic.set(c, Some(value));
            }
        }
        // A suggested display profile alone does not make a photo dirty.
        // Materialize it only for a real develop edit or explicit selection.
        let develop_changed = exposure.is_some()
            || white_balance.is_some()
            || basic != BasicAdjustments::default()
            || self.draft_crop != self.original.crop.unwrap_or_default()
            || self.draft_orientation != self.base_orientation;
        Ok(Updates {
            camera_profile: (self.profile_choice != self.initial_choice || develop_changed)
                .then(|| self.display_profile())
                .flatten(),
            rating: (self.rating != self.original.rating.unwrap_or(0)).then_some(self.rating),
            crop: (self.draft_crop != self.original.crop.unwrap_or_default())
                .then_some(self.draft_crop),
            exposure,
            basic,
            white_balance,
            // Bring an unsaved LR rotation along with its develop recipe only
            // when the source has no explicit, potentially newer orientation.
            orientation: if self.draft_orientation != self.base_orientation
                || self.draft_crop != self.original.crop.unwrap_or_default()
            {
                Some(self.draft_orientation)
            } else if self.source_orientation.is_none()
                && (exposure.is_some() || white_balance.is_some())
            {
                self.original.orientation
            } else {
                None
            },
            ..Default::default()
        })
    }
    pub fn dirty(&self) -> bool {
        self.updates().map_or(true, |u| !u.empty())
    }
    /// Capture an unfinished crop when closing the editor; saving waits for this
    /// final state and keeps the window open if the atomic write fails.
    pub fn auto_save(&mut self) -> Result<bool> {
        if self.prefetching {
            self.generation = self.worker.cancel_preview();
            self.prefetching = false;
            self.prefetch_at = None;
            self.full = false;
            self.rendering = false;
            self.confirmed = self.texture.is_some();
        }
        if self.saving || self.preparing {
            return Ok(false);
        }
        if !self.ready {
            if !self.dirty() {
                return Ok(true);
            }
            anyhow::bail!("RAW 设置尚未读完，请先重新读取后再保存");
        }
        if let Some(error) = &self.save_error {
            anyhow::bail!("{error}");
        }
        self.finish_crop(true)?;
        let updates = self.updates()?;
        if updates.empty() {
            return Ok(true);
        }
        let revision = self.refresh_recipe()?;
        self.worker.save(SaveJob {
            revision,
            source: self.path.clone(),
            source_stamp: self.source_stamp.clone(),
            expected: self.packet.clone(),
            base: self.render_packet.clone(),
            prepared_source: self.render_source.clone(),
            updates,
        });
        self.saving = true;
        self.error = None;
        self.status = "正在自动保存 XMP…".into();
        Ok(false)
    }
    pub fn retry_save(&mut self) {
        self.save_error = None;
    }
    fn begin_crop(&mut self) -> Result<()> {
        let size = self.source_size.context("正在读取照片尺寸，请稍候")?;
        self.crop_editor = Some(crate::crop_ui::Editor::new(
            self.draft_crop,
            size,
            self.draft_orientation,
        ));
        self.picking = false;
        self.render()
    }
    fn finish_crop(&mut self, apply: bool) -> Result<()> {
        if let Some(editor) = self.crop_editor.take() {
            if apply {
                let geometry = fastcull::crop::Geometry::full(editor.display());
                self.draft_crop =
                    if editor.geometry.angle == 0. && editor.geometry.rect == geometry.rect {
                        Default::default()
                    } else {
                        editor.value()
                    };
                self.draft_orientation = editor.orientation;
            }
            self.texture = None;
            self.linear_texture = None;
            self.grey_sampler = None;
            self.view.fit();
            self.render()?;
        }
        Ok(())
    }
    fn crop_canvas(&mut self, ui: &mut egui::Ui) {
        let (area, response) =
            ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
        ui.painter()
            .rect_filled(area, 0., crate::appearance::palette(ui.ctx()).canvas);
        if !self.crop_ready {
            ui.painter().text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                "正在加载完整裁切范围…",
                egui::FontId::proportional(16.),
                Color32::GRAY,
            );
            return;
        }
        let provenance = self.display_provenance();
        self.last_frame_provenance = Some(provenance);
        let settings = crate::raw_preview::DisplayState {
            settings: self.preview_settings(),
            provenance: Some(provenance),
            packed_source: None,
        };
        if let (Some(editor), Some(texture)) = (&mut self.crop_editor, &self.texture) {
            let display = editor.display();
            let (s, c) = editor.geometry.angle.to_radians().sin_cos();
            let bounds = Vec2::new(
                c.abs() * display.x + s.abs() * display.y,
                s.abs() * display.x + c.abs() * display.y,
            );
            let scale = (area.width() / bounds.x).min(area.height() / bounds.y) * 0.94;
            let rect = egui::Rect::from_center_size(area.center(), display * scale);
            let geometry = fastcull::crop::Geometry {
                rect: egui::Rect::from_center_size((display * 0.5).to_pos2(), bounds),
                angle: editor.geometry.angle,
            };
            let backdrop = egui::Rect::from_center_size(area.center(), bounds * scale);
            let uv = geometry.uvs(editor.size, editor.orientation);
            let painter = ui.painter_at(area);
            if let Some(preview) = &self.preview {
                if let Some(linear) = &self.linear_texture {
                    preview.paint_linear(&painter, area, backdrop, linear.clone(), uv, settings);
                } else {
                    preview.paint(&painter, area, backdrop, texture.id(), uv, settings);
                }
            } else {
                crate::ui::paint_uv(&painter, texture, backdrop, uv);
            }
            editor.overlay(ui, &response, rect);
        }
    }
    fn display_profile(&self) -> Option<String> {
        (self.profile_choice != fastcull::raw_color::requested_profile(&self.original)
            || self.profile_choice != self.initial_choice
            || (self.profile_choice == "Adobe Color" && self.profile_materialize))
            .then(|| self.profile_choice.clone())
    }
    fn scene_packet(&self) -> Result<String> {
        let mut updates = self.updates()?;
        updates.camera_profile = self.display_profile();
        updates.basic = BasicAdjustments::default();
        updates.rating = None;
        if self.crop_editor.is_some() {
            updates.crop = Some(Default::default());
            updates.orientation = Some(1);
        }
        if updates.empty() {
            Ok(self.render_packet.clone())
        } else {
            xmp::patch(&self.render_packet, &updates)
        }
    }
    fn refresh_recipe(&mut self) -> Result<fastcull::raw_recipe::Revision> {
        let updates = self.updates()?;
        if self.last_recipe_draft.as_ref().is_some_and(|draft| {
            draft.base == self.render_packet
                && draft.render_source == self.render_source
                && draft.nonce == self.nonce
                && draft.updates == updates
                && draft.light == self.enable_light
                && draft.color == self.enable_color
                && draft.crop == self.crop_editor.is_some()
        }) {
            return Ok(self.recipe_clock.revision());
        }
        let desired = xmp::patch(&self.render_packet, &updates)?;
        let scene = fastcull::raw_recipe::scene_packet(&self.scene_packet()?)?;
        let revision = self.recipe_clock.update(fastcull::raw_recipe::Snapshot {
            source: format!(
                "{:?}|{:?}|{}",
                self.recipe_source, self.render_source, self.nonce
            ),
            scene_packet: scene,
            packet: desired,
            light_enabled: self.enable_light,
            color_enabled: self.enable_color,
        });
        self.last_recipe_draft = Some(RecipeDraft {
            base: self.render_packet.clone(),
            render_source: self.render_source.clone(),
            nonce: self.nonce,
            updates,
            light: self.enable_light,
            color: self.enable_color,
            crop: self.crop_editor.is_some(),
        });
        if let Some(directory) = self.smoke_directory() {
            let _ = fs::create_dir_all(&directory);
            if let Some(snapshot) = self.recipe_clock.record() {
                let _ = fs::write(
                    directory.join(format!(
                        "recipe-{}-{}.txt",
                        revision.session, revision.sequence
                    )),
                    snapshot.serialize(),
                );
            }
        }
        Ok(revision)
    }
    fn display_provenance(&mut self) -> fastcull::raw_recipe::FrameProvenance {
        let invalid = self.refresh_recipe().is_err();
        let current = self.recipe_clock.revision();
        let mut value = if let Some((ticket, generation, profile)) = &self.frame_ticket {
            self.recipe_clock
                .frame(ticket, *generation, *profile)
                .unwrap_or(fastcull::raw_recipe::FrameProvenance {
                    requested: ticket.requested,
                    displayed: current,
                    generation: *generation,
                    profile_fingerprint: *profile,
                    provisional: true,
                })
        } else {
            fastcull::raw_recipe::FrameProvenance {
                displayed: current,
                provisional: true,
                ..Default::default()
            }
        };
        value.provisional |= invalid || self.preview_settings().wb != [1.; 3];
        value
    }
    fn render(&mut self) -> Result<()> {
        self.initial_pending = false;
        self.initial_full_fallback = false;
        self.prefetch_at = None;
        self.prefetching = false;
        if self.crop_editor.is_some() {
            self.crop_ready = false;
        }
        let packet = self.scene_packet()?;
        self.refresh_recipe()?;
        let mut recipe = DefaultHasher::new();
        packet.hash(&mut recipe);
        let recipe = recipe.finish();
        self.generation = self.worker.preview(PreviewJob {
            generation: 0,
            ticket: self.recipe_clock.ticket(),
            source: self.render_source.clone(),
            source_stamp: stamp(&self.render_source)?,
            identity_source: self.path.clone(),
            identity_stamp: self.source_stamp.clone(),
            packet,
            edge: if self.full { 0 } else { 1600 },
            nonce: self.nonce,
        });
        self.rendering = true;
        self.confirmed = false;
        self.changed_at = None;
        self.error = None;
        self.status = "本地 RAW 显影中…".into();
        let mut fields = self.recipe_clock.revision().fields();
        fields.extend([
            ("generation", self.generation.to_string()),
            ("full", self.full.to_string()),
            ("edge", if self.full { 0 } else { 1600 }.to_string()),
            ("nonce", self.nonce.to_string()),
            ("recipe", recipe.to_string()),
            (
                "exposure_uev",
                (self.exposure * 1_000_000.).round().to_string(),
            ),
        ]);
        fastcull::raw_trace::event("render_requested", fields);
        Ok(())
    }
    fn start_initial(&mut self) -> Result<()> {
        if !self.initial_pending || self.preparing {
            return Ok(());
        }
        self.full = initial_full_eligible(self.source_size, self.preview.is_some());
        self.render()?;
        self.initial_full_fallback = self.full;
        Ok(())
    }
    fn preview_settings(&self) -> crate::raw_preview::Settings {
        let exposure = if self.enable_light {
            self.exposure
        } else {
            self.original.exposure.unwrap_or(0) as f64 / 1e6
        };
        let basic = BasicControl::ALL.map(|c| {
            let enabled = match c {
                BasicControl::Vibrance | BasicControl::Saturation => self.enable_color,
                _ => self.enable_light,
            };
            (if enabled {
                self.basic.get(c)
            } else {
                self.original.basic.get(c)
            })
            .unwrap_or(0) as f32
                / 100.
        });
        crate::raw_preview::Settings {
            cull: [0.; 4],
            exposure: if self.linear_texture.is_some() {
                exposure as f32
            } else {
                (exposure - self.rendered_exposure) as f32
            },
            basic,
            wb: if self.linear_texture.is_some() {
                let desired = match self.balance {
                    Balance::Custom => self
                        .temperature
                        .parse::<f64>()
                        .ok()
                        .zip(self.tint.parse::<f64>().ok()),
                    Balance::Original => self.original.white_balance.as_ref().and_then(|w| {
                        (w.mode.as_deref() != Some("As Shot"))
                            .then_some(w)
                            .and_then(|w| {
                                w.temperature
                                    .map(|t| (f64::from(t), f64::from(w.tint.unwrap_or(0))))
                            })
                    }),
                    Balance::AsShot => None,
                };
                crate::raw_preview::white_balance_preview(self.rendered_wb, desired)
            } else {
                [1.; 3]
            },
        }
    }
    pub fn show(&mut self, ctx: &egui::Context) -> Response {
        let _ = self.refresh_recipe();
        let mut action = Action::None;
        let mut saved = None;
        let mut crop_action = crate::crop_ui::Action::None;
        while let Ok(event) = self.worker.receive.try_recv() {
            match event {
                Event::QuickFailed => {
                    if let Err(e) = self.start_initial() {
                        self.error = Some(format!("{e:#}"));
                    }
                }
                Event::Profiles(profiles) => self.profile_choices = profiles,
                Event::Dimensions { size, orientation } => {
                    self.source_size = Some(size);
                    if self.original.orientation.is_none() {
                        self.draft_orientation = orientation;
                        self.base_orientation = orientation;
                    }
                    if let Err(e) = self.start_initial() {
                        self.error = Some(format!("{e:#}"));
                    }
                }
                Event::Quick {
                    image,
                    ms,
                    size,
                    orientation,
                } => {
                    self.source_size = Some(size);
                    if self.original.orientation.is_none() {
                        self.draft_orientation = orientation;
                        self.base_orientation = orientation;
                    }
                    if let Some(dir) = self.smoke_directory() {
                        let _ = fs::create_dir_all(&dir);
                        let _ = fs::write(dir.join("quick-ms.txt"), format!("{ms:.3}"));
                    }
                    fastcull::raw_trace::event(
                        "quick_ready",
                        vec![
                            ("ms", format!("{ms:.3}")),
                            ("width", size.x.to_string()),
                            ("height", size.y.to_string()),
                        ],
                    );
                    if self.texture.is_none() {
                        self.sample = crate::raw_sample::SampleMap::from_image(&image).ok();
                        self.histogram = Some(crate::raw_histogram::Histogram::from_image(&image));
                        self.texture = Some(ctx.load_texture(
                            "raw-quick",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                        self.rendered_exposure = 0.;
                        self.status = "快速原片预览 · 正在后台显影".into();
                    }
                    if let Err(e) = self.start_initial() {
                        self.error = Some(format!("{e:#}"));
                    }
                }
                Event::Prepared(result) => {
                    self.preparing = false;
                    match result {
                        Ok((source, packet, mut values)) => {
                            let merged = (|| -> Result<String> {
                                let mut merged = xmp::merge_develop(
                                    self.packet.as_deref().unwrap_or(&xmp::template()),
                                    &packet,
                                )?;
                                // Rebase only successfully saved local edits, so a
                                // stale catalog export cannot undo a reset to zero.
                                let overrides = self.local_tone.updates();
                                if !overrides.empty() {
                                    merged = xmp::patch(&merged, &overrides)?;
                                    self.local_tone.apply(&mut values);
                                }
                                if self.source_orientation.is_none()
                                    && let Some(orientation) = values.orientation
                                {
                                    merged = xmp::patch(
                                        &merged,
                                        &Updates {
                                            orientation: Some(orientation),
                                            ..Default::default()
                                        },
                                    )?;
                                }
                                Ok(merged)
                            })();
                            let packet = match merged {
                                Ok(packet) => packet,
                                Err(error) => {
                                    self.ready = false;
                                    self.error = Some(format!("LR 配方合并失败：{error:#}"));
                                    continue;
                                }
                            };
                            values.orientation = self.source_orientation.or(values.orientation);
                            self.ready = true;
                            // A fresh LR export can contain changed mask payloads
                            // even if its XMP references have stayed identical.
                            let mut identity = DefaultHasher::new();
                            source.hash(&mut identity);
                            self.nonce.hash(&mut identity);
                            self.nonce = identity.finish();
                            self.render_source = source;
                            self.render_packet = packet.clone();
                            self.exposure_limits = exposure_limits(&packet);
                            self.basic = values.basic;
                            self.basic_ranges = BasicControl::ALL.map(|c| {
                                xmp::basic_range(&packet, c)
                                    .ok()
                                    .map(|r| (*r.start(), *r.end()))
                            });
                            self.original = values;
                            self.profile_choice = initial_profile(&self.path, &self.original);
                            self.initial_choice.clone_from(&self.profile_choice);
                            self.profile_materialize =
                                needs_payload(&self.profile_choice, Some(&self.render_packet));
                            self.draft_crop = self.original.crop.unwrap_or_default();
                            self.draft_orientation =
                                self.original.orientation.unwrap_or(self.draft_orientation);
                            self.base_orientation = self.draft_orientation;
                            self.rating = self.original.rating.unwrap_or(0);
                            self.exposure =
                                f64::from(self.original.exposure.unwrap_or(0)) / 1_000_000.;
                            self.temperature = self
                                .original
                                .white_balance
                                .as_ref()
                                .and_then(|v| v.temperature)
                                .map(|v| v.to_string())
                                .unwrap_or_default();
                            self.tint = self
                                .original
                                .white_balance
                                .as_ref()
                                .and_then(|v| v.tint)
                                .map(|v| v.to_string())
                                .unwrap_or_default();
                            let result = if self.initial_pending {
                                self.start_initial()
                            } else {
                                self.render()
                            };
                            if let Err(e) = result {
                                self.error = Some(format!("{e:#}"));
                            }
                        }
                        Err(e) => {
                            self.error = Some(e);
                            self.status = "未能读取 LR 显影设置".into();
                        }
                    }
                }
                Event::Scene {
                    generation,
                    ticket,
                    image,
                    ms,
                    cached,
                } if generation == self.generation && self.recipe_clock.accepts(&ticket) => {
                    self.rendering = false;
                    match image {
                        Ok(frame) => {
                            let frame = *frame;
                            self.frame_ticket =
                                Some((ticket, generation, frame.profile_fingerprint));
                            #[cfg(any(windows, target_os = "macos"))]
                            let resident = frame.resident.is_some();
                            #[cfg(not(any(windows, target_os = "macos")))]
                            let resident = false;
                            let pending_hue_sat = frame.pending_hue_sat.is_some();
                            if self.smoke_step == 0
                                && std::env::var_os("FASTCULL_RAW_FIRST_100_SMOKE").is_some()
                            {
                                self.view.hundred_percent();
                            }
                            self.crop_ready = self.crop_editor.is_some();
                            self.profile_status.clone_from(&frame.profile);
                            self.color_warning.clone_from(&frame.warning);
                            self.rendered_wb = frame.temperature.zip(frame.tint);
                            if let (Some(t), Some(tint)) = (frame.temperature, frame.tint) {
                                let wb = WhiteBalance::Custom {
                                    temperature: t.round() as u32,
                                    tint: tint.round() as i32,
                                };
                                if wb.valid() {
                                    self.effective_wb = Some(wb);
                                    if self.balance != Balance::Custom {
                                        self.temperature = format!("{t:.0}");
                                        self.tint = format!("{tint:.0}");
                                    }
                                }
                            }
                            let (image, grey) = crate::raw_preview::LinearImage::from_frame(frame);
                            self.grey_sampler = Some(grey);
                            self.histogram =
                                Some(crate::raw_histogram::Histogram::from_linear(&image));
                            self.sample = None;
                            let dimensions = image.size;
                            if let Some(preview) = &self.preview {
                                self.linear_texture = Some(preview.upload(image));
                                self.texture = Some(ctx.load_texture(
                                    "raw-linear-anchor",
                                    egui::ColorImage::filled([1, 1], Color32::TRANSPARENT),
                                    Default::default(),
                                ));
                            } else {
                                let mut settings = self.preview_settings();
                                settings.exposure = self.exposure as f32;
                                let encoded = egui::ColorImage {
                                    size: image.size,
                                    source_size: Vec2::new(
                                        image.size[0] as f32,
                                        image.size[1] as f32,
                                    ),
                                    pixels: image
                                        .pixels
                                        .iter()
                                        .map(|p| {
                                            let rgb = crate::raw_preview::evaluate_scene(
                                                [p[0], p[1], p[2]],
                                                settings,
                                                &image.recipe,
                                            );
                                            Color32::from_rgb(
                                                (rgb[0] * 255.).round() as u8,
                                                (rgb[1] * 255.).round() as u8,
                                                (rgb[2] * 255.).round() as u8,
                                            )
                                        })
                                        .collect(),
                                };
                                self.linear_texture = None;
                                self.texture = Some(ctx.load_texture(
                                    "raw-scene-software",
                                    encoded,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                            if self.source_size.is_none() {
                                self.source_size =
                                    Some(Vec2::new(dimensions[0] as f32, dimensions[1] as f32));
                            }
                            self.rendered_exposure = 0.;
                            self.confirmed = true;
                            let preloaded = self.prefetching || self.initial_full_fallback;
                            self.initial_full_fallback = false;
                            self.prefetching = false;
                            self.prefetch_at = (!self.full
                                && self.crop_editor.is_none()
                                && self.source_size.is_some_and(|s| {
                                    s.max_elem() > 1600. && s.x * s.y <= 60_000_000.
                                }))
                            .then(Instant::now);
                            self.error = None;
                            self.status = if preloaded {
                                "100% 已就绪".into()
                            } else {
                                format!(
                                    "浮点显影 · {} · {:.0} ms",
                                    if cached { "缓存" } else { "配置文件" },
                                    ms
                                )
                            };
                            if let Some(dir) = self.smoke_directory() {
                                use std::io::Write;
                                let _ = fs::create_dir_all(&dir);
                                if let Ok(mut file) = fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(dir.join("timings.tsv"))
                                {
                                    let _ = writeln!(
                                        file,
                                        "{generation}\t{cached}\t{ms:.3}\t{}\t{}\t{}",
                                        self.full, dimensions[0], dimensions[1]
                                    );
                                }
                            }
                            let mut fields = vec![
                                ("generation", generation.to_string()),
                                ("ms", format!("{ms:.3}")),
                                ("cached", cached.to_string()),
                                ("full", self.full.to_string()),
                                ("width", dimensions[0].to_string()),
                                ("height", dimensions[1].to_string()),
                                ("resident", resident.to_string()),
                                ("pending_hue_sat", pending_hue_sat.to_string()),
                                ("upload", (self.linear_texture.is_some()).to_string()),
                                (
                                    "wb_temperature",
                                    self.rendered_wb
                                        .map(|v| v.0.to_string())
                                        .unwrap_or_else(|| "null".into()),
                                ),
                                (
                                    "wb_tint",
                                    self.rendered_wb
                                        .map(|v| v.1.to_string())
                                        .unwrap_or_else(|| "null".into()),
                                ),
                            ];
                            fields.extend(fastcull::raw_trace::counters());
                            fields.extend(self.display_provenance().fields());
                            fastcull::raw_trace::event("scene_ready", fields);
                        }
                        Err(error) if self.initial_full_fallback => {
                            log::warn!("Initial full RAW failed; using fit: {error}");
                            self.full = false;
                            self.view.fit();
                            if let Err(e) = self.render() {
                                self.error = Some(format!("{e:#}"));
                            }
                        }
                        Err(error) if self.prefetching => {
                            log::warn!("RAW full preload: {error}");
                            self.prefetching = false;
                            self.prefetch_at = None;
                            self.full = false;
                            self.confirmed = self.texture.is_some();
                            self.status = "适屏显影就绪".into();
                        }
                        Err(error) => {
                            if self.frame_ticket.is_none() && !self.dirty() {
                                // A usable embedded preview is not a developed
                                // scene. Don't allow edits on a failed first
                                // render; keep reload and close available.
                                self.ready = false;
                            }
                            self.status = "RAW 显影失败".into();
                            self.error = Some(error);
                        }
                    }
                }
                Event::Saved {
                    revision,
                    result,
                    packet,
                    source_stamp,
                } => {
                    self.saving = false;
                    if let Some(packet) = packet {
                        self.packet = Some(packet);
                    }
                    if let Some(stamp) = source_stamp {
                        self.source_stamp = stamp;
                    }
                    match result {
                        Ok((values, updates)) => {
                            self.last_saved_revision = Some(revision);
                            let latest = revision == self.recipe_clock.revision();
                            if let Some(profile) = &updates.camera_profile {
                                self.initial_choice.clone_from(profile);
                                self.profile_materialize = false;
                            }
                            self.save_error = None;
                            self.source_orientation = values.orientation;
                            self.original = values;
                            self.base_orientation = self.draft_orientation;
                            if latest {
                                self.balance = Balance::Original;
                            }
                            self.render_packet = self.packet.clone().unwrap_or_else(xmp::template);
                            self.exposure_limits = exposure_limits(&self.render_packet);
                            self.status = if latest {
                                "已保存显影调整 · sRGB"
                            } else {
                                "较早版本已保存 · 当前草稿尚未保存"
                            }
                            .into();
                            self.error = None;
                            // Applying a crop invalidates the previous texture. A
                            // manual save must still leave a fresh image visible.
                            if (self.texture.is_none() || self.rendering)
                                && let Err(error) = self.render()
                            {
                                self.error = Some(format!("{error:#}"));
                            }
                            let mut fields = revision.fields();
                            fields.extend([
                                ("ok", "true".into()),
                                (
                                    "current_recipe_revision",
                                    self.recipe_clock.revision().sequence.to_string(),
                                ),
                                ("exposure_uev", updates.exposure.unwrap_or(0).to_string()),
                            ]);
                            fastcull::raw_trace::event("save_done", fields);
                            saved = Some(updates);
                        }
                        Err(e) => {
                            let mut fields = revision.fields();
                            fields.extend([
                                ("ok", "false".into()),
                                ("error", fastcull::raw_trace::string(&e)),
                            ]);
                            fastcull::raw_trace::event("save_done", fields);
                            self.save_error = Some(e.clone());
                            self.error = Some(e);
                        }
                    }
                }
                Event::Scene {
                    generation, ticket, ..
                } => {
                    let mut fields = ticket.requested.fields();
                    fields.extend([
                        ("generation", generation.to_string()),
                        ("wanted_generation", self.generation.to_string()),
                        (
                            "current_recipe_revision",
                            self.recipe_clock.revision().sequence.to_string(),
                        ),
                    ]);
                    fastcull::raw_trace::event("scene_discarded", fields);
                }
            }
        }
        let mut save_shortcut = false;
        if self.ready
            && !self.saving
            && !self.confirm_reload
            && !ctx.wants_keyboard_input()
            && !egui::Popup::is_any_open(ctx)
        {
            // Holding a toggle key must not commit a just-opened crop,
            // alternate between fit/100%, or queue extra saves.
            ctx.input_mut(|i| {
                i.events.retain(|event| {
                    !matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::T
                                | egui::Key::Z
                                | egui::Key::F
                                | egui::Key::O
                                | egui::Key::S
                                | egui::Key::Enter
                                | egui::Key::Escape,
                            pressed: true,
                            repeat: true,
                            ..
                        }
                    )
                });
            });
            self.focus_overlay.shortcut(ctx);
            save_shortcut =
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
            ctx.input_mut(|i| {
                i.events.retain(|event| {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        repeat,
                        ..
                    } = event
                        && modifiers.is_none()
                        && let Some(rating) = [
                            egui::Key::Num0,
                            egui::Key::Num1,
                            egui::Key::Num2,
                            egui::Key::Num3,
                            egui::Key::Num4,
                            egui::Key::Num5,
                        ]
                        .iter()
                        .position(|k| k == key)
                    {
                        if !repeat {
                            self.rating = rating as u8;
                        }
                        return false;
                    }
                    true
                })
            });
            if let Some(editor) = &mut self.crop_editor {
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    crop_action = crate::crop_ui::Action::Cancel;
                } else if ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                        || i.consume_key(egui::Modifiers::NONE, egui::Key::T)
                }) {
                    crop_action = crate::crop_ui::Action::Apply;
                } else if ctx.input_mut(|i| {
                    i.consume_key(
                        egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                        egui::Key::Z,
                    ) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y)
                }) {
                    editor.redo();
                } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
                    editor.undo();
                }
            } else {
                if self.picking
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.picking = false;
                }
                if ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Z)
                        || i.consume_key(egui::Modifiers::NONE, egui::Key::F)
                }) {
                    if self.view.is_fit() {
                        self.view.hundred_percent();
                    } else {
                        self.view.fit();
                    }
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::T))
                    && let Err(error) = self.begin_crop()
                {
                    self.error = Some(format!("{error:#}"));
                }
            }
        }
        egui::TopBottomPanel::top("raw-edit-title").show(ctx, |ui| {
            ui.horizontal(|ui| {
                crate::appearance::control(ui);
                ui.strong("RAW 编辑");
                let name = self.path.file_name().unwrap_or_default().to_string_lossy();
                ui.allocate_ui_with_layout(
                    Vec2::new((ui.available_width() * 0.48).max(40.), 22.),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(egui::Label::new(name).truncate())
                            .on_hover_text(self.path.display().to_string());
                    },
                );
                if self.rendering || self.saving || self.preparing {
                    ui.spinner();
                }
                if let Some(error) = &self.error {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(error).color(ui.visuals().error_fg_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(error);
                } else {
                    ui.add(egui::Label::new(egui::RichText::new(&self.status).weak()).truncate())
                        .on_hover_text(&self.status);
                }
            });
        });
        let mut histogram_slot = None;
        egui::SidePanel::right("raw-edit-controls")
            .exact_width(346.)
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).panel)
                    .inner_margin(14.),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6., 5.);
                ui.spacing_mut().interact_size.y = 24.;
                ui.spacing_mut().slider_rail_height = 3.;
                if self.crop_editor.is_some()
                    && save_shortcut
                    && matches!(crop_action, crate::crop_ui::Action::None)
                    && self.crop_ready
                    && !self.rendering
                    && self.changed_at.is_none()
                {
                    save_shortcut = false;
                    self.retry_save();
                    if let Err(error) = self.auto_save() {
                        self.error = Some(format!("{error:#}"));
                    }
                }
                if let Some(editor) = &mut self.crop_editor {
                    ui.weak("应用后返回调色，保存时写入 XMP");
                    ui.add_enabled_ui(!self.saving, |ui| {
                        let clicked = editor.controls(ui);
                        if !matches!(clicked, crate::crop_ui::Action::None) {
                            crop_action = clicked;
                        }
                    });
                    return;
                }
                egui::TopBottomPanel::bottom("raw-actions")
                    .show_separator_line(false)
                    .frame(egui::Frame::new().inner_margin(egui::Margin {
                        top: 5,
                        ..Default::default()
                    }))
                    .show_inside(ui, |ui| {
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.weak("星级");
                            crate::ui::rating_control(
                                ui,
                                &mut self.rating,
                                self.ready && !self.saving,
                            );
                            if ui
                                .add_enabled(
                                    self.ready && !self.saving && self.source_size.is_some(),
                                    egui::Button::new("裁切 T"),
                                )
                                .clicked()
                                && let Err(error) = self.begin_crop()
                            {
                                self.error = Some(format!("{error:#}"));
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.weak("查看");
                            for (fit, label) in [(true, "适配"), (false, "1:1")] {
                                if ui
                                    .add_enabled(
                                        !self.saving && self.ready && self.crop_editor.is_none(),
                                        egui::Button::new(label).selected(if fit {
                                            self.view.is_fit()
                                        } else {
                                            !self.view.is_fit()
                                                && (self.view.scale() - 1.).abs() < 0.001
                                        }),
                                    )
                                    .clicked()
                                {
                                    if fit {
                                        self.view.fit();
                                    } else {
                                        self.view.hundred_percent();
                                    }
                                }
                            }
                            let mut percent = self.view.scale() * 100.;
                            if ui
                                .add_enabled(
                                    !self.saving && self.ready && self.crop_editor.is_none(),
                                    egui::DragValue::new(&mut percent)
                                        .range(1.0..=800.0)
                                        .speed(1.)
                                        .fixed_decimals(0)
                                        .suffix("%"),
                                )
                                .on_hover_text("拖动或输入缩放比例 · F 或 Z 切换适配与原始像素")
                                .changed()
                            {
                                self.view.set_scale(percent / 100.);
                            }
                            ui.separator();
                            self.focus_overlay.control(ui);
                        });
                        let valid = self.updates();
                        if let Err(error) = &valid {
                            ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                        }
                        let pending = !valid.as_ref().is_ok_and(|changes| changes.empty())
                            || self.crop_editor.is_some();
                        let can_save = !self.saving
                            && self.ready
                            && valid.is_ok()
                            && pending
                            && (self.confirmed || self.crop_ready || self.prefetching)
                            && (!self.rendering || self.prefetching)
                            && self.changed_at.is_none();
                        if ui
                            .add_enabled_ui(can_save, |ui| {
                                ui.add_sized(
                                    [ui.available_width(), 32.],
                                    egui::Button::new(
                                        egui::RichText::new("保存调整到 XMP").color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(49, 102, 211)),
                                )
                            })
                            .inner
                            .on_hover_text("保存调整并继续编辑（Ctrl/Cmd+S）")
                            .on_disabled_hover_text(if pending {
                                "等待预览更新或修正输入后再保存"
                            } else {
                                "没有未保存的调整"
                            })
                            .clicked()
                            || (can_save && save_shortcut)
                        {
                            self.retry_save();
                            if let Err(error) = self.auto_save() {
                                self.error = Some(format!("{error:#}"));
                            }
                        }
                        ui.horizontal(|ui| {
                            let width = (ui.available_width() - ui.spacing().item_spacing.x) * 0.5;
                            if ui
                                .add_enabled(
                                    !self.saving && !self.preparing,
                                    egui::Button::new("重新读取").min_size(Vec2::new(width, 26.)),
                                )
                                .on_hover_text("从磁盘重新读取 RAW 和显影设置")
                                .clicked()
                            {
                                if pending {
                                    self.confirm_reload = true;
                                } else {
                                    action = Action::Reload;
                                }
                            }
                            if ui
                                .add_enabled(
                                    !self.saving,
                                    egui::Button::new(if pending {
                                        "保存并关闭"
                                    } else {
                                        "关闭窗口"
                                    })
                                    .min_size(Vec2::new(width, 26.)),
                                )
                                .on_hover_text(if pending {
                                    "关闭前自动保存 XMP"
                                } else {
                                    "关闭 RAW 编辑窗口"
                                })
                                .clicked()
                            {
                                action = Action::Close;
                            }
                        });
                    });
                if self.crop_editor.is_some() {
                    return;
                }
                if self.histogram.is_some() {
                    histogram_slot = Some(crate::raw_histogram::Histogram::allocate(ui));
                } else {
                    ui.strong("直方图");
                    ui.add_space(crate::raw_histogram::plot_height(ui));
                    ui.weak("正在加载预览…");
                }
                let (mut show_tone, mut show_color) = (false, false);
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 24.),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        if ctx.content_rect().height() < 840. {
                            show_color = ui
                                .button("颜色 ↓")
                                .on_hover_text("定位到白平衡与饱和度")
                                .clicked();
                            show_tone = ui
                                .button("明暗 ↑")
                                .on_hover_text("返回配置文件与明暗调整")
                                .clicked();
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&self.profile_status).weak())
                                    .truncate(),
                            )
                            .on_hover_text(
                                self.color_warning.as_deref().unwrap_or(
                                    "本地高精度显影；默认色调与滑块模型仍可能与 LR 不同。",
                                ),
                            );
                        });
                    },
                );
                ui.separator();
                // Keep the scrollbar visible when the color section is below
                // the fold. Reserve its own width, clear of the value fields.
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                ui.spacing_mut().scroll.bar_width = 6.;
                ui.spacing_mut().scroll.foreground_color = true;
                egui::ScrollArea::vertical()
                    .id_salt("raw-adjustments")
                    .animated(false)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if show_tone {
                            ui.scroll_to_cursor(Some(egui::Align::TOP));
                        }
                        let (mut native_changed, mut changed) = (false, false);
                        ui.add_enabled_ui(!self.saving && self.ready, |ui| {
                            native_changed |= ui
                                .horizontal(|ui| {
                                    profile_picker(
                                        ui,
                                        &mut self.profile_choice,
                                        &self.profile_choices,
                                    )
                                })
                                .inner;
                            ui.add_space(5.);
                            ui.separator();
                            section_header(
                                ui,
                                "明暗",
                                &mut self.enable_light,
                                "预览亮度调整；不改保存参数",
                            );
                            match &self.exposure_limits {
                                Ok((min, max)) => {
                                    changed |= adjustment_slider(
                                        ui,
                                        "曝光",
                                        &mut self.exposure,
                                        f64::from(*min) / 1e6..=f64::from(*max) / 1e6,
                                        0.01,
                                        false,
                                        "",
                                    )
                                }
                                Err(error) => {
                                    ui.weak(format!("无法编辑曝光：{error}"));
                                }
                            }
                            for (index, label) in ["对比度", "高光", "阴影", "白色", "黑色"]
                                .iter()
                                .enumerate()
                            {
                                changed |= basic_slider(
                                    ui,
                                    &mut self.basic,
                                    BasicControl::ALL[index],
                                    self.basic_ranges[index],
                                    label,
                                );
                            }
                            ui.add_space(5.);
                            ui.separator();
                            if show_color {
                                ui.scroll_to_cursor(Some(egui::Align::TOP));
                            }
                            section_header(
                                ui,
                                "颜色",
                                &mut self.enable_color,
                                "预览饱和度调整；白平衡以 RAW 显影为准，不改保存参数",
                            );
                            ui.horizontal(|ui| {
                                ui.label("白平衡");
                                let before = self.balance;
                                egui::ComboBox::from_id_salt("raw-wb")
                                    .width(120.)
                                    .selected_text(match self.balance {
                                        Balance::Original => "保留原设置",
                                        Balance::AsShot => "原片",
                                        Balance::Custom => "自定义",
                                    })
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.balance,
                                            Balance::Original,
                                            "保留原设置",
                                        );
                                        ui.selectable_value(
                                            &mut self.balance,
                                            Balance::AsShot,
                                            "原片",
                                        );
                                        ui.selectable_value(
                                            &mut self.balance,
                                            Balance::Custom,
                                            "自定义",
                                        );
                                    });
                                if before != self.balance {
                                    if self.balance == Balance::Custom {
                                        if self.temperature.parse::<u32>().is_err() {
                                            self.temperature = "6500".into();
                                        }
                                        if self.tint.parse::<i32>().is_err() {
                                            self.tint = "0".into();
                                        }
                                    }
                                    native_changed = true;
                                }
                                if ui
                                    .add_enabled(
                                        self.confirmed
                                            && (self.grey_sampler.is_some()
                                                || self.sample.is_some()),
                                        egui::Button::new(if self.picking {
                                            "取消"
                                        } else {
                                            "吸管"
                                        }),
                                    )
                                    .on_hover_text("点击图中未剪切的中性灰或白区域估算白平衡")
                                    .clicked()
                                {
                                    self.picking = !self.picking;
                                }
                            });
                            let mut temperature = self.temperature.parse::<f64>().unwrap_or(6500.);
                            let mut tint = self.tint.parse::<f64>().unwrap_or(0.);
                            let wb_changed = adjustment_slider(
                                ui,
                                "色温",
                                &mut temperature,
                                2000.0..=50000.0,
                                1.,
                                true,
                                "",
                            ) | adjustment_slider(
                                ui,
                                "色调",
                                &mut tint,
                                -150.0..=150.0,
                                1.,
                                false,
                                "",
                            );
                            if wb_changed {
                                self.balance = Balance::Custom;
                                self.temperature = format!("{temperature:.0}");
                                self.tint = format!("{tint:.0}");
                                native_changed = true;
                            }
                            for (index, label) in ["自然饱和度", "饱和度"].iter().enumerate()
                            {
                                let c = index + 5;
                                changed |= basic_slider(
                                    ui,
                                    &mut self.basic,
                                    BasicControl::ALL[c],
                                    self.basic_ranges[c],
                                    label,
                                );
                            }
                            if native_changed {
                                self.changed_at = Some(Instant::now());
                                self.generation =
                                    self.worker.generation.fetch_add(1, Ordering::Relaxed) + 1;
                                self.confirmed = false;
                                self.status = "实时预览 · 后台更新 RAW".into();
                            }
                            if changed {
                                self.error = None;
                            }
                        });
                        if let Some(error) = &self.error {
                            ui.separator();
                            ui.colored_label(ui.visuals().error_fg_color, error);
                        }
                        ui.add_space(8.);
                        egui::CollapsingHeader::new("显影信息").show(ui, |ui| {
                            ui.weak("线性浮点 · ProPhoto → sRGB");
                            ui.weak(format!("已应用：{}", self.profile_status));
                            if let Some(profile) = &self.original.camera_profile {
                                ui.weak(format!("XMP 配置文件：{profile}"));
                            }
                            if let Some(warning) = &self.color_warning {
                                ui.colored_label(Color32::from_rgb(220, 185, 110), warning);
                            }
                            if let Some(version) = &self.original.process_version {
                                ui.weak(format!("处理版本：{version}"));
                            }
                        });
                    });
            });
        let mut frame_plan = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.crop_editor.is_some() {
                self.crop_canvas(ui);
                return;
            }
            let (area, response) =
                ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
            ui.painter()
                .rect_filled(area, 0., crate::appearance::palette(ui.ctx()).canvas);
            if let Some(texture) = self.texture.clone() {
                let pixels = self
                    .source_size
                    .map(|size| {
                        self.draft_crop
                            .geometry(size, self.draft_orientation)
                            .rect
                            .size()
                    })
                    .unwrap_or_else(|| {
                        self.linear_texture
                            .as_ref()
                            .map_or_else(|| texture.size_vec2(), |t| t.size_vec2())
                    });
                let rect = self
                    .view
                    .interact(ui, area, &response, pixels, self.picking);
                if self.picking {
                    ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                }
                if self.picking
                    && response.clicked()
                    && let Some(position) = response.interact_pointer_pos()
                {
                    let uv = [
                        (position.x - rect.min.x) / rect.width(),
                        (position.y - rect.min.y) / rect.height(),
                    ];
                    let estimate = (|| -> Result<_> {
                        if let Some(sampler) = &self.grey_sampler {
                            return Ok(crate::raw_sample::WhiteBalanceEstimate {
                                white_balance: sampler.estimate(uv)?,
                                used_initial_guess: false,
                            });
                        }
                        let rgb = self
                            .sample
                            .as_ref()
                            .context("请先加载 RAW 预览")?
                            .sample(uv)?;
                        crate::raw_sample::estimate(rgb, self.effective_wb)
                    })();
                    match estimate {
                        Ok(result) => {
                            if let WhiteBalance::Custom { temperature, tint } = result.white_balance
                            {
                                self.balance = Balance::Custom;
                                self.temperature = temperature.to_string();
                                self.tint = tint.to_string();
                                self.changed_at = Some(Instant::now());
                                self.confirmed = false;
                                self.picking = false;
                                self.status = if result.used_initial_guess {
                                    "灰点估算 · 正在重新显影，可继续微调".into()
                                } else {
                                    "灰点取样 · 正在重新显影".into()
                                };
                            }
                        }
                        Err(error) => self.error = Some(format!("取样失败：{error:#}")),
                    }
                }
                let provenance = self.display_provenance();
                let settings = self.preview_settings();
                frame_plan = Some((settings, provenance));
                self.last_frame_provenance = Some(provenance);
                let display = crate::raw_preview::DisplayState {
                    settings,
                    provenance: Some(provenance),
                    packed_source: None,
                };
                if let Some(preview) = &self.preview {
                    let uv = [
                        egui::pos2(0., 0.),
                        egui::pos2(1., 0.),
                        egui::pos2(1., 1.),
                        egui::pos2(0., 1.),
                    ];
                    if let Some(linear) = &self.linear_texture {
                        preview.paint_linear(
                            &ui.painter().with_clip_rect(area),
                            area,
                            rect,
                            linear.clone(),
                            uv,
                            display,
                        );
                    } else {
                        preview.paint(
                            &ui.painter().with_clip_rect(area),
                            area,
                            rect,
                            texture.id(),
                            [
                                egui::pos2(0., 0.),
                                egui::pos2(1., 0.),
                                egui::pos2(1., 1.),
                                egui::pos2(0., 1.),
                            ],
                            display,
                        );
                    }
                } else {
                    ui.painter().with_clip_rect(area).image(
                        texture.id(),
                        rect,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                        Color32::WHITE,
                    );
                }
                if let Some(size) = self.source_size {
                    self.focus_overlay.paint(
                        ui.painter(),
                        &self.path,
                        area,
                        rect,
                        size,
                        self.draft_orientation,
                        self.draft_crop,
                    );
                }
            } else {
                ui.painter().text(
                    area.center(),
                    egui::Align2::CENTER_CENTER,
                    if self.error.is_some() {
                        "预览加载失败，可点击「重新读取」重试"
                    } else {
                        "正在后台加载 RAW / XMP…"
                    },
                    egui::FontId::proportional(16.),
                    Color32::GRAY,
                );
            }
        });
        if let (Some(slot), Some((settings, provenance)), Some(histogram)) =
            (histogram_slot, frame_plan, self.histogram.as_mut())
        {
            histogram.present(slot, settings, provenance);
        }
        // Quality and view scale are independent: replacing the 1600px preview
        // with full detail must not move the image or change the displayed zoom.
        if self.view.needs_full()
            && !self.full
            && self.ready
            && !self.saving
            && self.crop_editor.is_none()
        {
            self.full = true;
            if let Err(error) = self.render() {
                self.error = Some(format!("{error:#}"));
            }
        }
        let crop_result = match crop_action {
            crate::crop_ui::Action::Apply => self.finish_crop(true),
            crate::crop_ui::Action::Cancel => self.finish_crop(false),
            crate::crop_ui::Action::None => Ok(()),
        };
        if let Err(error) = crop_result {
            self.error = Some(format!("{error:#}"));
        }
        // Prepare one bounded full-resolution image while the user examines fit.
        // New WB/profile/crop work supersedes this generation through the same
        // worker cancellation route; exposure stays in the live GPU recipe.
        if self
            .prefetch_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
            && !self.full
            && !self.rendering
            && !self.saving
            && !self.preparing
            && self.ready
            && self.confirmed
            && self.changed_at.is_none()
            && self.crop_editor.is_none()
            && !ctx.input(|i| i.pointer.primary_down())
            && self
                .source_size
                .is_some_and(|s| s.max_elem() > 1600. && s.x * s.y <= 60_000_000.)
        {
            self.full = true;
            match self.render() {
                Ok(()) => {
                    self.prefetching = true;
                    self.confirmed = true;
                    self.status = "适屏就绪 · 正在准备 100%".into();
                    log::info!("RAW full preload queued");
                }
                Err(error) => {
                    self.full = false;
                    self.prefetch_at = None;
                    log::warn!("RAW full preload queue: {error:#}");
                }
            }
        }
        if self
            .changed_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
            && !ctx.input(|i| i.pointer.primary_down())
            && !self.saving
            && let Err(e) = self.render()
        {
            self.error = Some(format!("{e:#}"));
            self.changed_at = None;
        }
        if self.rendering
            || self.saving
            || self.preparing
            || self.changed_at.is_some()
            || (self.prefetch_at.is_some() && !self.full)
        {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
        if let Some(error) = self.preview.as_ref().and_then(|p| p.error()) {
            self.error = Some(format!("显影预览失败：{error}"));
        }
        if self.texture.is_some() {
            let settings = self.preview_settings();
            if self.last_display != Some(settings) {
                self.last_display = Some(settings);
                let join = |values: &[f32]| {
                    values
                        .iter()
                        .map(|v| format!("{v:.6}"))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                self.trace_display_frame(vec![
                    ("exposure", format!("{:.6}", settings.exposure)),
                    ("basic", fastcull::raw_trace::string(&join(&settings.basic))),
                    ("wb", fastcull::raw_trace::string(&join(&settings.wb))),
                    (
                        "temperature",
                        fastcull::raw_trace::string(&self.temperature),
                    ),
                    ("tint", fastcull::raw_trace::string(&self.tint)),
                    ("generation", self.generation.to_string()),
                    ("rendering", self.rendering.to_string()),
                    (
                        "since_change_ms",
                        self.changed_at.map_or_else(
                            || "null".into(),
                            |t| format!("{:.3}", t.elapsed().as_secs_f64() * 1000.),
                        ),
                    ),
                ]);
            }
        }
        if self.confirm_reload {
            let dialog = egui::Modal::new(egui::Id::new("raw-reload-confirm")).show(ctx, |ui| {
                ui.heading("放弃未保存的调整？");
                ui.label("重新读取将丢弃当前草稿和未完成的裁切。");
                ui.horizontal(|ui| {
                    if ui.button("继续编辑").clicked() {
                        self.confirm_reload = false;
                    }
                    if ui.button("放弃并重新读取").clicked() {
                        self.confirm_reload = false;
                        action = Action::Reload;
                    }
                });
            });
            if dialog.should_close() {
                self.confirm_reload = false;
            }
        }
        self.smoke(ctx);
        Response { action, saved }
    }
    fn trace_edit_input(&mut self, mut fields: Vec<(&'static str, String)>) {
        let _ = self.refresh_recipe();
        fields.extend(self.recipe_clock.revision().fields());
        fastcull::raw_trace::event("edit_input", fields);
    }
    fn trace_display_frame(&self, mut fields: Vec<(&'static str, String)>) {
        if let Some(p) = self.last_frame_provenance {
            fields.extend(p.fields());
        }
        fastcull::raw_trace::event("display_frame", fields);
    }
    pub fn saved_revision(&self) -> Option<fastcull::raw_recipe::Revision> {
        self.last_saved_revision
    }
    pub fn frame_provenance(&self) -> Option<fastcull::raw_recipe::FrameProvenance> {
        self.last_frame_provenance
    }
    fn smoke_directory(&self) -> Option<PathBuf> {
        std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR").map(|p| {
            let root = PathBuf::from(p);
            if std::env::var_os("FASTCULL_RAW_REUSE_SMOKE").is_some() {
                root.join(self.path.file_stem().unwrap_or_default())
            } else {
                root
            }
        })
    }
    fn smoke(&mut self, ctx: &egui::Context) {
        let Some(directory) = self.smoke_directory() else {
            return;
        };
        fs::create_dir_all(&directory).unwrap();
        for event in ctx.input(|i| i.events.clone()) {
            if let egui::Event::Screenshot {
                image, user_data, ..
            } = event
                && let Some(name) = user_data.data.and_then(|v| {
                    v.downcast_ref::<(String, Option<fastcull::raw_recipe::FrameProvenance>)>()
                        .cloned()
                })
            {
                let (name, provenance) = name;
                // The screenshot returns asynchronously. Keep the recipe from
                // its request frame, even if newer input arrives before it.
                let mut fields = provenance.map_or_else(Vec::new, |p| p.fields());
                fields.push(("name", fastcull::raw_trace::string(&name)));
                fastcull::raw_trace::event("capture", fields);
                if name == "00-loaded.png"
                    && std::env::var_os("FASTCULL_RAW_FIRST_100_SMOKE").is_some()
                {
                    assert!(!self.view.is_fit() && self.full && !self.rendering);
                    fs::write(
                        directory.join("first-100-capture-us.txt"),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_micros()
                            .to_string(),
                    )
                    .unwrap();
                }
                let file = fs::File::create(directory.join(name)).unwrap();
                let mut png = png::Encoder::new(file, image.size[0] as u32, image.size[1] as u32);
                png.set_color(png::ColorType::Rgba);
                png.set_depth(png::BitDepth::Eight);
                let rgba: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                png.write_header().unwrap().write_image_data(&rgba).unwrap();
            }
        }
        if let Some(error) = &self.error {
            fs::write(directory.join("error.txt"), error).unwrap();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.smoke_at.elapsed() > Duration::from_secs(180) {
            fs::write(directory.join("error.txt"), "RAW editor smoke timeout").unwrap();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let capture_provenance = self.frame_provenance();
        let request = |name: &str| {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new((
                name.to_owned(),
                capture_provenance,
            ))))
        };
        // Measure the very next painted WB frame before queuing sensor work.
        // This path is enabled only by the native latency acceptance harness.
        if self.smoke_step == 9 {
            let gain = self.preview_settings().wb;
            assert!(gain.iter().all(|v| v.is_finite()));
            if self.rendered_wb != Some((4850., 17.)) {
                assert_ne!(gain, [1.; 3]);
            }
            let elapsed = self.smoke_at.elapsed().as_secs_f64() * 1000.;
            fs::write(
                directory.join("immediate-wb.txt"),
                format!(
                    "paint_ms={elapsed:.3} gain={gain:?} rendering={}\n",
                    self.rendering
                ),
            )
            .unwrap();
            fastcull::raw_trace::event(
                "wb_immediate",
                vec![
                    ("paint_ms", format!("{elapsed:.3}")),
                    ("rendering", self.rendering.to_string()),
                ],
            );
            request("01-immediate-wb.png");
            self.smoke_step = 10;
            ctx.request_repaint();
            return;
        }
        if self.smoke_step == 10 {
            if directory.join("01-immediate-wb.png").is_file() {
                self.render().unwrap();
                self.smoke_step = 2;
            }
            ctx.request_repaint();
            return;
        }
        if self.smoke_step == 11 {
            let before: u64 = fs::read_to_string(directory.join("preload-generation.txt"))
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(
                self.generation, before,
                "100% queued a new decode despite completed preload"
            );
            assert!(!self.rendering && self.full && !self.view.is_fit());
            fs::write(
                directory.join("preloaded-100.txt"),
                format!(
                    "paint_ms={:.3} generation={} rendering=false full=true",
                    self.smoke_at.elapsed().as_secs_f64() * 1000.,
                    self.generation
                ),
            )
            .unwrap();
            request("00-preloaded-100.png");
            self.smoke_step = 12;
            return;
        }
        // Let the preload screenshot drain before the latency step so its GPU
        // readback does not pollute the input-to-next-frame marker.
        if self.smoke_step == 12 {
            if directory.join("00-preloaded-100.png").is_file() {
                self.smoke_step = 8;
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_millis(20));
            }
            return;
        }
        if self.texture.is_none()
            || self.rendering
            || self.saving
            || self.preparing
            || self.changed_at.is_some()
        {
            return;
        }
        match self.smoke_step {
            0 => {
                if std::env::var_os("FASTCULL_RAW_FIRST_DETAIL_SMOKE").is_some() {
                    assert!(self.full, "first native frame was only a fit preview");
                    #[cfg(any(windows, target_os = "macos"))]
                    if self
                        .linear_texture
                        .as_ref()
                        .is_some_and(|t| !t.ready_for_display())
                    {
                        ctx.request_repaint();
                        return;
                    }
                    fs::write(
                        directory.join("first-detail-ms.txt"),
                        format!("{:.3}", self.smoke_at.elapsed().as_secs_f64() * 1000.),
                    )
                    .unwrap();
                }
                request("00-loaded.png");
                self.smoke_step = 1;
                self.smoke_at = Instant::now();
            }
            1 if directory.join("00-loaded.png").is_file() => {
                if std::env::var_os("FASTCULL_RAW_INSPECT_ONLY").is_some() {
                    fs::write(
                        directory.join("result.txt"),
                        format!(
                            "inspect=true dirty={} full={} exposure={}",
                            self.dirty(),
                            self.full,
                            self.original.exposure.unwrap_or_default()
                        ),
                    )
                    .unwrap();
                    self.smoke_step = 30;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                if std::env::var_os("FASTCULL_RAW_PRELOAD_SMOKE").is_some() {
                    if !self.full || self.rendering {
                        ctx.request_repaint_after(Duration::from_millis(50));
                        return;
                    }
                    #[cfg(any(windows, target_os = "macos"))]
                    if self
                        .linear_texture
                        .as_ref()
                        .is_some_and(|t| !t.ready_for_display())
                    {
                        ctx.request_repaint();
                        return;
                    }
                    fs::write(
                        directory.join("preload-generation.txt"),
                        self.generation.to_string(),
                    )
                    .unwrap();
                    fs::write(
                        directory.join("preload-ready-ms.txt"),
                        format!("{:.3}", self.smoke_at.elapsed().as_secs_f64() * 1000.),
                    )
                    .unwrap();
                    fastcull::raw_trace::event(
                        "preload_switch",
                        vec![("generation", self.generation.to_string())],
                    );
                    self.view.set_scale(1.);
                    self.smoke_step = 11;
                    self.smoke_at = Instant::now();
                    ctx.request_repaint();
                    return;
                }
                // Re-request the exact same recipe to measure a real cache hit.
                self.render().unwrap();
                self.smoke_step = 8;
            }
            8 => {
                if std::env::var_os("FASTCULL_RAW_DRAG_SMOKE").is_some() {
                    self.drag_index = 0;
                    self.smoke_step = 20;
                    ctx.request_repaint();
                    return;
                }
                self.exposure = (self.exposure + 0.5).min(5.);
                self.balance = Balance::Custom;
                self.basic = BasicAdjustments {
                    contrast: Some(20),
                    highlights: Some(-35),
                    shadows: Some(25),
                    whites: Some(15),
                    blacks: Some(-10),
                    vibrance: Some(20),
                    saturation: Some(10),
                };
                self.temperature = "4850".into();
                self.tint = "17".into();
                self.trace_edit_input(vec![
                    (
                        "exposure_uev",
                        (self.exposure * 1_000_000.).round().to_string(),
                    ),
                    ("temperature", "4850".into()),
                    ("tint", "17".into()),
                    (
                        "basic",
                        fastcull::raw_trace::string("20,-35,25,15,-10,20,10"),
                    ),
                ]);
                if let Ok(profile) = std::env::var("FASTCULL_RAW_EDIT_SMOKE_PROFILE") {
                    assert!(
                        self.profile_choices.iter().any(|p| p.name == profile),
                        "smoke profile not available"
                    );
                    self.profile_choice = profile;
                }
                if std::env::var_os("FASTCULL_RAW_LATENCY_SMOKE").is_some() {
                    self.smoke_step = 9;
                    self.smoke_at = Instant::now();
                    ctx.request_repaint();
                } else {
                    self.render().unwrap();
                    self.smoke_step = 2;
                }
            }
            2 => {
                request("01-edited.png");
                self.smoke_step = 3;
            }
            3 if directory.join("01-edited.png").is_file() => {
                self.full = true;
                self.view.set_scale(1.);
                self.render().unwrap();
                self.smoke_step = 4;
            }
            4 => {
                request("02-full.png");
                self.smoke_step = 5;
            }
            5 if directory.join("02-full.png").is_file() => {
                let revision = match self.refresh_recipe() {
                    Ok(value) => value,
                    Err(error) => {
                        self.error = Some(format!("{error:#}"));
                        return;
                    }
                };
                self.worker.save(SaveJob {
                    revision,
                    source: self.path.clone(),
                    source_stamp: self.source_stamp.clone(),
                    expected: self.packet.clone(),
                    base: self.render_packet.clone(),
                    prepared_source: self.render_source.clone(),
                    updates: self.updates().unwrap(),
                });
                self.saving = true;
                self.smoke_step = 6;
            }
            6 if !self.dirty() => {
                request("03-saved.png");
                self.smoke_step = 7;
            }
            7 if directory.join("03-saved.png").is_file() => {
                fs::write(
                    directory.join("result.txt"),
                    format!(
                        "saved=true exposure={} white_balance={:?} profile={:?} full={} status={} basic={:?}",
                        self.original.exposure.unwrap_or(0),
                        self.original.white_balance,
                        self.original.look_name.as_ref().or(self.original.camera_profile.as_ref()),
                        self.full,
                        self.status,
                        self.original.basic
                    ),
                )
                .unwrap();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            20 => {
                let count = std::env::var("FASTCULL_RAW_DRAG_SMOKE")
                    .ok()
                    .and_then(|v| v.parse::<u8>().ok())
                    .unwrap_or(12)
                    .clamp(2, 64);
                if self.drag_index >= count {
                    self.balance = Balance::Custom;
                    self.temperature = "4850".into();
                    self.tint = "17".into();
                    self.trace_edit_input(vec![
                        ("kind", fastcull::raw_trace::string("drag-final-wb")),
                        (
                            "exposure_uev",
                            (self.exposure * 1_000_000.).round().to_string(),
                        ),
                        ("temperature", fastcull::raw_trace::string("4850")),
                        ("tint", fastcull::raw_trace::string("17")),
                    ]);
                    if let Ok(profile) = std::env::var("FASTCULL_RAW_EDIT_SMOKE_PROFILE") {
                        assert!(
                            self.profile_choices.iter().any(|p| p.name == profile),
                            "smoke profile not available"
                        );
                        self.profile_choice = profile;
                    }
                    if let Err(error) = self.render() {
                        self.error = Some(format!("{error:#}"));
                    }
                    fastcull::raw_trace::event(
                        "drag_done",
                        vec![
                            ("count", count.to_string()),
                            ("generation", self.generation.to_string()),
                            (
                                "exposure_uev",
                                (self.exposure * 1_000_000.).round().to_string(),
                            ),
                        ],
                    );
                    self.smoke_step = 2;
                    ctx.request_repaint();
                    return;
                }
                let index = self.drag_index;
                let t = f32::from(index) / f32::from(count - 1);
                self.exposure = f64::from(-2. + 4. * t);
                self.basic = BasicAdjustments {
                    contrast: Some((-50. + 100. * t).round() as i32),
                    highlights: Some((-30. + 60. * t).round() as i32),
                    shadows: Some((30. - 60. * t).round() as i32),
                    whites: Some((20. - 40. * t).round() as i32),
                    blacks: Some((-20. + 40. * t).round() as i32),
                    vibrance: Some((40. * t).round() as i32),
                    saturation: Some((20. - 40. * t).round() as i32),
                };
                self.drag_index += 1;
                self.trace_edit_input(vec![
                    ("kind", fastcull::raw_trace::string("drag")),
                    ("index", index.to_string()),
                    (
                        "exposure_uev",
                        (self.exposure * 1_000_000.).round().to_string(),
                    ),
                    (
                        "basic",
                        fastcull::raw_trace::string(
                            &[
                                self.basic.contrast,
                                self.basic.highlights,
                                self.basic.shadows,
                                self.basic.whites,
                                self.basic.blacks,
                                self.basic.vibrance,
                                self.basic.saturation,
                            ]
                            .map(|v| v.unwrap_or(0).to_string())
                            .join(","),
                        ),
                    ),
                    (
                        "temperature",
                        fastcull::raw_trace::string(&self.temperature),
                    ),
                    ("tint", fastcull::raw_trace::string(&self.tint)),
                ]);
                ctx.request_repaint();
                return;
            }
            _ => {}
        }
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}
fn initial_full_eligible(size: Option<Vec2>, gpu: bool) -> bool {
    gpu && size.is_some_and(|s| s.x > 0. && s.y > 0. && s.x * s.y <= 60_000_000.)
}

fn needs_payload(profile: &str, packet: Option<&str>) -> bool {
    profile == "Adobe Color"
        && fastcull::enhanced_profile::available()
        && !fastcull::enhanced_profile::packet_has_payload(packet.unwrap_or("")).unwrap_or(false)
}

fn initial_profile(path: &Path, values: &Values) -> String {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("dng"))
        && (values
            .camera_profile
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            || (!path.with_extension("xmp").is_file()
                && values
                    .camera_profile
                    .as_deref()
                    .is_some_and(|s| matches!(s, "Adobe Standard" | "Embedded"))))
        && values.look_name.is_none()
        && fastcull::enhanced_profile::available()
    {
        "Adobe Color".into()
    } else {
        fastcull::raw_color::requested_profile(values).into()
    }
}
fn profile_picker(
    ui: &mut egui::Ui,
    selected: &mut String,
    choices: &[fastcull::raw_profiles::Choice],
) -> bool {
    let before = selected.clone();
    ui.label("配置文件");
    egui::ComboBox::from_id_salt("raw-camera-profile")
        .width(ui.available_width().min(240.))
        .height(260.)
        .truncate()
        .selected_text(
            choices
                .iter()
                .find(|p| p.name == *selected)
                .map_or(selected.as_str(), |p| p.label.as_str()),
        )
        .show_ui(ui, |ui| {
            for p in choices {
                ui.selectable_value(selected, p.name.clone(), &p.label);
            }
        });
    *selected != before
}
fn basic_slider(
    ui: &mut egui::Ui,
    basic: &mut BasicAdjustments,
    control: BasicControl,
    range: Option<(i32, i32)>,
    label: &str,
) -> bool {
    let mut value = f64::from(basic.get(control).unwrap_or(0));
    let (min, max) = range.unwrap_or((-100, 100));
    let changed = ui
        .add_enabled_ui(range.is_some(), |ui| {
            adjustment_slider(
                ui,
                label,
                &mut value,
                f64::from(min)..=f64::from(max),
                1.,
                false,
                "",
            )
        })
        .inner;
    if changed {
        basic.set(control, Some(value.round() as i32));
    }
    changed
}

fn section_header(ui: &mut egui::Ui, label: &str, enabled: &mut bool, hint: &str) {
    ui.horizontal(|ui| {
        ui.strong(label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.checkbox(enabled, "预览").on_hover_text(hint);
        });
    });
}

fn adjustment_slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    logarithmic: bool,
    suffix: &str,
) -> bool {
    ui.push_id(label, |ui| {
        ui.horizontal(|ui| {
            ui.add_sized([76., 22.], egui::Label::new(label).truncate());
            ui.spacing_mut().slider_width = (ui.available_width() - 66.).max(60.);
            let slider = ui
                .scope(|ui| {
                    ui.spacing_mut().interact_size.y = 22.;
                    let widgets = &mut ui.visuals_mut().widgets;
                    for widget in [
                        &mut widgets.inactive,
                        &mut widgets.hovered,
                        &mut widgets.active,
                    ] {
                        widget.bg_fill = Color32::TRANSPARENT;
                        widget.weak_bg_fill = Color32::TRANSPARENT;
                        widget.fg_stroke = egui::Stroke::NONE;
                        widget.bg_stroke = egui::Stroke::NONE;
                    }
                    ui.add(
                        egui::Slider::new(value, range.clone())
                            // Do not round imported EV values merely by displaying them.
                            .clamping(egui::SliderClamping::Edits)
                            .step_by(step)
                            .logarithmic(logarithmic)
                            .show_value(false)
                            .handle_shape(egui::style::HandleShape::Circle)
                            .trailing_fill(false),
                    )
                })
                .inner;
            let mut changed = slider.changed();
            let radius = slider.rect.height() / 2.5;
            let rail = slider.rect.shrink2(Vec2::new(radius, 0.));
            let y = rail.center().y;
            let colors = match label {
                "色温" => [
                    Color32::from_rgb(80, 130, 205),
                    Color32::from_rgb(225, 181, 100),
                ],
                "色调" => [
                    Color32::from_rgb(92, 173, 117),
                    Color32::from_rgb(188, 112, 180),
                ],
                _ => [Color32::from_gray(85), Color32::from_gray(175)],
            };
            let alpha = if ui.is_enabled() { 1. } else { 0.4 };
            let mut mesh = egui::Mesh::default();
            for (x, color) in [(rail.left(), colors[0]), (rail.right(), colors[1])] {
                mesh.colored_vertex(egui::pos2(x, y - 1.5), color.gamma_multiply(alpha));
                mesh.colored_vertex(egui::pos2(x, y + 1.5), color.gamma_multiply(alpha));
            }
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(1, 3, 2);
            ui.painter().add(egui::Shape::mesh(mesh));
            let (min, max) = (*range.start(), *range.end());
            let normalized = if logarithmic {
                (*value / min).ln() / (max / min).ln()
            } else {
                (*value - min) / (max - min)
            };
            let x = egui::lerp(rail.x_range(), normalized.clamp(0., 1.) as f32);
            let knob = egui::Rect::from_center_size(egui::pos2(x, y), Vec2::new(6., 12.));
            ui.painter().rect(
                knob,
                2.,
                Color32::from_gray(if slider.hovered() || slider.dragged() {
                    245
                } else {
                    205
                })
                .gamma_multiply(alpha),
                egui::Stroke::new(1., Color32::from_gray(25)),
                egui::StrokeKind::Inside,
            );
            changed |= ui
                .add_sized(
                    [54., 22.],
                    egui::DragValue::new(value)
                        .range(range)
                        .clamp_existing_to_range(false)
                        .speed(step)
                        .fixed_decimals(if step < 1. { 2 } else { 0 })
                        .suffix(suffix),
                )
                .changed();
            changed
        })
        .inner
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histogram_and_painted_frame_share_the_same_recipe_after_display_edits() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.worker.stop.store(true, Ordering::Relaxed);
        editor.prefetch_at = None;
        let generation = editor.generation;
        for index in 0..16 {
            editor.exposure = if index % 2 == 0 { 1.25 } else { -0.75 };
            editor.basic.saturation = Some(index * 4 - 30);
            let _ = ctx.run(Default::default(), |ctx| {
                editor.show(ctx);
            });
            assert_eq!(
                editor.histogram.as_ref().unwrap().provenance(),
                editor.frame_provenance()
            );
            assert_eq!(
                editor.frame_provenance().unwrap().displayed,
                editor.recipe_clock.revision()
            );
            assert_eq!(editor.generation, generation);
        }
    }
    #[test]
    fn recipe_refresh_fences_replaced_render_source_even_when_xmp_is_unchanged() {
        let (_dir, _ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.worker.stop.store(true, Ordering::Relaxed);
        editor.refresh_recipe().unwrap();
        let old = editor.recipe_clock.ticket();
        editor.render_source = editor.path.with_file_name("prepared.nef");
        editor.refresh_recipe().unwrap();
        assert!(!editor.recipe_clock.accepts(&old));
        let old = editor.recipe_clock.ticket();
        editor.nonce += 1;
        editor.refresh_recipe().unwrap();
        assert!(!editor.recipe_clock.accepts(&old));
    }
    #[test]
    fn recipe_rebases_display_edits_but_rejects_late_wb_even_with_equal_generation() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.worker.stop.store(true, Ordering::Relaxed);
        editor.prefetch_at = None;
        editor.refresh_recipe().unwrap();
        let ticket = editor.recipe_clock.ticket();
        let generation = editor.generation;
        editor.exposure = 1.;
        editor.refresh_recipe().unwrap();
        assert!(editor.recipe_clock.accepts(&ticket));
        editor.balance = Balance::Custom;
        editor.temperature = "6500".into();
        editor.tint = "0".into();
        editor.refresh_recipe().unwrap();
        editor.confirmed = false;
        send.send(Event::Scene {
            generation,
            ticket,
            image: Ok(scene_fixture([6, 4])),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.confirmed);
        let ticket = editor.recipe_clock.ticket();
        let mut frame = scene_fixture([6, 4]);
        frame.temperature = Some(6500.);
        send.send(Event::Scene {
            generation,
            ticket,
            image: Ok(frame),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(editor.confirmed);
        assert_eq!(
            editor.display_provenance().displayed,
            editor.recipe_clock.revision()
        );
        assert!(!editor.display_provenance().provisional);
    }
    #[test]
    fn late_save_receipt_preserves_newer_white_balance_draft() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.worker.stop.store(true, Ordering::Relaxed);
        editor.prefetch_at = None;
        let saved = editor.refresh_recipe().unwrap();
        editor.balance = Balance::Custom;
        editor.temperature = "7500".into();
        editor.tint = "12".into();
        editor.refresh_recipe().unwrap();
        let packet = editor.render_packet.clone();
        send.send(Event::Saved {
            revision: saved,
            result: Ok((xmp::parse_values(&packet).unwrap(), Updates::default())),
            packet: Some(packet),
            source_stamp: None,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(editor.balance == Balance::Custom);
        assert_eq!(editor.temperature, "7500");
        assert_eq!(editor.tint, "12");
        assert_eq!(editor.saved_revision(), Some(saved));
        assert_ne!(editor.refresh_recipe().unwrap(), saved);
        assert!(editor.dirty());
    }
    #[test]
    fn initial_full_policy_uses_native_pixels_and_a_bounded_budget() {
        assert!(initial_full_eligible(Some(Vec2::new(6000., 4000.)), true));
        assert!(initial_full_eligible(Some(Vec2::new(6000., 10000.)), true));
        assert!(!initial_full_eligible(Some(Vec2::new(6001., 10000.)), true));
        assert!(!initial_full_eligible(None, true));
        assert!(!initial_full_eligible(Some(Vec2::new(6000., 4000.)), false));
    }
    #[test]
    fn deferred_initial_render_is_requested_once_after_metadata() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        editor.worker.stop.store(true, Ordering::Relaxed);
        editor.generation = editor.worker.cancel_preview();
        editor.initial_pending = true;
        let before = editor.generation;
        send.send(Event::Dimensions {
            size: Vec2::new(6000., 4000.),
            orientation: 1,
        })
        .unwrap();
        send.send(Event::QuickFailed).unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert_eq!(editor.generation, before + 1);
        assert!(!editor.initial_pending && editor.rendering);
    }
    #[test]
    fn failed_initial_full_falls_back_once_then_reports_errors() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        // Simulate the first scene, with only the embedded preview available.
        editor.frame_ticket = None;
        editor.confirmed = false;
        editor.prefetch_at = None;
        editor.full = true;
        editor.initial_full_fallback = true;
        editor.rendering = true;
        let before = editor.generation;
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: before,
            image: Err("full unavailable".into()),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(
            !editor.full
                && !editor.initial_full_fallback
                && editor.view.is_fit()
                && editor.generation > before
        );
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: editor.generation,
            image: Err("fit unavailable".into()),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(editor.error.is_some());
        assert!(!editor.ready && !editor.rendering);
        assert!(
            editor.auto_save().unwrap(),
            "unmodified failed preview can close"
        );
    }
    fn idle_preload_fixture(
        size: Vec2,
    ) -> (
        tempfile::TempDir,
        egui::Context,
        Editor,
        mpsc::Sender<Event>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preload.ARW");
        fs::write(&path, b"private metadata fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path, &ctx, None, None).unwrap();
        let (send, receive) = mpsc::channel();
        editor.worker.receive = receive;
        editor.source_size = Some(size);
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: editor.generation,
            image: Ok(scene_fixture([6, 4])),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        (directory, ctx, editor, send)
    }
    #[test]
    fn cull_tone_overrides_a_stale_catalog_only_for_locally_edited_fields() {
        for (ev, highlights, shadows) in [
            (Some(1_333_333), Some(0), None),
            (Some(0), None, Some(75)),
            (None, Some(-57), Some(0)),
            (None, None, None),
        ] {
            let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6., 4.));
            editor.local_tone = crate::exposure::ToneEdits {
                exposure: ev,
                highlights,
                shadows,
            };
            let packet = xmp::patch(
                &xmp::template(),
                &Updates {
                    exposure: Some(-700_000),
                    basic: BasicAdjustments {
                        contrast: Some(22),
                        highlights: Some(17),
                        shadows: Some(-23),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            let values = xmp::parse_values(&packet).unwrap();
            send.send(Event::Prepared(Ok((editor.path.clone(), packet, values))))
                .unwrap();
            let _ = ctx.run(Default::default(), |ctx| {
                editor.show(ctx);
            });
            let expected = ev.unwrap_or(-700_000);
            assert_eq!(editor.exposure, f64::from(expected) / 1_000_000.);
            assert_eq!(editor.original.exposure, Some(expected));
            assert_eq!(editor.updates().unwrap().exposure, None);
            let merged = xmp::parse_values(&editor.render_packet).unwrap();
            assert_eq!(merged.exposure, Some(expected));
            assert_eq!(merged.basic.contrast, Some(22));
            assert_eq!(merged.basic.highlights, highlights.or(Some(17)));
            assert_eq!(merged.basic.shadows, shadows.or(Some(-23)));
            assert_eq!(editor.original.basic, merged.basic);
            assert!(editor.updates().unwrap().basic.empty());
        }
    }
    #[test]
    fn crop_keys_apply_or_cancel_even_when_no_button_is_clicked() {
        for (key, apply) in [
            (egui::Key::Escape, false),
            (egui::Key::Enter, true),
            (egui::Key::T, true),
        ] {
            let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6000., 4000.));
            let old = editor.draft_crop;
            editor.begin_crop().unwrap();
            let crop = editor.crop_editor.as_mut().unwrap();
            crop.select_ratio("方形".into(), Some(1.0));
            let expected = if apply { crop.value() } else { old };
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(850., 650.),
                    )),
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    editor.show(ctx);
                },
            );
            assert!(editor.crop_editor.is_none());
            assert_eq!(editor.draft_crop, expected);
            assert_eq!(editor.dirty(), apply);
            assert!(!editor.path.with_extension("xmp").exists());
        }
    }
    #[test]
    fn held_toggle_keys_do_not_reenter_crop_or_reverse_zoom() {
        for key in [egui::Key::F, egui::Key::Z, egui::Key::T] {
            let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6000., 4000.));
            let press = || egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            for _ in 0..4 {
                // egui derives repeat from the previous frame's keys_down.
                let _ = ctx.run(press(), |ctx| {
                    editor.show(ctx);
                });
                if key == egui::Key::T {
                    assert!(editor.crop_editor.is_some());
                } else {
                    assert!(!editor.view.is_fit());
                }
            }
        }
    }
    #[test]
    fn editor_shortcuts_respect_input_order_and_popup_focus() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        let keys = |keys: &[egui::Key]| egui::RawInput {
            events: keys
                .iter()
                .map(|&key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect(),
            ..Default::default()
        };
        let _ = ctx.run(keys(&[egui::Key::Num5, egui::Key::Num1]), |ctx| {
            editor.show(ctx);
        });
        assert_eq!(editor.rating, 1, "last physical keystroke wins");
        let _ = ctx.run(keys(&[egui::Key::Num3, egui::Key::T]), |ctx| {
            egui::Popup::open_id(ctx, egui::Id::new("profile-menu"));
            editor.show(ctx);
        });
        assert_eq!(editor.rating, 1);
        assert!(editor.crop_editor.is_none());
    }
    #[test]
    fn escape_leaves_the_white_balance_picker_without_modifying_the_recipe() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        editor.picking = true;
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.picking && !editor.dirty());
    }
    #[test]
    fn full_preload_respects_memory_budget_and_pending_user_work() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(12000., 8000.));
        assert!(editor.prefetch_at.is_none());
        editor.source_size = Some(Vec2::new(6000., 4000.));
        editor.prefetch_at = Some(Instant::now() - Duration::from_secs(1));
        editor.changed_at = Some(Instant::now());
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.full);
        editor.changed_at = None;
        editor.saving = true;
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.full);
    }
    #[test]
    fn failed_full_preload_keeps_fit_and_does_not_retry_in_a_loop() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        editor.full = true;
        editor.prefetching = true;
        editor.rendering = true;
        editor.confirmed = false;
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: editor.generation,
            image: Err("test GPU loss".into()),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.full && !editor.rendering && editor.confirmed && editor.error.is_none());
        assert!(editor.prefetch_at.is_none());
        assert_eq!(editor.texture.as_ref().unwrap().size(), [6, 4]);
    }
    #[test]
    fn saving_cancels_full_preload_and_rejects_its_late_frame() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        let old = editor.generation;
        editor.full = true;
        editor.prefetching = true;
        editor.rendering = true;
        editor.rating = 2;
        assert!(!editor.auto_save().unwrap());
        assert!(
            editor.saving && !editor.prefetching && !editor.rendering && editor.generation > old
        );
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: old,
            image: Ok(scene_fixture([8, 5])),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert_eq!(editor.texture.as_ref().unwrap().size(), [6, 4]);
    }
    #[test]
    fn idle_fit_preloads_full_detail_without_waiting_for_zoom() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preload.ARW");
        fs::write(&path, b"private preload fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path, &ctx, None, None).unwrap();
        let (send, receive) = mpsc::channel();
        editor.worker.receive = receive;
        editor.source_size = Some(Vec2::new(6000., 4000.));
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: editor.generation,
            image: Ok(scene_fixture([6, 4])),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.full && editor.view.is_fit());
        editor.prefetch_at = Some(Instant::now() - Duration::from_secs(1));
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(
            editor.full && editor.rendering,
            "idle fit must prepare full detail before the user clicks 100%"
        );
        assert!(
            editor.view.is_fit(),
            "background detail preparation changed zoom"
        );
        let old_generation = editor.generation;
        editor.balance = Balance::Custom;
        editor.temperature = "6200".into();
        editor.tint = "10".into();
        editor.render().unwrap();
        assert!(editor.generation > old_generation && !editor.prefetching);
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: old_generation,
            image: Ok(scene_fixture([8, 5])),
            ms: 0.,
            cached: false,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert_eq!(
            editor.texture.as_ref().unwrap().size(),
            [6, 4],
            "stale prefetch replaced the newer WB generation"
        );
    }
    #[test]
    fn opening_and_closing_default_dng_does_not_write_a_develop_recipe() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("测试.dng");
        let xmp = raw.with_extension("xmp");
        fs::write(&raw, b"placeholder").unwrap();
        fs::write(&xmp, xmp::template()).unwrap();
        let mut editor = Editor::new(raw, &egui::Context::default(), None, None).unwrap();
        assert!(!editor.dirty(), "display defaults are not user edits");
        assert!(editor.auto_save().unwrap());
        assert_eq!(fs::read_to_string(xmp).unwrap(), xmp::template());
        editor.exposure = 0.7;
        assert!(editor.dirty());
        if fastcull::enhanced_profile::available() {
            assert_eq!(
                editor.updates().unwrap().camera_profile.as_deref(),
                Some("Adobe Color")
            );
        }
    }
    #[test]
    fn dng_default_preserves_saved_profile_but_not_an_unrelated_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("photo.dng");
        fs::write(raw.with_extension("xmp"), xmp::template()).unwrap();
        let expected = if fastcull::enhanced_profile::available() {
            "Adobe Color"
        } else {
            "Adobe Standard"
        };
        assert_eq!(initial_profile(&raw, &Values::default()), expected);
        let saved = Values {
            camera_profile: Some("Adobe Standard".into()),
            ..Default::default()
        };
        assert_eq!(initial_profile(&raw, &saved), "Adobe Standard");
        let look = Values {
            camera_profile: Some("Adobe Standard".into()),
            look_name: Some("Custom Look".into()),
            ..Default::default()
        };
        assert_eq!(initial_profile(&raw, &look), "Custom Look");
    }
    fn text_position(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Pos2> {
        fn find(s: &egui::epaint::Shape, text: &str) -> Option<egui::Pos2> {
            match s {
                egui::epaint::Shape::Text(t) if t.galley.text() == text => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|s| find(&s.shape, text))
    }
    fn pointer_click(pos: egui::Pos2) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        for pressed in [true, false] {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        events
    }
    fn edit_frame(
        ctx: &egui::Context,
        editor: &mut Editor,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Response) {
        let mut response = None;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(850., 650.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                let result = editor.show(ctx);
                if response.as_ref().is_none_or(|r: &Response| {
                    r.saved.is_none() && matches!(r.action, Action::None)
                }) {
                    response = Some(result);
                }
            },
        );
        (output, response.unwrap())
    }
    fn click_control(ctx: &egui::Context, editor: &mut Editor, text: &str) -> Response {
        edit_frame(ctx, editor, vec![]);
        let frame = edit_frame(ctx, editor, vec![]).0;
        let pos =
            text_position(&frame.shapes, text).unwrap_or_else(|| panic!("missing control {text}"));
        assert!(pos.x < 850. && pos.y < 650.);
        edit_frame(ctx, editor, pointer_click(pos)).1
    }
    #[test]
    fn reload_requires_explicit_discard_and_can_be_cancelled() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.prefetch_at = None;
        editor.rating = 3;
        assert!(matches!(
            click_control(&ctx, &mut editor, "重新读取").action,
            Action::None
        ));
        assert!(editor.confirm_reload);
        let _ = click_control(&ctx, &mut editor, "继续编辑");
        assert!(!editor.confirm_reload && editor.dirty());
        assert_eq!(editor.rating, 3);
        let _ = click_control(&ctx, &mut editor, "重新读取");
        assert!(matches!(
            click_control(&ctx, &mut editor, "放弃并重新读取").action,
            Action::Reload
        ));
        assert!(!editor.path.with_extension("xmp").exists());
    }
    #[test]
    fn closing_on_the_save_completion_frame_also_returns_the_receipt() {
        let (_dir, ctx, mut editor, send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.prefetch_at = None;
        editor.rating = 4;
        edit_frame(&ctx, &mut editor, vec![]);
        let frame = edit_frame(&ctx, &mut editor, vec![]).0;
        let pos = text_position(&frame.shapes, "保存并关闭").unwrap();
        let updates = editor.updates().unwrap();
        send.send(Event::Saved {
            revision: editor.refresh_recipe().unwrap(),
            result: Ok((
                Values {
                    rating: Some(4),
                    ..Default::default()
                },
                updates,
            )),
            packet: None,
            source_stamp: None,
        })
        .unwrap();
        let response = edit_frame(&ctx, &mut editor, pointer_click(pos)).1;
        assert!(matches!(response.action, Action::Close));
        assert_eq!(response.saved.unwrap().rating, Some(4));
    }
    #[test]
    fn small_editor_section_buttons_jump_both_directions() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.prefetch_at = None;
        let _ = click_control(&ctx, &mut editor, "颜色 ↓");
        let out = edit_frame(&ctx, &mut editor, vec![]).0;
        let sat = text_position(&out.shapes, "自然饱和度").expect("color panel in view");
        assert!(sat.y > 180. && sat.y < 500.);
        let _ = click_control(&ctx, &mut editor, "明暗 ↑");
        let out = edit_frame(&ctx, &mut editor, vec![]).0;
        let profile = text_position(&out.shapes, "配置文件").expect("profile back in view");
        assert!(profile.y > 140. && profile.y < 265.);
        assert!(!editor.dirty());
    }
    #[test]
    fn scrolling_a_small_editor_reaches_color_without_zooming_or_moving_actions() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.prefetch_at = None;
        edit_frame(&ctx, &mut editor, vec![]);
        let first = edit_frame(&ctx, &mut editor, vec![]).0;
        let reload = text_position(&first.shapes, "重新读取").unwrap();
        let target = text_position(&first.shapes, "对比度").unwrap();
        let level = editor.view.scale();
        for _ in 0..6 {
            edit_frame(
                &ctx,
                &mut editor,
                vec![
                    egui::Event::PointerMoved(target),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0., -120.),
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        let last = edit_frame(&ctx, &mut editor, vec![]).0;
        let saturation = text_position(&last.shapes, "自然饱和度").unwrap();
        assert!(saturation.y > 180. && saturation.y < reload.y - 100.);
        assert_eq!(text_position(&last.shapes, "重新读取").unwrap(), reload);
        assert_eq!(editor.view.scale(), level);
        assert!(!editor.dirty());
    }
    #[test]
    fn profile_picker_accepts_real_pointer_selection() {
        let ctx = egui::Context::default();
        let mut selected = "Adobe Standard".to_owned();
        let choices = vec![
            fastcull::raw_profiles::Choice {
                name: "Adobe Standard".into(),
                label: "Adobe Standard".into(),
            },
            fastcull::raw_profiles::Choice {
                name: "Embedded".into(),
                label: "Embedded camera".into(),
            },
        ];
        let mut frame = |events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400., 300.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        profile_picker(ui, &mut selected, &choices);
                    });
                },
            )
        };
        let _ = frame(vec![]);
        let output = frame(vec![]);
        let at = text_position(&output.shapes, "Adobe Standard").unwrap();
        let _ = frame(pointer_click(at));
        let output = frame(vec![]);
        let at = text_position(&output.shapes, "Embedded camera").expect("profile menu opened");
        let _ = frame(pointer_click(at));
        assert_eq!(selected, "Embedded");
    }
    fn scene_fixture(size: [usize; 2]) -> Box<fastcull::raw_color::Frame> {
        use fastcull::{
            raw_color::{Frame, GreySampler, Recipe},
            white_balance as wb,
        };
        Box::new(Frame {
            size,
            pending_hue_sat: None,
            #[cfg(any(windows, target_os = "macos"))]
            resident: None,
            pixels: vec![[0.18, 0.18, 0.18, 1.]; size[0] * size[1]],
            recipe: Recipe {
                extra_look: None,
                look: None,
                curve: vec![0., 1.],
                baseline_exposure: 0.,
            },
            grey: GreySampler {
                size: [3, 3],
                samples: vec![wb::xyz(5500., 0.).unwrap().map(|v| (v * 0.1) as f32); 9],
                uvs: [[0., 0.], [1., 0.], [1., 1.], [0., 1.]],
                applied_mul: [1.; 3],
                native_matrix: wb::IDENTITY,
                profile_color: None,
                profile_illuminants: [2850., 6500.],
                profile_dual: false,
                calibration: [wb::IDENTITY; 2],
            },
            temperature: Some(5500.),
            tint: Some(0.),
            profile: "fixture applied profile".into(),
            warning: None,
            profile_fingerprint: 1,
            make: "fixture".into(),
            model: "fixture".into(),
            requested_profile: "fixture".into(),
        })
    }
    #[test]
    fn raw_canvas_single_click_centers_subject_and_drag_release_keeps_detail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("click.ARW");
        fs::write(&path, b"private UI fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path, &ctx, None, None).unwrap();
        let (_send, receive) = mpsc::channel();
        editor.worker.receive = receive;
        editor.source_size = Some(Vec2::new(6000., 4000.));
        editor.texture = Some(ctx.load_texture(
            "click-fixture",
            egui::ColorImage::filled([60, 40], Color32::GRAY),
            Default::default(),
        ));
        let mut time = 0.;
        let mut draw = |editor: &mut Editor, events| {
            time += 0.1;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1100., 800.),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    editor.show(ctx);
                },
            );
            let id = editor.texture.as_ref().unwrap().id();
            output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Mesh(mesh) if mesh.texture_id == id => Some(mesh.calc_bounds()),
                    _ => None,
                })
                .expect("RAW image must be painted")
        };
        draw(&mut editor, vec![]);
        let fitted = draw(&mut editor, vec![]);
        let pos = fitted.center() + fitted.size() * Vec2::new(0.1, -0.08);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        draw(
            &mut editor,
            vec![egui::Event::PointerMoved(pos), button(pos, true)],
        );
        let zoomed = draw(&mut editor, vec![button(pos, false)]);
        assert_eq!(editor.view.scale(), 1.);
        assert!(!editor.view.is_fit());
        assert!(
            editor.full,
            "single click must automatically request full detail"
        );
        let subject = zoomed.min + zoomed.size() * Vec2::new(0.6, 0.42);
        assert!((subject - fitted.center()).length() < 0.01);
        draw(
            &mut editor,
            vec![egui::Event::PointerMoved(pos), button(pos, true)],
        );
        draw(
            &mut editor,
            vec![egui::Event::PointerMoved(pos + Vec2::new(80., 40.))],
        );
        let dragged = draw(&mut editor, vec![button(pos + Vec2::new(80., 40.), false)]);
        assert!(!editor.view.is_fit());
        assert!((dragged.center() - zoomed.center() - Vec2::new(80., 40.)).length() < 0.01);
        draw(
            &mut editor,
            vec![egui::Event::PointerMoved(pos), button(pos, true)],
        );
        draw(&mut editor, vec![button(pos, false)]);
        assert!(editor.view.is_fit());
    }
    #[test]
    fn ordinary_wheel_zooms_the_raw_canvas() {
        // Keep a valid fit scene, independent of background disk decode timing.
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6000., 4000.));
        editor.prefetch_at = None;
        for frame in 0..3 {
            let mut events = vec![egui::Event::PointerMoved(egui::pos2(300., 300.))];
            if frame == 2 {
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0., 120.),
                    modifiers: Default::default(),
                });
            }
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1100., 800.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    editor.show(ctx);
                },
            );
            if frame < 2 {
                assert!(
                    editor.view.is_fit(),
                    "percentage control must preserve initial fit mode"
                );
            }
        }
        assert!(
            !editor.view.is_fit(),
            "ordinary wheel must enlarge RAW without holding Ctrl"
        );
        assert!(
            editor.full,
            "zooming past fit must request native detail automatically"
        );
    }
    #[test]
    fn full_preview_arrival_keeps_native_zoom_for_crop_rotation_and_dpi() {
        for ppp in [1., 1.5, 2.] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("detail.ARW");
            fs::write(&path, b"private UI fixture").unwrap();
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(ppp);
            let mut editor = Editor::new(path, &ctx, None, None).unwrap();
            let (send, receive) = mpsc::channel();
            editor.worker.receive = receive;
            editor.full = true;
            editor.source_size = Some(Vec2::new(2400., 1600.));
            editor.draft_orientation = 6;
            editor.draft_crop = fastcull::crop::Crop {
                enabled: true,
                right: 500_000,
                ..Default::default()
            };
            editor.view.set_scale(1.);
            let mut bounds = Vec::new();
            for size in [[160, 120], [1600, 1200]] {
                send.send(Event::Scene {
                    ticket: {
                        editor.refresh_recipe().unwrap();
                        editor.recipe_clock.ticket()
                    },
                    generation: editor.generation,
                    image: Ok(scene_fixture(size)),
                    ms: 0.,
                    cached: false,
                })
                .unwrap();
                let mut result = None;
                for _ in 0..2 {
                    let output = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                Vec2::new(1100., 800.),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            editor.show(ctx);
                        },
                    );
                    let id = editor.texture.as_ref().unwrap().id();
                    result = output.shapes.iter().find_map(|shape| match &shape.shape {
                        egui::Shape::Mesh(mesh) if mesh.texture_id == id => {
                            Some(mesh.calc_bounds())
                        }
                        _ => None,
                    });
                }
                bounds.push(result.expect("actual RAW image mesh"));
            }
            assert_eq!(bounds[0], bounds[1], "texture replacement moved the image");
            assert!((bounds[1].width() * ppp - 1600.).abs() < 1.);
            assert!((bounds[1].height() * ppp - 1200.).abs() < 1.);
        }
    }
    #[test]
    fn scene_arrival_enables_sensor_picker_and_keeps_stale_results_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scene.ARW");
        fs::write(&path, b"private UI fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path, &ctx, None, None).unwrap();
        let (send, receive) = mpsc::channel();
        editor.worker.receive = receive;
        editor.generation = 4;
        send.send(Event::Dimensions {
            size: Vec2::new(6000., 4000.),
            orientation: 6,
        })
        .unwrap();
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: 3,
            image: Ok(scene_fixture([6, 4])),
            ms: 0.,
            cached: true,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(!editor.confirmed);
        assert_eq!(editor.source_size, Some(Vec2::new(6000., 4000.)));
        send.send(Event::Scene {
            ticket: {
                editor.refresh_recipe().unwrap();
                editor.recipe_clock.ticket()
            },
            generation: 4,
            image: Ok(scene_fixture([6, 4])),
            ms: 0.,
            cached: true,
        })
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            editor.show(ctx);
        });
        assert!(editor.confirmed && editor.sample.is_none());
        assert!(
            editor
                .grey_sampler
                .as_ref()
                .unwrap()
                .estimate([0.5, 0.5])
                .is_ok()
        );
        assert_eq!(editor.profile_status, "fixture applied profile");
        assert!(editor.histogram.is_some());
        assert_eq!(editor.draft_orientation, 6);
        assert_eq!(editor.source_size, Some(Vec2::new(6000., 4000.)));
        let generation = editor.generation;
        editor.exposure = 1.25;
        assert_eq!(editor.preview_settings().exposure, 1.25);
        assert_eq!(editor.generation, generation);
        assert_eq!(editor.updates().unwrap().exposure, Some(1_250_000));
    }
    #[test]
    fn auto_save_commits_unapplied_crop_rating_and_exposure_before_becoming_clean() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("photo.ARW");
        fs::write(&path, b"private metadata fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path.clone(), &ctx, None, None).unwrap();
        editor.source_size = Some(Vec2::new(600., 400.));
        editor.rating = 4;
        editor.exposure = 0.65;
        editor.crop_editor = Some(crate::crop_ui::Editor::new(
            Default::default(),
            Vec2::new(600., 400.),
            1,
        ));
        editor
            .crop_editor
            .as_mut()
            .unwrap()
            .select_ratio("竖向".into(), Some(2. / 3.));
        let crop = editor.crop_editor.as_ref().unwrap().value();
        assert!(!editor.auto_save().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saved = None;
        while saved.is_none() {
            let _ = ctx.run(Default::default(), |ctx| {
                if let Some(value) = editor.show(ctx).saved {
                    saved = Some(value);
                }
            });
            assert!(
                Instant::now() < deadline,
                "auto-save did not finish: {:?}",
                editor.error
            );
            thread::sleep(Duration::from_millis(5));
        }
        let updates = saved.unwrap();
        assert_eq!(updates.rating, Some(4));
        assert_eq!(updates.crop, Some(crop));
        assert_eq!(updates.exposure, Some(650_000));
        let values = xmp::read(&path).unwrap();
        assert_eq!(values.crop, Some(crop));
        assert_eq!(values.rating, Some(4));
        assert_eq!(values.exposure, Some(650_000));
        assert!(
            editor.auto_save().unwrap(),
            "only a saved clean editor may close"
        );
    }
    #[test]
    fn auto_save_conflict_keeps_the_draft_and_external_sidecar() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("photo.ARW");
        fs::write(&path, b"private metadata fixture").unwrap();
        let ctx = egui::Context::default();
        let mut editor = Editor::new(path.clone(), &ctx, None, None).unwrap();
        editor.rating = 5;
        xmp::write(
            &path,
            &Updates {
                rating: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!editor.auto_save().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.save_error.is_none() {
            let _ = ctx.run(Default::default(), |ctx| {
                editor.show(ctx);
            });
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(editor.auto_save().is_err());
        assert_eq!(editor.rating, 5);
        assert!(editor.dirty());
        assert_eq!(xmp::read(&path).unwrap().rating, Some(2));
    }
    #[test]
    fn passive_frames_preserve_sub_step_exposure_and_do_not_create_a_save() {
        let (_dir, ctx, mut editor, _send) = idle_preload_fixture(Vec2::new(6., 4.));
        editor.prefetch_at = None;
        editor.original.exposure = Some(-1_914_894);
        editor.exposure = -1.914894;
        let before = editor.refresh_recipe().unwrap();
        for _ in 0..4 {
            let _ = ctx.run(Default::default(), |ctx| {
                editor.show(ctx);
            });
            assert_eq!(editor.exposure, -1.914894);
            assert_eq!(before, editor.refresh_recipe().unwrap());
            assert!(!editor.dirty());
        }
        assert!(editor.auto_save().unwrap());
        assert!(!editor.path.with_extension("xmp").exists());
    }
    #[test]
    fn adjustment_sliders_settle_after_pointer_release_without_rerendering() {
        let ctx = egui::Context::default();
        let (mut exposure, mut temperature, mut tint) = (1.2000000000000002, 5325., 5.);
        for frame in 0..4 {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let changed =
                        adjustment_slider(ui, "曝光", &mut exposure, -5.0..=5.0, 0.01, false, "")
                            | adjustment_slider(
                                ui,
                                "色温",
                                &mut temperature,
                                2000.0..=50000.0,
                                1.,
                                true,
                                "",
                            )
                            | adjustment_slider(
                                ui,
                                "色调",
                                &mut tint,
                                -150.0..=150.0,
                                1.,
                                false,
                                "",
                            );
                    assert!(
                        !changed,
                        "idle frame {frame} must not restart RAW rendering"
                    );
                });
            });
        }
    }
    #[test]
    fn source_identity_and_xmp_changes_do_not_share_preview_cache() {
        let s = Stamp {
            len: 10,
            modified: SystemTime::UNIX_EPOCH,
        };
        let a = cache_file(Path::new("a.ARW"), &s, "packet", 2560, 0);
        assert_ne!(a, cache_file(Path::new("a.ARW"), &s, "edited", 2560, 0));
        assert_ne!(a, cache_file(Path::new("a.ARW"), &s, "packet", 0, 0));
        assert_ne!(a, cache_file(Path::new("b.ARW"), &s, "packet", 2560, 0));
    }
    #[test]
    fn rejected_external_changes_remain_rejected_on_retry() {
        let directory = tempfile::tempdir().unwrap();
        let raw = directory.path().join("a.arw");
        fs::write(&raw, b"raw").unwrap();
        let original = xmp::patch(
            &xmp::template(),
            &Updates {
                rating: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let external = xmp::patch(
            &original,
            &Updates {
                rating: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        fs::write(raw.with_extension("xmp"), &external).unwrap();
        for _ in 0..2 {
            assert!(
                write_packet(
                    &raw,
                    Some(&original),
                    &original,
                    &Updates {
                        exposure: Some(500_000),
                        ..Default::default()
                    }
                )
                .is_err()
            );
            assert_eq!(
                fs::read_to_string(raw.with_extension("xmp")).unwrap(),
                external
            );
        }
    }
    #[test]
    fn lr_recipe_save_preserves_source_selection_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let raw = directory.path().join("a.nef");
        fs::write(&raw, b"raw").unwrap();
        let source = xmp::patch(
            &xmp::template(),
            &Updates {
                rating: Some(5),
                flag: Some("pick".into()),
                ..Default::default()
            },
        )
        .unwrap();
        fs::write(raw.with_extension("xmp"), &source).unwrap();
        let catalog = xmp::patch(
            &xmp::template(),
            &Updates {
                rating: Some(1),
                exposure: Some(1_000_000),
                ..Default::default()
            },
        )
        .unwrap();
        write_packet(
            &raw,
            Some(&source),
            &catalog,
            &Updates {
                exposure: Some(1_500_000),
                ..Default::default()
            },
        )
        .unwrap();
        let values = xmp::read(&raw).unwrap();
        assert_eq!(values.rating, Some(5));
        assert_eq!(values.flag.as_deref(), Some("pick"));
        assert_eq!(values.exposure, Some(1_500_000));
        assert_eq!(fs::read(raw).unwrap(), b"raw");
    }
    #[test]
    fn relative_lr_resources_are_preserved_without_overwriting_existing_assets() {
        let directory = tempfile::tempdir().unwrap();
        let prepared = directory.path().join("export");
        let source = directory.path().join("photos");
        fs::create_dir_all(prepared.join("masks")).unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(prepared.join(".fastcull-adobe-export"), b"").unwrap();
        let raw = prepared.join("a.dng");
        fs::write(&raw, b"raw").unwrap();
        fs::write(prepared.join("a.xmp"), b"xmp").unwrap();
        let asset = vec![27_u8; 131_073];
        fs::write(prepared.join("masks/a.acr"), &asset).unwrap();
        let original = source.join("a.dng");
        fs::write(&original, b"original").unwrap();
        preserve_resources(&raw, &original).unwrap();
        preserve_resources(&raw, &original).unwrap();
        assert_eq!(fs::read(source.join("masks/a.acr")).unwrap(), asset);
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert!(!source.join("a.xmp").exists());
        fs::write(prepared.join("masks/a.acr"), b"different").unwrap();
        assert!(preserve_resources(&raw, &original).is_err());
        assert_eq!(fs::read(source.join("masks/a.acr")).unwrap(), asset);
    }
    #[test]
    fn only_reclaim_simple_unchanged_private_lr_exports_after_use() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("原片.arw");
        fs::write(&original, b"original").unwrap();
        for case in [
            "simple",
            "missing-marker",
            "changed",
            "extra",
            "mask",
            "same",
        ] {
            let export = root
                .path()
                .join("raw-cache")
                .join(format!("lr-test-{case}"));
            fs::create_dir_all(&export).unwrap();
            let raw = export.join("原片.arw");
            fs::copy(&original, &raw).unwrap();
            let sidecar = raw.with_extension("xmp");
            fs::write(&sidecar, b"settings").unwrap();
            if case != "missing-marker" {
                fs::write(export.join(".fastcull-adobe-export"), b"").unwrap();
            }
            if case == "mask" {
                fs::write(export.join("original.acr"), b"masks").unwrap();
            }
            let lease = CatalogExport::track(&raw, if case == "same" { &raw } else { &original });
            assert_eq!(
                lease.is_some(),
                matches!(case, "simple" | "changed" | "extra")
            );
            if case == "changed" {
                fs::write(&sidecar, b"external settings").unwrap();
            }
            if case == "extra" {
                fs::write(export.join("new.txt"), b"keep").unwrap();
            }
            assert!(raw.exists());
            drop(lease);
            assert_eq!(export.exists(), case != "simple");
            assert_eq!(raw.exists(), case != "simple");
            assert_eq!(sidecar.exists(), case != "simple");
            assert_eq!(fs::read(&original).unwrap(), b"original");
        }
    }
    #[test]
    fn preview_budget_leaves_unrelated_files_and_current_image() {
        let directory = tempfile::tempdir().unwrap();
        prepare_preview_cache(directory.path()).unwrap();
        let keep = directory.path().join("0000000000000000.png");
        for i in 0..66 {
            fs::write(
                directory.path().join(format!("{i:016x}.png")),
                b"\x89PNG\r\n\x1a\n",
            )
            .unwrap();
        }
        fs::write(directory.path().join("user-photo.png"), b"photo").unwrap();
        let unrelated = directory.path().join("ffffffffffffffff.fcr");
        fs::write(&unrelated, b"not a cache").unwrap();
        trim_previews(directory.path(), Some(&keep));
        assert!(keep.is_file());
        assert_eq!(
            fs::read(directory.path().join("user-photo.png")).unwrap(),
            b"photo"
        );
        assert_eq!(fs::read(&unrelated).unwrap(), b"not a cache");
        assert!(cache_preview(&unrelated, &scene_fixture([4, 4])).is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 67);
    }
    #[test]
    fn cache_in_a_nonempty_unmarked_directory_is_neither_adopted_nor_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0000000000000000.fcr");
        fs::write(&file, b"FC_FLOAT_RAW_V2\0").unwrap();
        assert!(prepare_preview_cache(dir.path()).is_err());
        trim_previews(dir.path(), None);
        assert_eq!(fs::read(file).unwrap(), b"FC_FLOAT_RAW_V2\0");
    }
}

//! Modeless RAW editor process and typed save receipts. Photo/Adobe I/O never
//! runs on the culler's event thread. Only the parent owns LR session revisions.
use crate::{exposure::ToneEdits, raw_editor::Prime};
use anyhow::{Context, Result, ensure};
use eframe::egui;
use fastcull::{
    platform,
    session::Session,
    xmp::{self, Updates, Values},
};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub struct Request {
    pub source: PathBuf,
    pub receipt: PathBuf,
    pub catalog: Option<(PathBuf, String)>,
    local_tone: ToneEdits,
}
fn decode_path(text: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(fastcull::handoff::decode(text)?))
}
fn encode_path(path: &Path) -> Result<String> {
    Ok(fastcull::handoff::encode(
        path.to_str().context("RAW 路径必须为 Unicode")?,
    ))
}
impl Request {
    fn placeholder() -> Self {
        Self {
            source: PathBuf::new(),
            receipt: PathBuf::new(),
            catalog: None,
            local_tone: ToneEdits::default(),
        }
    }
    fn write(&self, path: &Path) -> Result<()> {
        let (mailbox, id) = self
            .catalog
            .as_ref()
            .map(|(p, id)| -> Result<_> { Ok((encode_path(p)?, fastcull::handoff::encode(id))) })
            .transpose()?
            .unwrap_or(("-".into(), "-".into()));
        let t = self.local_tone;
        let (version, edits) = if t.highlights.is_some() || t.shadows.is_some() {
            let field = |v: Option<i32>| v.map_or_else(|| "-".to_owned(), |v| v.to_string());
            (
                3,
                format!(
                    "{}\n{}\n{}\n",
                    field(t.exposure),
                    field(t.highlights),
                    field(t.shadows)
                ),
            )
        } else if let Some(ev) = t.exposure {
            (2, format!("{ev}\n"))
        } else {
            (1, String::new())
        };
        fs::write(
            path,
            format!(
                "FASTCULL_RAW_WINDOW_V{version}\n{}\n{}\n{mailbox}\n{id}\n{edits}",
                encode_path(&self.source)?,
                encode_path(&self.receipt)?
            ),
        )?;
        Ok(())
    }
    fn read(path: &Path) -> Result<Self> {
        ensure!(fs::metadata(path)?.len() < 65536, "RAW 窗口请求过大");
        let text = fs::read_to_string(path)?;
        let lines: Vec<_> = text.lines().collect();
        let field = |value: &str, limit: i32| -> Result<Option<i32>> {
            if value == "-" {
                return Ok(None);
            }
            let n = value.parse::<i32>()?;
            ensure!((-limit..=limit).contains(&n), "选片色调参数超出范围");
            Ok(Some(n))
        };
        let local_tone = match lines.as_slice() {
            ["FASTCULL_RAW_WINDOW_V1", _, _, _, _] => ToneEdits::default(),
            ["FASTCULL_RAW_WINDOW_V2", _, _, mailbox, id, value]
                if *mailbox != "-" && *id != "-" && *value != "-" =>
            {
                ToneEdits {
                    exposure: field(value, 5_000_000)?,
                    ..Default::default()
                }
            }
            ["FASTCULL_RAW_WINDOW_V3", _, _, mailbox, id, ev, hi, lo]
                if *mailbox != "-" && *id != "-" =>
            {
                ToneEdits {
                    exposure: field(ev, 5_000_000)?,
                    highlights: field(hi, 100)?,
                    shadows: field(lo, 100)?,
                }
            }
            _ => anyhow::bail!("无效 RAW 窗口请求"),
        };
        let request = Self {
            local_tone,
            source: decode_path(lines[1])?,
            receipt: decode_path(lines[2])?,
            catalog: if lines[3] == "-" && lines[4] == "-" {
                None
            } else {
                Some((decode_path(lines[3])?, fastcull::handoff::decode(lines[4])?))
            },
        };
        ensure!(
            request.receipt.parent() == path.parent(),
            "RAW 回执目录不匹配"
        );
        ensure!(
            crate::raw_editor::supported(&request.source),
            "RAW 编辑支持 ARW/NEF/CR2/DNG"
        );
        Ok(request)
    }
    fn saved(&self, updates: &Updates) -> Result<()> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let updates = editable_updates(updates);
        ensure!(!updates.empty(), "RAW 保存回执没有修改字段");
        let packet = xmp::patch(&xmp::template(), &updates)?;
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        ensure!(sequence > 0, "RAW 回执序号已耗尽");
        let mut file =
            tempfile::NamedTempFile::new_in(self.receipt.parent().context("回执目录不存在")?)?;
        write!(
            file,
            "FASTCULL_RAW_SAVED_V1\n{}\n{packet}",
            encode_path(&self.source)?
        )?;
        file.as_file().sync_all()?;
        file.persist_noclobber(
            self.receipt
                .parent()
                .unwrap()
                .join(format!("saved-{sequence:020}.txt")),
        )
        .map_err(|e| e.error)?;
        Ok(())
    }
}
fn editable_updates(updates: &Updates) -> Updates {
    Updates {
        camera_profile: updates.camera_profile.clone(),
        rating: updates.rating,
        crop: updates.crop,
        exposure: updates.exposure,
        white_balance: updates.white_balance,
        basic: updates.basic,
        orientation: updates.orientation,
        ..Default::default()
    }
}
fn receipt(text: &str, expected: &Path) -> Result<Updates> {
    let mut parts = text.splitn(3, '\n');
    ensure!(
        parts.next() == Some("FASTCULL_RAW_SAVED_V1"),
        "RAW 保存回执无效"
    );
    ensure!(
        decode_path(parts.next().context("缺少回执照片")?)? == expected,
        "RAW 保存回执照片不匹配"
    );
    let v = xmp::parse_values(parts.next().context("缺少保存字段")?)?;
    let white_balance = v
        .white_balance
        .map(|w| w.edit().context("回执白平衡模式不可编辑"))
        .transpose()?;
    let updates = Updates {
        camera_profile: v.look_name.or(v.camera_profile),
        rating: v.rating,
        crop: v.crop,
        exposure: v.exposure,
        white_balance,
        basic: v.basic,
        orientation: v.orientation,
        ..Default::default()
    };
    ensure!(!updates.empty(), "RAW 保存回执没有修改字段");
    Ok(updates)
}
pub enum Event {
    Saved(PathBuf, Box<(Values, Updates)>),
    Error(String),
}
struct Open {
    path: PathBuf,
    index: usize,
    local_tone: ToneEdits,
    catalog: Option<(PathBuf, String)>,
    ctx: egui::Context,
    started: std::time::SystemTime,
}
enum Message {
    Open(Open),
    Prewarm(Option<PathBuf>),
    Release,
    Drain(mpsc::Sender<std::result::Result<(), String>>),
}
struct Worker {
    send: mpsc::Sender<Message>,
    receive: mpsc::Receiver<Event>,
}
pub struct Windows {
    worker: Mutex<Option<Worker>>,
    session: Option<Arc<Session>>,
    busy: Arc<AtomicBool>,
}
impl Windows {
    pub fn new(session: Option<Arc<Session>>) -> Arc<Self> {
        Arc::new(Self {
            worker: Mutex::new(None),
            session,
            busy: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn open(
        &self,
        path: PathBuf,
        index: usize,
        catalog: Option<(PathBuf, String)>,
        local_tone: ToneEdits,
        ctx: &egui::Context,
    ) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut worker = self.worker.lock().unwrap();
        if worker.is_none() {
            *worker = Some(start(self.session.clone(), self.busy.clone()));
        }
        if worker
            .as_ref()
            .unwrap()
            .send
            .send(Message::Open(Open {
                path,
                index,
                local_tone: if catalog.is_some() {
                    local_tone
                } else {
                    ToneEdits::default()
                },
                catalog,
                ctx: ctx.clone(),
                started: std::time::SystemTime::now(),
            }))
            .is_err()
        {
            self.busy.store(false, Ordering::Release);
        }
    }
    /// Start the session-scoped editor process ahead of the first open. The
    /// hidden editor creates the window, GPU device and display pipelines once;
    /// a later open is submitted through the same private stdin pipe.
    pub fn prewarm(&self, path: Option<&Path>) {
        #[cfg(windows)]
        {
            if std::env::var("FASTCULL_RAW_PREWARM").is_ok_and(|v| v == "0") {
                return;
            }
            let mut worker = self.worker.lock().unwrap();
            if worker.is_none() {
                *worker = Some(start(self.session.clone(), self.busy.clone()));
            }
            if let Some(worker) = worker.as_ref() {
                // Catalog settings arrive via LR's export mailbox only after
                // the explicit open. Never speculate with a different recipe.
                let catalog = self.session.as_ref().and_then(|s| s.raw_settings_source());
                let source = path.filter(|_| catalog.is_none()).map(Path::to_owned);
                let _ = worker.send.send(Message::Prewarm(source));
            }
        }
        #[cfg(not(windows))]
        let _ = path;
    }
    pub fn release_prime(&self) {
        if let Some(worker) = self.worker.lock().unwrap().as_ref() {
            let _ = worker.send.send(Message::Release);
        }
    }
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub fn set_busy_for_test(&self, busy: bool) {
        self.busy.store(busy, Ordering::Release);
    }
    pub fn poll(&self) -> Vec<Event> {
        self.worker
            .lock()
            .unwrap()
            .as_ref()
            .map(|w| w.receive.try_iter().collect())
            .unwrap_or_default()
    }
    /// Called after the native culling window has closed. Keep the LR process
    /// and its watcher alive until modeless editors finish their save receipts.
    pub fn finish(&self) -> Result<()> {
        let (send, receive) = mpsc::channel();
        {
            let worker = self.worker.lock().unwrap();
            let Some(worker) = worker.as_ref() else {
                return Ok(());
            };
            worker
                .send
                .send(Message::Drain(send))
                .context("RAW 回执监控已停止")?;
        }
        receive
            .recv()
            .context("RAW 回执监控未确认保存结果")?
            .map_err(anyhow::Error::msg)
    }
}
struct Active {
    child: Arc<Mutex<Child>>,
    request: Request,
    index: usize,
    directory: Option<tempfile::TempDir>,
    acknowledged: u64,
    done: bool,
    error: Option<String>,
    ctx: egui::Context,
}
impl Drop for Active {
    fn drop(&mut self) {
        let unfinished = !self.done
            && self
                .child
                .lock()
                .unwrap()
                .try_wait()
                .ok()
                .flatten()
                .is_none();
        let pending = receipt_files(&self.request).map_or(true, |files| !files.is_empty());
        if (unfinished || pending || self.error.is_some())
            && let Some(directory) = self.directory.take()
        {
            let path = directory.keep();
            log::error!("保留 RAW 窗口未确认回执：{}", path.display());
        }
    }
}
fn receipt_files(request: &Request) -> Result<Vec<(u64, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(request.receipt.parent().context("回执目录不存在")?)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("saved-") || !name.ends_with(".txt") {
            continue;
        }
        let sequence = &name[6..name.len() - 4];
        ensure!(
            sequence.len() == 20 && sequence.bytes().all(|b| b.is_ascii_digit()),
            "RAW 回执文件名无效：{name}"
        );
        let sequence = sequence.parse::<u64>()?;
        ensure!(
            sequence > 0 && entry.file_type()?.is_file(),
            "RAW 回执序号或文件类型无效"
        );
        files.push((sequence, entry.path()));
    }
    files.sort_by_key(|(sequence, _)| *sequence);
    Ok(files)
}
fn consume_receipts(
    request: &Request,
    index: usize,
    acknowledged: &mut u64,
    session: Option<&Session>,
    mut publish: impl FnMut(Values, Updates),
) -> Result<()> {
    for (sequence, path) in receipt_files(request)? {
        if sequence > *acknowledged {
            let updates = receipt(&fs::read_to_string(&path)?, &request.source)?;
            let values = xmp::read(&request.source)?;
            if let Some(session) = session {
                session.record(index, &updates)?;
            }
            *acknowledged = sequence;
            publish(values, updates);
        }
        fs::remove_file(&path).with_context(|| format!("无法确认 RAW 回执：{}", path.display()))?;
    }
    Ok(())
}
fn launch(job: Open, server: &mut Option<Arc<Mutex<Child>>>) -> Result<Active> {
    ensure!(job.path.is_file(), "RAW 文件不存在：{}", job.path.display());
    let root = std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR")
        .map(|dir| PathBuf::from(dir).join("windows"))
        .unwrap_or_else(|| platform::data_directory().join("raw-editor/windows"));
    fs::create_dir_all(&root)?;
    let directory = tempfile::Builder::new()
        .prefix("editor-")
        .tempdir_in(root)?;
    let request = Request {
        source: std::path::absolute(job.path)?,
        receipt: directory.path().join("saved.txt"),
        local_tone: job.local_tone,
        catalog: job.catalog,
    };
    let input = directory.path().join("request.txt");
    request.write(&input)?;
    fs::write(
        directory.path().join("open-start-us.txt"),
        job.started
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros()
            .to_string(),
    )?;
    // One child belongs to this culling session. The private stdin pipe avoids
    // global discovery, shared sockets and another session stealing requests.
    if server
        .as_ref()
        .is_some_and(|c| c.lock().unwrap().try_wait().ok().flatten().is_some())
    {
        *server = None;
    }
    let reused = server.is_some();
    let child = if let Some(child) = server.as_ref() {
        let mut process = child.lock().unwrap();
        writeln!(
            process.stdin.as_mut().context("RAW server pipe closed")?,
            "{}",
            encode_path(&input)?
        )?;
        child.clone()
    } else {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(if cfg!(windows) {
                "--raw-editor-server"
            } else {
                "--raw-editor"
            })
            .arg(input)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x00000200 | 0x00000008);
        }
        let child = Arc::new(Mutex::new(
            command.spawn().context("无法打开独立 RAW 编辑窗口")?,
        ));
        #[cfg(windows)]
        {
            *server = Some(child.clone());
        }
        child
    };
    let child_pid = child.lock().unwrap().id();
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(child_pid);
    }
    fastcull::raw_trace::event(
        "open_requested",
        vec![
            (
                "source",
                fastcull::raw_trace::string(&request.source.to_string_lossy()),
            ),
            (
                "started_unix_us",
                job.started
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_micros())
                    .unwrap_or(0)
                    .to_string(),
            ),
            ("reused_server", reused.to_string()),
            ("editor_pid", child_pid.to_string()),
        ],
    );
    Ok(Active {
        child,
        request,
        index: job.index,
        directory: Some(directory),
        acknowledged: 0,
        done: false,
        error: None,
        ctx: job.ctx,
    })
}
#[cfg(windows)]
fn spawn_idle() -> Result<Arc<Mutex<Child>>> {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--raw-editor-idle")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x00000200 | 0x00000008);
    Ok(Arc::new(Mutex::new(
        command.spawn().context("无法预启动 RAW 编辑进程")?,
    )))
}
#[cfg(not(windows))]
fn spawn_idle() -> Result<Arc<Mutex<Child>>> {
    anyhow::bail!("RAW editor prewarm is Windows-only")
}
fn send_prime(server: &Arc<Mutex<Child>>, source: Option<&Path>) -> Result<()> {
    let mut child = server.lock().unwrap();
    let pipe = child.stdin.as_mut().context("RAW editor pipe closed")?;
    match source {
        Some(source) => writeln!(
            pipe,
            "prime {}",
            encode_path(&std::path::absolute(source)?)?
        )?,
        None => writeln!(pipe, "release")?,
    }
    Ok(())
}
fn start(session: Option<Arc<Session>>, busy: Arc<AtomicBool>) -> Worker {
    let (send, jobs) = mpsc::channel();
    let (events, receive) = mpsc::channel();
    thread::Builder::new()
        .name("raw-window-monitor".into())
        .spawn(move || {
            let mut active: Vec<Active> = Vec::new();
            let mut server = None;
            let mut prime_at: Option<std::time::Instant> = None;
            let mut drain = None;
            loop {
                match jobs.recv_timeout(Duration::from_millis(100)) {
                    Ok(Message::Open(job)) => {
                        prime_at = None;
                        let ctx = job.ctx.clone();
                        let result = if active.iter().any(|a| a.request.source == job.path) {
                            Err(anyhow::anyhow!("该照片已在 RAW 编辑窗口中打开"))
                        } else {
                            launch(job, &mut server)
                        };
                        match result {
                            Ok(a) => active.push(a),
                            Err(e) => {
                                busy.store(false, Ordering::Release);
                                let _ = events.send(Event::Error(format!("{e:#}")));
                                ctx.request_repaint();
                            }
                        }
                    }
                    Ok(Message::Prewarm(source)) => {
                        if !active.is_empty() || drain.is_some() {
                            continue;
                        }
                        let alive = server.as_ref().is_some_and(|child| {
                            child.lock().unwrap().try_wait().ok().flatten().is_none()
                        });
                        if !alive {
                            if server.take().is_some() {
                                // Drop only the exited handle; the editor already
                                // released its device and files.
                            }
                            match spawn_idle() {
                                Ok(child) => {
                                    fastcull::raw_trace::event("editor_prewarmed", Vec::new());
                                    server = Some(child);
                                }
                                Err(error) => log::warn!("RAW prewarm failed: {error:#}"),
                            }
                        }
                        if let (Some(child), Some(path)) = (&server, source)
                            && send_prime(child, Some(&path)).is_ok()
                        {
                            prime_at = Some(std::time::Instant::now());
                        }
                    }
                    Ok(Message::Release) => {
                        if prime_at.take().is_some()
                            && let Some(child) = &server
                        {
                            let _ = send_prime(child, None);
                        }
                    }
                    Ok(Message::Drain(sender)) => {
                        // Main window has closed: autosave any active editor,
                        // consume its receipts, then retire this session's GPU.
                        if let Some(server) = &server {
                            server.lock().unwrap().stdin.take();
                        }
                        drain = Some(sender);
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // EOF tells the editor to autosave, close and exit.
                        if let Some(server) = &server {
                            server.lock().unwrap().stdin.take();
                        }
                        return;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if prime_at.is_some_and(|start| start.elapsed() >= Duration::from_secs(30)) {
                    prime_at = None;
                    if let Some(child) = &server {
                        let _ = send_prime(child, None);
                    }
                }
                let had_active = !active.is_empty();
                active.retain_mut(|a| {
                    let status = a.child.lock().unwrap().try_wait();
                    let closed = a.request.receipt.with_file_name("closed.txt").is_file();
                    if cfg!(windows)
                        && !a.done
                        && !closed
                        && drain.is_none()
                        && status.as_ref().is_ok_and(|s| s.is_some())
                    {
                        let _ = events.send(Event::Error(
                            "RAW 窗口意外退出，未收到关闭确认。请检查照片的调整后重新打开。".into(),
                        ));
                        a.ctx.request_repaint();
                    }
                    a.done = closed || status.as_ref().map_or(true, |s| s.is_some());
                    let result = status.map_err(anyhow::Error::from).and_then(|_| {
                        consume_receipts(
                            &a.request,
                            a.index,
                            &mut a.acknowledged,
                            session.as_deref(),
                            |values, updates| {
                                let _ = events.send(Event::Saved(
                                    a.request.source.clone(),
                                    Box::new((values, updates)),
                                ));
                                a.ctx.request_repaint();
                            },
                        )
                    });
                    match result {
                        Ok(()) => a.error = None,
                        Err(e) => {
                            let error = format!(
                                "RAW 已保存，但回执尚未确认：{e:#}。回执保留在 {}",
                                a.request.receipt.parent().unwrap().display()
                            );
                            if a.error.as_ref() != Some(&error) {
                                let _ = events.send(Event::Error(error.clone()));
                                a.ctx.request_repaint();
                            }
                            a.error = Some(error);
                        }
                    }
                    // A failed, closed editor stays retryable while the main window
                    // remains open. Drain reports the failure and preserves its files.
                    if a.done && a.error.is_none() {
                        a.ctx.request_repaint();
                    }
                    !a.done || a.error.is_some()
                });
                if had_active && active.is_empty() {
                    busy.store(false, Ordering::Release);
                }
                if active.iter().all(|a| a.done)
                    && let Some(sender) = drain.take()
                {
                    let errors: Vec<_> = active.iter().filter_map(|a| a.error.as_deref()).collect();
                    let result = if errors.is_empty() {
                        Ok(())
                    } else {
                        Err(errors.join("\n"))
                    };
                    let _ = sender.send(result);
                    if let Some(server) = server.take() {
                        let mut child = server.lock().unwrap();
                        child.stdin.take();
                        // All editors have committed their receipts. EOF now
                        // closes the idle native window and its GPU device.
                        let _ = child.wait();
                    }
                    return;
                }
            }
        })
        .expect("RAW window monitor");
    Worker { send, receive }
}

enum Input {
    Open(PathBuf),
    Prepare(PathBuf),
    Release,
}
fn parse_input(line: &str) -> Result<Input> {
    if line == "release" {
        Ok(Input::Release)
    } else if let Some(path) = line.strip_prefix("prime ") {
        Ok(Input::Prepare(decode_path(path)?))
    } else {
        Ok(Input::Open(decode_path(line)?))
    }
}
struct App {
    request: Request,
    load: mpsc::Receiver<Result<crate::raw_editor::Editor, String>>,
    editor: Option<crate::raw_editor::Editor>,
    error: Option<String>,
    preview: Option<Arc<crate::raw_preview::Preview>>,
    allow_close: bool,
    close_pending: bool,
    pending_receipts: VecDeque<Updates>,
    server: Option<mpsc::Receiver<Option<Input>>>,
    prime: Option<Prime>,
    idle: bool,
    idle_hidden: bool,
    shutdown: bool,
}
impl App {
    fn flush_receipts(&mut self) -> Result<()> {
        while let Some(updates) = self.pending_receipts.front() {
            self.request.saved(updates)?;
            self.pending_receipts.pop_front();
        }
        Ok(())
    }
}
fn load(
    request: &Request,
    ctx: &egui::Context,
    gpu: Option<Arc<crate::raw_preview::Preview>>,
    prime: Option<Prime>,
) -> mpsc::Receiver<Result<crate::raw_editor::Editor, String>> {
    let (send, receive) = mpsc::channel();
    let ctx = ctx.clone();
    let source = request.source.clone();
    let catalog = request.catalog.clone();
    let local_tone = request.local_tone;
    thread::Builder::new()
        .name("raw-window-load".into())
        .spawn(move || {
            let prime = if catalog.is_none() && gpu.is_some() {
                prime
                    .filter(|p| p.matches(&source))
                    .or_else(|| Prime::start(&source, false))
            } else {
                None
            };
            let result = match prime {
                Some(prime) => crate::raw_editor::Editor::with_prime(
                    source,
                    &ctx,
                    gpu,
                    catalog,
                    0,
                    Some(prime),
                ),
                None => crate::raw_editor::Editor::new(source, &ctx, gpu, catalog),
            }
            .map(|mut editor| {
                editor.local_tone = local_tone;
                editor
            })
            .map_err(|e| format!("{e:#}"));
            let _ = send.send(result);
            ctx.request_repaint();
        })
        .expect("RAW background loading");
    receive
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        crate::appearance::sync_native_theme(ctx);
        let mut resumed = false;
        if let Some(server) = &self.server {
            // Several pipe messages can share one WM_PAINT on a hidden HWND.
            loop {
                match server.try_recv() {
                    Ok(Some(Input::Prepare(path))) => {
                        if self.idle && self.preview.is_some() && !self.shutdown {
                            self.prime = None;
                            self.prime = Prime::start(&path, true);
                        }
                    }
                    Ok(Some(Input::Release)) => self.prime = None,
                    Ok(Some(Input::Open(path))) if self.idle => match Request::read(&path) {
                        Ok(request) => {
                            self.request = request;
                            self.error = None;
                            self.idle = false;
                            resumed = true;
                            self.close_pending = false;
                            self.load =
                                load(&self.request, ctx, self.preview.clone(), self.prime.take());
                            ctx.send_viewport_cmd(egui::ViewportCommand::Title(editor_title(
                                &self.request,
                            )));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            log::info!("RAW server reused pid={}", std::process::id());
                            fastcull::raw_trace::event("server_reused", Vec::new());
                        }
                        Err(error) => {
                            // No validated request means no safe receipt path.
                            // Retire the idle server so the parent unlocks and
                            // starts a fresh one on the next click.
                            log::error!("RAW 请求失败：{error:#}");
                            self.prime = None;
                            self.shutdown = true;
                            break;
                        }
                    },
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                        if !self.shutdown {
                            log::info!("RAW server shutdown pid={}", std::process::id());
                            fastcull::raw_trace::event("server_shutdown", Vec::new());
                        }
                        self.shutdown = true;
                        self.close_pending = true;
                        self.prime = None;
                        break;
                    }
                    Ok(Some(_)) => {
                        self.error = Some("RAW 窗口仍在编辑上一张照片".into());
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        // A final editor frame may have queued Close again while autosave was
        // finishing. Consume that old viewport event before reusing the HWND.
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.idle && !resumed {
                self.close_pending = true;
            }
        }
        if self.idle {
            if !self.idle_hidden {
                self.idle_hidden = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            if self.shutdown {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                // Close is an egui viewport command, consumed on the next
                // pass. A hidden Win32 window needs that pass explicitly too.
                #[cfg(windows)]
                {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    if let Ok(handle) = frame.window_handle()
                        && let RawWindowHandle::Win32(handle) = handle.as_raw()
                    {
                        unsafe {
                            windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                                handle.hwnd.get() as _,
                                windows_sys::Win32::UI::WindowsAndMessaging::WM_PAINT,
                                0,
                                0,
                            );
                        }
                    }
                }
                #[cfg(not(windows))]
                let _ = frame;
            }
            return;
        }
        if self.editor.is_none() && self.error.is_none() {
            match self.load.try_recv() {
                Ok(Ok(editor)) => self.editor = Some(editor),
                Ok(Err(error)) => self.error = Some(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("读取 RAW 的后台任务已停止".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(editor) = &mut self.editor {
            let response = editor.show(ctx);
            if let Some(updates) = response.saved {
                if let Some(revision) = editor.saved_revision() {
                    fastcull::raw_trace::event("save_receipt_queued", revision.fields());
                }
                self.pending_receipts.push_back(updates);
                match self.flush_receipts() {
                    Ok(()) => self.error = None,
                    Err(error) => self.error = Some(format!("XMP 已保存，但回执失败：{error:#}")),
                }
            }
            match response.action {
                crate::raw_editor::Action::Close => {
                    self.close_pending = true;
                }
                crate::raw_editor::Action::Reload if self.pending_receipts.is_empty() => {
                    self.editor = None;
                    self.error = None;
                    self.load = load(&self.request, ctx, self.preview.clone(), None);
                }
                _ => {}
            }
        } else if let Some(error) = self.error.clone() {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("无法打开 RAW");
                ui.label(self.request.source.display().to_string());
                ui.colored_label(ui.visuals().error_fg_color, error);
                ui.horizontal(|ui| {
                    if ui.button("重新读取").clicked() {
                        self.error = None;
                        self.load = load(&self.request, ctx, self.preview.clone(), None);
                    }
                    if ui.button("返回选片器").clicked() {
                        self.close_pending = true;
                    }
                });
            });
        } else {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("RAW 编辑");
                ui.spinner();
                ui.label("正在后台读取 RAW / XMP，主选片器已锁定");
            });
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if self.close_pending {
            let result = if let Some(editor) = &mut self.editor {
                editor.auto_save()
            } else if self.error.is_some() {
                Ok(true)
            } else {
                Ok(false)
            };
            match result {
                Ok(true) => match self.flush_receipts() {
                    Ok(()) => {
                        if self.server.is_some() && !self.shutdown {
                            // Drop photo textures/workers, retain only device,
                            // immutable pipelines and small profile metadata.
                            self.editor = None;
                            fastcull::local_raw::release_idle_cache();
                            self.close_pending = false;
                            match fs::write(
                                self.request.receipt.with_file_name("closed.txt"),
                                "closed",
                            ) {
                                Ok(()) => {
                                    self.idle = true;
                                    self.idle_hidden = false;
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                                    log::info!("RAW server idle pid={}", std::process::id());
                                    fastcull::raw_trace::event("server_idle", Vec::new());
                                }
                                Err(error) => {
                                    self.error = Some(format!("RAW 关闭回执失败：{error}"))
                                }
                            }
                        } else {
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    Err(error) => {
                        self.close_pending = false;
                        self.error = Some(format!("XMP 已保存，回传失败：{error:#}"));
                    }
                },
                Ok(false) => {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Err(error) => {
                    self.close_pending = false;
                    self.error = Some(format!("自动保存未完成，草稿已保留：{error:#}"));
                }
            }
        }
        if self.editor.is_some()
            && let Some(error) = self.error.clone()
        {
            egui::Modal::new(egui::Id::new("raw-save-error")).show(ctx, |ui| {
                ui.heading("RAW 编辑提示");
                ui.colored_label(ui.visuals().error_fg_color, error);
                ui.horizontal(|ui| {
                    if ui.button("返回编辑").clicked() {
                        self.error = None;
                    }
                    if ui.button("重试保存并关闭").clicked() {
                        if let Some(editor) = &mut self.editor {
                            editor.retry_save();
                        }
                        self.error = None;
                        self.close_pending = true;
                    }
                });
            });
        }
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        fastcull::local_raw::cancel_pending();
        if let Some(preview) = &self.preview {
            preview.destroy();
        }
    }
}
fn editor_title(request: &Request) -> String {
    format!(
        "FastCull · RAW 编辑 · {}",
        request
            .source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    )
}
pub fn run(path: &Path, persistent: bool) -> Result<()> {
    let request = Request::read(path)?;
    fastcull::raw_trace::event(
        "editor_window_open",
        vec![
            (
                "source",
                fastcull::raw_trace::string(&request.source.to_string_lossy()),
            ),
            ("persistent", persistent.to_string()),
        ],
    );
    run_window(Some(request), persistent, true)
}
/// Start the session editor before a photo is chosen. The hidden window owns
/// the single session GPU device and display pipelines; the first request is
/// delivered through the same private stdin pipe as later opens.
pub fn run_idle() -> Result<()> {
    fastcull::raw_trace::event("editor_idle_open", Vec::new());
    run_window(None, true, false)
}
fn run_window(request: Option<Request>, persistent: bool, visible: bool) -> Result<()> {
    // On a cold explicit open, overlap file I/O and unpack with eframe/DX12
    // startup. Only the GPU stages need to wait for the graphics device.
    #[cfg(any(windows, target_os = "macos"))]
    let prime = request
        .as_ref()
        .filter(|r| r.catalog.is_none())
        .and_then(|r| {
            fastcull::raw_compute::expect_editor_device();
            Prime::start(&r.source, false)
        });
    #[cfg(not(any(windows, target_os = "macos")))]
    let prime = None;
    let title = request
        .as_ref()
        .map(editor_title)
        .unwrap_or_else(|| "FastCull RAW 编辑".into());
    let size = if std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR").is_some() {
        std::env::var("FASTCULL_RAW_SMOKE_SIZE").ok().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some([
                w.parse::<u16>().ok()?.clamp(850, 3840) as f32,
                h.parse::<u16>().ok()?.clamp(650, 2160) as f32,
            ])
        })
    } else {
        None
    };
    let options = crate::graphics::native_options(
        egui::ViewportBuilder::default()
            .with_inner_size(size.unwrap_or([1280., 850.]))
            .with_min_inner_size([850., 650.])
            .with_visible(visible),
    );
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            fastcull::raw_trace::event("app_created", Vec::new());
            crate::ui::configure(&cc.egui_ctx);
            let preview = crate::graphics::raw_preview(cc);
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(preview) = &preview {
                preview.prewarm();
            }
            let server = persistent.then(|| {
                let (send, receive) = mpsc::channel();
                let ctx = cc.egui_ctx.clone();
                // Windows does not issue a paint for request_redraw on a hidden
                // HWND. Wake our own native event loop without polling idle.
                #[cfg(windows)]
                let hwnd = {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    match cc.window_handle().map(|h| h.as_raw()) {
                        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
                        _ => 0,
                    }
                };
                thread::Builder::new()
                    .name("raw-server-input".into())
                    .spawn(move || {
                        for line in std::io::stdin().lock().lines() {
                            let Ok(line) = line else {
                                break;
                            };
                            let Ok(path) = parse_input(&line) else {
                                break;
                            };
                            if send.send(Some(path)).is_err() {
                                return;
                            }
                            ctx.request_repaint();
                            #[cfg(windows)]
                            if hwnd != 0 {
                                unsafe {
                                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                                        hwnd as _,
                                        windows_sys::Win32::UI::WindowsAndMessaging::WM_PAINT,
                                        0,
                                        0,
                                    );
                                }
                            }
                        }
                        let _ = send.send(None);
                        ctx.request_repaint();
                        #[cfg(windows)]
                        if hwnd != 0 {
                            unsafe {
                                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                                    hwnd as _,
                                    windows_sys::Win32::UI::WindowsAndMessaging::WM_PAINT,
                                    0,
                                    0,
                                );
                            }
                        }
                    })
                    .expect("RAW server input");
                receive
            });
            let idle = request.is_none();
            if idle {
                // The hidden session editor must never flash on screen while
                // it waits for its first request.
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Visible(false));
                cc.egui_ctx.request_repaint();
            }
            let load = match &request {
                Some(request) => load(request, &cc.egui_ctx, preview.clone(), prime),
                None => mpsc::channel().1,
            };
            Ok(Box::new(App {
                request: request.unwrap_or_else(Request::placeholder),
                load,
                editor: None,
                error: None,
                preview,
                allow_close: false,
                close_pending: false,
                pending_receipts: VecDeque::new(),
                server,
                prime: None,
                idle,
                idle_hidden: false,
                shutdown: false,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("RAW window: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_receipt_delivery_retains_all_saves_until_the_directory_recovers() {
        let (directory, mut request, _session, _manifest) = fixture();
        request.receipt = directory.path().join("temporarily-unavailable/saved.txt");
        let (_send, receive) = mpsc::channel();
        let mut app = App {
            request,
            load: receive,
            editor: None,
            error: None,
            preview: None,
            allow_close: false,
            close_pending: false,
            pending_receipts: VecDeque::from([
                Updates {
                    exposure: Some(350000),
                    crop: Some(Default::default()),
                    ..Default::default()
                },
                Updates {
                    rating: Some(4),
                    ..Default::default()
                },
            ]),
            server: None,
            prime: None,
            idle: false,
            idle_hidden: false,
            shutdown: false,
        };
        assert!(app.flush_receipts().is_err());
        assert_eq!(app.pending_receipts.len(), 2);
        fs::create_dir(app.request.receipt.parent().unwrap()).unwrap();
        app.flush_receipts().unwrap();
        assert!(app.pending_receipts.is_empty());
        let files = receipt_files(&app.request).unwrap();
        assert_eq!(files.len(), 2);
        let first = receipt(
            &fs::read_to_string(&files[0].1).unwrap(),
            &app.request.source,
        )
        .unwrap();
        let second = receipt(
            &fs::read_to_string(&files[1].1).unwrap(),
            &app.request.source,
        )
        .unwrap();
        assert_eq!(first.exposure, Some(350000));
        assert_eq!(first.crop, Some(Default::default()));
        assert_eq!(second.rating, Some(4));
    }
    #[test]
    fn failed_launch_releases_the_parent_gate_and_publishes_the_error() {
        let windows = Windows::new(None);
        windows.open(
            PathBuf::from("missing-photo-for-test.ARW"),
            0,
            None,
            ToneEdits::default(),
            &egui::Context::default(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while windows.busy() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            windows
                .poll()
                .iter()
                .any(|event| matches!(event, Event::Error(_)))
        );
        windows.finish().unwrap();
    }
    #[test]
    fn ratings_and_crop_receipts_reach_the_lightroom_session_together() {
        let (_directory, request, session, manifest) = fixture();
        let updates = Updates {
            rating: Some(4),
            crop: Some(Default::default()),
            ..Default::default()
        };
        xmp::write(&request.source, &updates).unwrap();
        request.saved(&updates).unwrap();
        let mut acknowledged = 0;
        let mut published = Vec::new();
        consume_receipts(&request, 0, &mut acknowledged, Some(&session), |_, u| {
            published.push(u)
        })
        .unwrap();
        assert_eq!(published[0].rating, Some(4));
        assert_eq!(published[0].crop, Some(Default::default()));
        let saved = fastcull::handoff::Manifest::read(&manifest).unwrap();
        assert!(saved.entries[0].revisions[0] > 0);
        assert!(saved.entries[0].revisions[4] > 0);
    }
    #[test]
    fn receipt_roundtrip_preserves_only_explicit_edits() {
        let u = Updates {
            exposure: Some(0),
            basic: xmp::BasicAdjustments {
                highlights: Some(-65),
                saturation: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let path = Path::new("照片.dng");
        let text = format!(
            "FASTCULL_RAW_SAVED_V1\n{}\n{}",
            encode_path(path).unwrap(),
            xmp::patch(&xmp::template(), &u).unwrap()
        );
        let parsed = receipt(&text, path).unwrap();
        assert_eq!(parsed.exposure, Some(0));
        assert_eq!(parsed.basic, u.basic);
        assert_eq!(parsed.rating, None);
        assert!(receipt(&text, Path::new("other.dng")).is_err());
    }
    fn fixture() -> (tempfile::TempDir, Request, Arc<Session>, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("photo.ARW");
        fs::write(&source, "test raw").unwrap();
        xmp::write(
            &source,
            &Updates {
                exposure: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let session_directory = directory.path().join("session");
        fs::create_dir(&session_directory).unwrap();
        let manifest = session_directory.join("session.txt");
        fastcull::handoff::Manifest::new("receipt-test".into(), std::slice::from_ref(&source))
            .unwrap()
            .write(&manifest)
            .unwrap();
        let session = Arc::new(Session::new(vec![fastcull::state::Item {
            path: source.clone(),
            updates: Default::default(),
        }]));
        session.attach_manifest(manifest.clone()).unwrap();
        let request = Request {
            source,
            receipt: directory.path().join("saved.txt"),
            catalog: None,
            local_tone: ToneEdits::default(),
        };
        (directory, request, session, manifest)
    }
    #[test]
    fn cull_raw_window_preserves_explicit_zero_and_accepts_unedited_v1_requests() {
        let (dir, mut request, _, _) = fixture();
        let path = dir.path().join("request.txt");
        request.write(&path).unwrap();
        assert_eq!(
            Request::read(&path).unwrap().local_tone,
            ToneEdits::default()
        );
        request.catalog = Some((dir.path().join("lr"), "session".into()));
        for ev in [0, 1_333_333, -5_000_000, 5_000_000] {
            request.local_tone.exposure = Some(ev);
            request.write(&path).unwrap();
            let received = Request::read(&path).unwrap();
            assert_eq!(received.local_tone.exposure, Some(ev));
            assert_eq!(received.catalog, request.catalog);
        }
        request.local_tone.exposure = Some(5_000_001);
        request.write(&path).unwrap();
        assert!(Request::read(&path).is_err());
        for (ev, hi, lo) in [
            (None, Some(0), None),
            (Some(0), None, Some(100)),
            (Some(-500000), Some(-100), Some(40)),
        ] {
            request.local_tone = ToneEdits {
                exposure: ev,
                highlights: hi,
                shadows: lo,
            };
            request.write(&path).unwrap();
            assert_eq!(Request::read(&path).unwrap().local_tone, request.local_tone);
        }
        request.local_tone.shadows = Some(101);
        request.write(&path).unwrap();
        assert!(Request::read(&path).is_err());
    }
    #[test]
    fn sequential_receipts_preserve_different_fields_before_the_first_poll() {
        let (_directory, request, session, manifest) = fixture();
        let first = Updates {
            exposure: Some(500_000),
            ..Default::default()
        };
        let second = Updates {
            basic: xmp::BasicAdjustments {
                contrast: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        xmp::write(&request.source, &first).unwrap();
        request.saved(&first).unwrap();
        xmp::write(&request.source, &second).unwrap();
        request.saved(&second).unwrap();
        assert_eq!(receipt_files(&request).unwrap().len(), 2);
        let mut acknowledged = 0;
        let mut published = Vec::new();
        consume_receipts(
            &request,
            0,
            &mut acknowledged,
            Some(&session),
            |_, updates| published.push(updates),
        )
        .unwrap();
        assert_eq!(published.len(), 2);
        assert_eq!(published[0].exposure, first.exposure);
        assert_eq!(published[1].basic, second.basic);
        let manifest = fastcull::handoff::Manifest::read(&manifest).unwrap();
        assert_eq!(manifest.entries[0].revisions[3], 1);
        assert_eq!(manifest.entries[0].revisions[7], 2);
        assert!(receipt_files(&request).unwrap().is_empty());
    }
    #[test]
    fn a_failed_receipt_stays_unacknowledged_and_does_not_replay_earlier_receipts() {
        let (_directory, request, session, manifest) = fixture();
        request
            .saved(&Updates {
                exposure: Some(0),
                ..Default::default()
            })
            .unwrap();
        let second = Updates {
            basic: xmp::BasicAdjustments {
                saturation: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        xmp::write(&request.source, &second).unwrap();
        request.saved(&second).unwrap();
        let files = receipt_files(&request).unwrap();
        let valid = fs::read_to_string(&files[1].1).unwrap();
        fs::write(&files[1].1, "invalid receipt").unwrap();
        let mut acknowledged = 0;
        let mut published = 0;
        assert!(
            consume_receipts(&request, 0, &mut acknowledged, Some(&session), |_, _| {
                published += 1
            })
            .is_err()
        );
        assert_eq!(published, 1);
        assert_eq!(acknowledged, files[0].0);
        assert!(!files[0].1.exists());
        assert!(files[1].1.exists());
        fs::write(&files[1].1, valid).unwrap();
        consume_receipts(&request, 0, &mut acknowledged, Some(&session), |_, _| {
            published += 1
        })
        .unwrap();
        assert_eq!(published, 2);
        let manifest = fastcull::handoff::Manifest::read(&manifest).unwrap();
        assert_eq!(manifest.revision, 2);
        assert_eq!(manifest.entries[0].revisions[3], 1);
    }
    #[test]
    fn failed_session_commit_keeps_the_only_durable_receipt_for_retry() {
        let (directory, request, session, manifest) = fixture();
        request
            .saved(&Updates {
                exposure: Some(0),
                ..Default::default()
            })
            .unwrap();
        let parent = manifest.parent().unwrap();
        let offline = directory.path().join("offline-session");
        fs::rename(parent, &offline).unwrap();
        let mut acknowledged = 0;
        let mut published = 0;
        assert!(
            consume_receipts(&request, 0, &mut acknowledged, Some(&session), |_, _| {
                published += 1
            })
            .is_err()
        );
        assert_eq!(acknowledged, 0);
        assert_eq!(published, 0);
        assert_eq!(receipt_files(&request).unwrap().len(), 1);
        fs::rename(offline, parent).unwrap();
        consume_receipts(&request, 0, &mut acknowledged, Some(&session), |_, _| {
            published += 1
        })
        .unwrap();
        assert_eq!(published, 1);
        assert!(receipt_files(&request).unwrap().is_empty());
        assert!(
            fastcull::handoff::Manifest::read(&manifest)
                .unwrap()
                .entries[0]
                .revisions[3]
                > 0
        );
    }
    #[test]
    fn raw_receipts_preserve_rating_and_crop_but_exclude_unedited_label_and_flag() {
        let (_directory, request, _session, _manifest) = fixture();
        request
            .saved(&Updates {
                rating: Some(5),
                label: Some("Red".into()),
                flag: Some("pick".into()),
                crop: Some(Default::default()),
                orientation: Some(6),
                basic: xmp::BasicAdjustments {
                    vibrance: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let file = &receipt_files(&request).unwrap()[0].1;
        let parsed = receipt(&fs::read_to_string(file).unwrap(), &request.source).unwrap();
        assert_eq!(parsed.orientation, Some(6));
        assert_eq!(parsed.basic.vibrance, Some(0));
        assert_eq!(parsed.rating, Some(5));
        assert_eq!(parsed.crop, Some(Default::default()));
        assert!(parsed.label.is_none() && parsed.flag.is_none());
    }
    #[test]
    fn finish_propagates_an_unconfirmed_receipt_error() {
        let (send, jobs) = mpsc::channel();
        let (_events, receive) = mpsc::channel();
        let windows = Windows {
            worker: Mutex::new(Some(Worker { send, receive })),
            session: None,
            busy: Arc::new(AtomicBool::new(false)),
        };
        let thread = thread::spawn(move || {
            if let Message::Drain(reply) = jobs.recv().unwrap() {
                reply.send(Err("unconfirmed receipt".into())).unwrap();
            }
        });
        assert!(
            windows
                .finish()
                .unwrap_err()
                .to_string()
                .contains("unconfirmed receipt")
        );
        thread.join().unwrap();
    }
    #[test]
    fn dropping_a_closed_failed_editor_preserves_its_receipt_directory() {
        let parent = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir_in(parent.path()).unwrap();
        let path = directory.path().to_path_buf();
        let receipt_path = path.join("saved-00000000000000000001.txt");
        fs::write(&receipt_path, "unconfirmed receipt").unwrap();
        #[cfg(windows)]
        let mut command = Command::new("cmd.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.args(["/C", "exit", "0"]).creation_flags(0x08000000);
        }
        #[cfg(not(windows))]
        let mut command = Command::new("sh");
        #[cfg(not(windows))]
        command.args(["-c", "exit 0"]);
        let mut child = command.spawn().unwrap();
        child.wait().unwrap();
        drop(Active {
            child: Arc::new(Mutex::new(child)),
            request: Request {
                source: parent.path().join("photo.ARW"),
                receipt: path.join("saved.txt"),
                catalog: None,
                local_tone: ToneEdits::default(),
            },
            index: 0,
            directory: Some(directory),
            acknowledged: 0,
            done: true,
            error: Some("commit failed".into()),
            ctx: egui::Context::default(),
        });
        assert_eq!(
            fs::read_to_string(receipt_path).unwrap(),
            "unconfirmed receipt"
        );
    }
}

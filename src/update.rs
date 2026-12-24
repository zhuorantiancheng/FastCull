//! GitHub Releases only. Never follow a URL supplied in the checksum list.
use anyhow::{Context, Result, ensure};
use eframe::egui;
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
    time::Duration,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

const RELEASES: &str = "https://github.com/zhuorantiancheng/FastCull/releases";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Package {
    Setup,
    Portable,
    Apple,
    Intel,
}

impl Package {
    fn parts(self) -> (&'static str, &'static str) {
        match self {
            Self::Setup => ("FastCull-Setup-", "-windows-x64.exe"),
            Self::Portable => ("FastCull-Portable-", "-windows-x64.zip"),
            Self::Apple => ("FastCull-", "-macos-arm64.zip"),
            Self::Intel => ("FastCull-", "-macos-x86_64.zip"),
        }
    }

    fn detect() -> Result<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86_64") => {
                let exe = std::env::current_exe()?;
                let dir = exe.parent().context("无法确定程序目录")?;
                // Inno owns the installer receipt, including Adobe registrations.
                let installed = dir.join("unins000.dat").is_file()
                    || std::env::var_os("APPDATA").is_some_and(|base| {
                        PathBuf::from(base)
                            .join("Adobe/Lightroom/Modules/FastCull.lrplugin")
                            .canonicalize()
                            .ok()
                            .is_some_and(|lr| dir.canonicalize().ok().as_ref() == Some(&lr))
                            && fastcull::platform::data_directory()
                                .join("Installer/integrations.json")
                                .is_file()
                    });
                Ok(if installed {
                    Self::Setup
                } else {
                    Self::Portable
                })
            }
            ("macos", "aarch64") => Ok(Self::Apple),
            ("macos", "x86_64") => Ok(Self::Intel),
            _ => anyhow::bail!("此平台请从 GitHub 手动更新"),
        }
    }

    fn instructions(self) -> &'static str {
        match self {
            Self::Setup => "退出后启动安装向导。请先关闭 Adobe 应用，沿用原安装位置和组件。",
            Self::Portable => {
                "正常退出后更新当前目录的选片器、解码库和许可说明，保留旧版备份。插件脚本保持不变。"
            }
            _ => "正常退出后替换当前 FastCull.app 并保留旧版备份。插件脚本保持不变。",
        }
    }
}

#[derive(Debug)]
struct Release {
    version: Version,
    package: Package,
    name: String,
    sha256: String,
}

fn parse_manifest(text: &str, package: Package) -> Result<Release> {
    let (prefix, suffix) = package.parts();
    let mut found = None;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Some(number) = name
            .strip_prefix(prefix)
            .and_then(|n| n.strip_suffix(suffix))
        else {
            continue;
        };
        ensure!(
            found.is_none() && fields.next().is_none(),
            "更新清单中的安装包不唯一或格式错误"
        );
        let version = Version::parse(number).context("无效的发布版本")?;
        ensure!(
            version.pre.is_empty() && version.build.is_empty(),
            "只接受正式版"
        );
        ensure!(
            hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()),
            "无效的 SHA-256"
        );
        found = Some(Release {
            version,
            package,
            name: name.to_owned(),
            sha256: hash.to_ascii_lowercase(),
        });
    }
    found.context("发布清单缺少本平台的安装包")
}

// Use the system TLS client and trust store. -q must be first to ignore curlrc.
// Bound the stream even on older system versions without --max-filesize support.
fn fetch<W: io::Write>(
    url: &str,
    limit: u64,
    mut output: impl FnMut() -> io::Result<W>,
) -> Result<W> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let system = std::env::var_os("SystemRoot").context("无法定位系统目录")?;
        let mut cmd = Command::new(PathBuf::from(system).join("System32/curl.exe"));
        cmd.creation_flags(0x08000000);
        cmd
    };
    #[cfg(not(windows))]
    let mut command = Command::new("/usr/bin/curl");
    command
        .args([
            "-q",
            "--fail",
            "--silent",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "8",
            "--max-time",
            if limit == MAX_PACKAGE { "300" } else { "20" },
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // curl writes to a pipe and cannot rewind it on retry. Always create
    // a fresh buffer or truncate the private partial file ourselves.
    let mut retried = false;
    loop {
        let mut dest = output()?;
        let mut child = command.spawn().context("无法启动系统 curl")?;
        let mut stream = child.stdout.take().unwrap().take(limit + 1);
        let result = io::copy(&mut stream, &mut dest);
        if !matches!(result, Ok(n) if n <= limit) {
            let _ = child.kill();
        }
        let status = child.wait()?;
        ensure!(result? <= limit, "更新文件超出大小限制");
        if status.success() {
            return Ok(dest);
        }
        let code = status.code().unwrap_or(-1);
        if !retried && matches!(code, 6 | 7 | 18 | 28 | 35 | 55 | 56 | 92) {
            retried = true;
            log::info!("retrying GitHub download after curl {code}");
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        if code == 28 {
            anyhow::bail!("连接 GitHub 超时，请稍后重试");
        }
        anyhow::bail!("无法下载 GitHub 发布文件（curl {code}）");
    }
}

fn latest(package: Package) -> Result<Release> {
    let bytes = fetch(
        &format!("{RELEASES}/latest/download/SHA256SUMS.txt"),
        64 * 1024,
        || Ok(Vec::new()),
    )?;
    parse_manifest(std::str::from_utf8(&bytes)?, package)
}

struct Download {
    release: Release,
    dir: tempfile::TempDir,
}

impl Download {
    fn get(release: Release) -> Result<Self> {
        let url = format!("{RELEASES}/download/v{}/{}", release.version, release.name);
        let download = Self {
            release,
            dir: tempfile::Builder::new()
                .prefix("fastcull-update-")
                .tempdir()?,
        };
        fetch(&url, MAX_PACKAGE, || File::create(download.path()))?;
        download.verified()?;
        Ok(download)
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(&self.release.name)
    }

    fn verified(&self) -> Result<File> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let mut file = options.open(self.path())?;
        let mut hash = Sha256::new();
        let size = io::copy(&mut file, &mut hash)?;
        ensure!(
            size > 0
                && size <= MAX_PACKAGE
                && format!("{:x}", hash.finalize()) == self.release.sha256,
            "SHA-256 校验失败，已停止更新"
        );
        file.rewind()?;
        Ok(file)
    }
}

// The GUI can close before Lightroom session.close()/request_sync() finishes.
// Only a successful return from main's run() may consume this handoff.
static ON_EXIT: Mutex<Option<Download>> = Mutex::new(None);

pub fn install_on_success(started: std::time::SystemTime) -> Result<()> {
    let Some(download) = ON_EXIT.lock().unwrap().take() else {
        return Ok(());
    };
    ensure!(
        download.release.version > Version::parse(CURRENT)?,
        "已取消旧版本更新"
    );
    // Another window may already have updated this installation.
    ensure!(
        fs::metadata(std::env::current_exe()?)?.modified()? <= started,
        "程序文件在本次运行期间已更换，请重新打开后检查版本"
    );
    let file = download.verified()?;
    #[cfg(windows)]
    return windows::install(download, file);
    #[cfg(target_os = "macos")]
    return macos::install(download, file);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        drop(file);
        anyhow::bail!("请从 GitHub 手动更新")
    }
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Release),
    Downloading,
    Ready(Download),
    Failed(String),
}

#[derive(Default)]
pub struct Updater {
    state: State,
    started: bool,
    worker: Option<mpsc::Receiver<Result<State>>>,
}

fn due(stamp: &Path) -> bool {
    fs::metadata(stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age >= Duration::from_secs(86400))
}

impl Updater {
    fn start(
        &mut self,
        ctx: &egui::Context,
        state: State,
        work: impl FnOnce() -> Result<State> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        self.state = state;
        self.worker = Some(rx);
        let ctx = ctx.clone();
        let result = std::thread::Builder::new()
            .name("release-update".into())
            .spawn(move || {
                let _ = tx.send(work());
                ctx.request_repaint();
            });
        if let Err(error) = result {
            self.worker = None;
            self.state = State::Failed(format!("无法启动更新检查：{error}"));
        }
    }

    fn check(&mut self, ctx: &egui::Context, auto: bool) {
        self.start(ctx, State::Checking, move || {
            let stamp = fastcull::platform::data_directory().join("update-check");
            if auto && !due(&stamp) {
                return Ok(State::Idle);
            }
            let release = latest(Package::detect()?)?;
            if let Some(dir) = stamp.parent()
                && fs::create_dir_all(dir).is_ok()
            {
                let _ = fs::write(stamp, release.version.to_string());
            }
            Ok(if release.version > Version::parse(CURRENT)? {
                State::Available(release)
            } else {
                State::Current
            })
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context, auto: bool) {
        if !self.started {
            self.started = true;
            if auto
                && !cfg!(test)
                && std::env::var_os("FASTCULL_SMOKE_DIR").is_none()
                && std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR").is_none()
            {
                self.check(ctx, true);
            }
        }
        if let Some(rx) = &self.worker {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err(anyhow::anyhow!("更新任务中断")),
            };
            self.worker = None;
            self.state = result.unwrap_or_else(|e| State::Failed(format!("{e:#}")));
        }
    }

    pub fn badge(&self) -> Option<&'static str> {
        match self.state {
            State::Available(_) => Some("有新版"),
            State::Downloading => Some("下载中"),
            State::Ready(_) => Some("待更新"),
            _ => None,
        }
    }

    pub fn on_exit(&mut self) {
        if let State::Ready(download) = std::mem::take(&mut self.state) {
            *ON_EXIT.lock().unwrap() = Some(download);
        }
    }

    pub fn menu(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong(format!("FastCull {CURRENT}"));
            if self.worker.is_none()
                && !matches!(self.state, State::Ready(_))
                && ui.button("检查更新").clicked()
            {
                self.check(ui.ctx(), false);
            }
            ui.hyperlink_to("发布说明", format!("{RELEASES}/latest"));
        });
        match &self.state {
            State::Idle => {}
            State::Checking => {
                ui.label("正在检查 GitHub 正式版…");
            }
            State::Current => {
                ui.weak("已是最新版本");
            }
            State::Failed(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            State::Downloading => {
                ui.label("正在下载并校验，请暂时不要退出…");
            }
            State::Available(r) => {
                ui.label(r.package.instructions());
                if ui
                    .button(format!("下载 {}，退出时更新", r.version))
                    .clicked()
                    && let State::Available(r) = std::mem::take(&mut self.state)
                {
                    self.start(ui.ctx(), State::Downloading, move || {
                        Download::get(r).map(State::Ready)
                    });
                }
            }
            State::Ready(d) => {
                ui.label(format!("{} 校验通过，正常退出后更新。", d.release.version));
                if ui.button("取消本次更新").clicked() {
                    self.state = State::Idle;
                }
            }
        }
    }
}

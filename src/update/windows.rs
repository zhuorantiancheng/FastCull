use super::*;

// Only files used by this instance. In particular, don't replace local
// Lightroom/Bridge scripts or the independently running hotkey helper.
const CORE: [&str; 4] = [
    "THIRD-PARTY-NOTICES.txt",
    "vcomp140.dll",
    "fastcull_raw.dll",
    "FastCull.exe",
];

pub(super) fn install(download: Download, file: File) -> Result<()> {
    if download.release.package == Package::Setup {
        // Keep the verified handle open without write/delete sharing until
        // CreateProcess has mapped the installer. Inno handles close/retry.
        let path = download.path();
        Command::new(&path)
            .current_dir(download.dir.path())
            .spawn()
            .context("无法启动安装向导")?;
        let dir = download.dir.keep();
        log::info!("update installer: {}", dir.display());
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    ensure!(
        exe.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("fastcull.exe")),
        "程序已改名，请使用发布页更新"
    );
    let root = exe.parent().context("无法定位程序目录")?;
    let backup = replace_core(root, file)?;
    log::info!(
        "updated to {}, backup: {}",
        download.release.version,
        backup.display()
    );
    Ok(())
}

pub(super) fn replace_core(root: &Path, file: File) -> Result<PathBuf> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".fastcull-update.lock"))?;
    lock.try_lock().context("另一窗口正在更新")?;
    let staging = tempfile::Builder::new()
        .prefix(".fastcull-new-")
        .tempdir_in(root)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut remaining = MAX_PACKAGE;
    for name in CORE {
        let mut entry = archive
            .by_name(name)
            .with_context(|| format!("安装包缺少 {name}"))?;
        ensure!(
            entry.is_file() && entry.size() > 0 && entry.size() <= remaining,
            "安装包内容无效"
        );
        let mut dest = File::create_new(staging.path().join(name))?;
        let count = io::copy(&mut (&mut entry).take(remaining + 1), &mut dest)?;
        ensure!(count == entry.size(), "解压 {name} 失败");
        dest.sync_all()?;
        remaining -= count;
    }

    // A running Windows image may be renamed but not overwritten. Stage
    // everything on the same volume and keep originals until the very end.
    let backup = tempfile::Builder::new()
        .prefix("FastCull-backup-")
        .tempdir_in(root)?
        .keep();
    let mut saved = Vec::new();
    let mut installed = Vec::new();
    let result = (|| -> io::Result<()> {
        for name in CORE {
            let target = root.join(name);
            if target.try_exists()? {
                if !target.symlink_metadata()?.is_file() {
                    return Err(io::Error::other(format!("{name} 不是普通文件")));
                }
                fs::rename(&target, backup.join(name))?;
                saved.push(name);
            }
            fs::rename(staging.path().join(name), target)?;
            installed.push(name);
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut restored = true;
        for name in installed.into_iter().rev() {
            restored &= fs::rename(root.join(name), staging.path().join(name)).is_ok();
        }
        for name in saved.into_iter().rev() {
            restored &= fs::rename(backup.join(name), root.join(name)).is_ok();
        }
        ensure!(
            restored,
            "自动恢复未完成，请从 {} 恢复旧版：{error}",
            backup.display()
        );
        anyhow::bail!("旧版已保留，请关闭其他窗口后重试：{error}");
    }
    Ok(backup)
}

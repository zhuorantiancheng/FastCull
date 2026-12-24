use super::*;

pub(super) fn install(download: Download, _file: File) -> Result<()> {
    let exe = std::env::current_exe()?;
    let app = exe.ancestors().nth(3).context("无法定位 FastCull.app")?;
    ensure!(
        app.ends_with("FastCull.app") && exe.ends_with("Contents/MacOS/fastcull"),
        "请在 FastCull.app 中更新"
    );
    let parent = app.parent().context("无法确定应用目录")?;
    let staging = tempfile::Builder::new()
        .prefix(".fastcull-new-")
        .tempdir_in(parent)?;
    ensure!(
        Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(download.path())
            .arg(staging.path())
            .status()?
            .success(),
        "无法解压更新"
    );
    let new = staging
        .path()
        .join(download.release.name.trim_end_matches(".zip"))
        .join("FastCull.app");
    ensure!(
        new.join("Contents/MacOS/fastcull").is_file()
            && new
                .join("Contents/Frameworks/libfastcull_raw.dylib")
                .is_file()
            && Command::new("/usr/bin/codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(&new)
                .status()?
                .success(),
        "应用包校验失败"
    );
    let backup = tempfile::Builder::new()
        .prefix("FastCull-backup-")
        .tempdir_in(parent)?
        .keep()
        .join("FastCull.app");
    fs::rename(app, &backup)?;
    if let Err(error) = fs::rename(new, app) {
        fs::rename(&backup, app).with_context(|| format!("请从 {} 恢复旧版", backup.display()))?;
        return Err(error.into());
    }
    log::info!(
        "updated to {}, backup: {}",
        download.release.version,
        backup.display()
    );
    Ok(())
}

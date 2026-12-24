use super::*;
#[cfg(windows)]
use std::io::Write;

fn manifest(v: &str) -> String {
    format!(
        "{}  FastCull-Portable-{v}-windows-x64.zip\n",
        "ab".repeat(32)
    )
}

#[test]
fn select_stable_release_by_platform_and_numeric_version() {
    let mut text = manifest("2.9.9");
    for name in [
        "FastCull-Setup-2.10.0-windows-x64.exe",
        "FastCull-2.11.0-macos-arm64.zip",
        "FastCull-2.12.0-macos-x86_64.zip",
    ] {
        text.push_str(&format!("{}  {name}\r\n", "CD".repeat(32)));
    }
    let versions = [
        Package::Portable,
        Package::Setup,
        Package::Apple,
        Package::Intel,
    ]
    .map(|p| parse_manifest(&text, p).unwrap().version);
    assert!(versions.windows(2).all(|w| w[1] > w[0]));
    assert_eq!(versions[0], Version::new(2, 9, 9));
    assert_eq!(versions[3], Version::new(2, 12, 0));
}

#[test]
fn reject_bad_versions_hashes_and_conflicts() {
    for text in [
        manifest("../4.0.0"),
        manifest("3.1.0-rc.2"),
        manifest("2.12.1+local"),
        manifest("01.0.1"),
        manifest("1.2.3").replacen("ab", "xx", 1),
        manifest("1.2.3") + &manifest("1.2.4"),
        "missing".into(),
    ] {
        assert!(parse_manifest(&text, Package::Portable).is_err(), "{text}");
    }
}

#[test]
fn daily_check_expires_and_retries_missing_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let stamp = dir.path().join("check");
    assert!(due(&stamp));
    let file = File::create(&stamp).unwrap();
    assert!(!due(&stamp));
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(86401))
        .unwrap();
    assert!(due(&stamp));
}

#[test]
fn detect_modification_after_download() {
    let mut release = parse_manifest(&manifest("5.0.0"), Package::Portable).unwrap();
    release.sha256 = format!("{:x}", Sha256::digest(b"original"));
    let d = Download {
        release,
        dir: tempfile::tempdir().unwrap(),
    };
    fs::write(d.path(), b"original").unwrap();
    assert!(d.verified().is_ok());
    fs::write(d.path(), b"tampered").unwrap();
    assert!(d.verified().is_err());
}

#[cfg(windows)]
fn fixture() -> File {
    let file = tempfile::tempfile().unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for name in [
        "FastCull.exe",
        "fastcull_raw.dll",
        "vcomp140.dll",
        "THIRD-PARTY-NOTICES.txt",
        "Info.lua",
        "../escape",
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"new").unwrap();
    }
    let mut file = zip.finish().unwrap();
    file.rewind().unwrap();
    file
}

#[cfg(windows)]
#[test]
fn blocked_last_file_rolls_back_all_previous_files() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = tempfile::tempdir().unwrap();
    let exe = root.path().join("fastcull.exe");
    fs::write(&exe, b"old").unwrap();
    fs::write(root.path().join("fastcull_raw.dll"), b"decoder").unwrap();
    let _lock = File::options().read(true).share_mode(1).open(&exe).unwrap();
    assert!(windows::replace_core(root.path(), fixture()).is_err());
    assert_eq!(fs::read(&exe).unwrap(), b"old");
    assert_eq!(
        fs::read(root.path().join("fastcull_raw.dll")).unwrap(),
        b"decoder"
    );
    assert!(!root.path().join("vcomp140.dll").exists());
}

#[cfg(windows)]
#[test]
fn replace_running_image_in_private_copy() {
    if let Some(path) = std::env::var_os("FASTCULL_TEST_CLONE") {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(exe, PathBuf::from(path));
        assert!(exe.ends_with("FastCull.lrplugin/fastcull.exe"));
        let mut bytes = Vec::new();
        fixture().read_to_end(&mut bytes).unwrap();
        let queue = |version: &str| {
            let mut release = parse_manifest(&manifest(version), Package::Portable).unwrap();
            release.sha256 = format!("{:x}", Sha256::digest(&bytes));
            let d = Download {
                release,
                dir: tempfile::tempdir().unwrap(),
            };
            fs::write(d.path(), &bytes).unwrap();
            let mut updater = Updater {
                state: State::Ready(d),
                ..Default::default()
            };
            updater.on_exit();
        };
        let started = std::time::SystemTime::now();
        queue(CURRENT);
        assert!(install_on_success(started).is_err());
        queue("999.0.0");
        assert!(install_on_success(std::time::UNIX_EPOCH).is_err());
        queue("999.0.0");
        install_on_success(started).unwrap();
        assert!(
            fs::read_dir(exe.parent().unwrap())
                .unwrap()
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("FastCull-backup-")
                    && entry.path().join("FastCull.exe").is_file())
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let app = root.path().join("FastCull.lrplugin");
    fs::create_dir(&app).unwrap();
    let exe = app.join("fastcull.exe");
    fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    fs::write(app.join("Info.lua"), b"custom").unwrap();
    fs::write(app.join("sample.xmp"), b"rating").unwrap();
    let status = Command::new(&exe)
        .env("FASTCULL_TEST_CLONE", &exe)
        .args([
            "--exact",
            "update::tests::replace_running_image_in_private_copy",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(exe).unwrap(), b"new");
    assert_eq!(fs::read(app.join("Info.lua")).unwrap(), b"custom");
    assert_eq!(fs::read(app.join("sample.xmp")).unwrap(), b"rating");
    assert!(!root.path().join("escape").exists());
}

#[test]
#[ignore = "requires GitHub; never launches a downloaded executable"]
fn github_release_download() {
    let release = latest(Package::detect().unwrap()).unwrap();
    println!("{} {}", release.name, release.sha256);
    let downloaded = Download::get(release).unwrap();
    let _file = downloaded.verified().unwrap();
    #[cfg(windows)]
    if downloaded.release.package == Package::Portable {
        let root = tempfile::tempdir().unwrap();
        windows::replace_core(root.path(), _file).unwrap();
        assert!(root.path().join("FastCull.exe").metadata().unwrap().len() > 1000000);
    }
}

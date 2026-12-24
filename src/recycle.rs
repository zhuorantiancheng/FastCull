//! Recycle marked photos and sidecars owned only by those photos.
use crate::{formats, organizing::path_key, platform, relocating::ordinary_file};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows_shell;

pub fn legacy_directory() -> PathBuf {
    platform::data_directory().join("recovery")
}

fn sidecar(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xmp") || ext.eq_ignore_ascii_case("acr"))
}

fn companions(photos: &[PathBuf]) -> Result<Vec<Vec<PathBuf>>> {
    let selected: HashSet<_> = photos.iter().map(|photo| path_key(photo)).collect();
    let mut owners = HashMap::new();
    for (index, photo) in photos.iter().enumerate() {
        for candidate in formats::companions(photo) {
            owners
                .entry(path_key(&candidate))
                .and_modify(|owner| *owner = None)
                .or_insert(Some(index));
        }
    }
    let parents: BTreeSet<_> = photos.iter().filter_map(|path| path.parent()).collect();
    let mut companions = vec![Vec::new(); photos.len()];
    for parent in parents {
        let mut protected = HashSet::new();
        let mut matches = Vec::new();
        for entry in fs::read_dir(parent)? {
            let path = entry?.path();
            if sidecar(&path) {
                if let Some(Some(owner)) = owners.get(&path_key(&path)) {
                    matches.push((*owner, path));
                }
            } else if !selected.contains(&path_key(&path)) {
                // Preserve a bare sidecar used by a same-stem sibling,
                // including RAW formats FastCull cannot open.
                protected.extend(
                    formats::companions(&path)
                        .into_iter()
                        .chain([path.with_extension("xmp"), path.with_extension("acr")])
                        .map(|path| path_key(&path))
                        .filter(|key| owners.contains_key(key)),
                );
            }
        }
        for (index, path) in matches {
            if !protected.contains(&path_key(&path)) {
                ensure!(
                    ordinary_file(&path)?,
                    "旁车不是普通文件：{}",
                    path.display()
                );
                companions[index].push(path);
            }
        }
    }
    Ok(companions)
}

pub struct Outcome {
    pub removed: Vec<usize>,
    pub error: Option<String>,
}

pub fn photos(photos: &[PathBuf]) -> Outcome {
    photos_with(photos, recycle_file)
}

#[cfg(windows)]
use windows_shell::recycle as recycle_file;

#[cfg(target_os = "macos")]
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[cfg(target_os = "macos")]
fn recycle_file(path: &Path) -> Result<()> {
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyObject, Bool},
    };
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    autoreleasepool(|_| unsafe {
        let manager: Retained<AnyObject> = msg_send![class!(NSFileManager), defaultManager];
        let path = CString::new(path.as_os_str().as_bytes())?;
        let url: Retained<AnyObject> = msg_send![class!(NSURL),
            fileURLWithFileSystemRepresentation: path.as_ptr(),
            isDirectory: Bool::NO,
            relativeToURL: std::ptr::null::<AnyObject>()
        ];
        let moved: Bool = msg_send![&*manager, trashItemAtURL: &*url,
            resultingItemURL: std::ptr::null_mut::<*mut AnyObject>(),
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        ensure!(moved.as_bool(), "系统无法把这个文件移到废纸篓");
        Ok(())
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn recycle_file(path: &Path) -> Result<()> {
    let output = std::process::Command::new("gio")
        .args(["trash", "--"])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn photos_with(photos: &[PathBuf], mut recycle: impl FnMut(&Path) -> Result<()>) -> Outcome {
    let mut removed = Vec::new();
    let mut error = None;
    let plan = (|| -> Result<Vec<Vec<PathBuf>>> {
        ensure!(!photos.is_empty(), "未选择照片");
        let mut unique = HashSet::new();
        for path in photos {
            ensure!(
                path.is_absolute() && formats::supported(path),
                "照片路径无效：{}",
                path.display()
            );
            ensure!(
                ordinary_file(path).with_context(|| path.display().to_string())?,
                "不是普通照片文件：{}",
                path.display()
            );
            ensure!(
                unique.insert(path_key(path)),
                "照片重复：{}",
                path.display()
            );
        }
        companions(photos)
    })();
    match plan {
        Ok(sidecars) => {
            for (i, (path, companions)) in photos.iter().zip(sidecars).enumerate() {
                let mut group = std::iter::once(path).chain(companions.iter());
                for file in &mut group {
                    let result = (|| -> Result<()> {
                        ensure!(ordinary_file(file)?, "文件类型已改变");
                        recycle(file)?;
                        ensure!(!file.try_exists()?, "文件仍在原位置");
                        Ok(())
                    })();
                    if let Err(e) = result {
                        let detail = format!("{}：{e:#}", file.display());
                        log::error!("recycle {detail}");
                        error.get_or_insert(detail);
                        break;
                    }
                    if file == path {
                        removed.push(i);
                    }
                }
            }
        }
        Err(e) => error = Some(format!("{e:#}")),
    }
    Outcome { removed, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycles_only_selected_photos_and_unshared_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let at = |name| directory.path().join(name);
        let photo = at("one.ARW");
        let shared = at("one.xmp");
        let private = at("one.ARW.acr");
        for (path, contents) in [
            (&photo, "photo"),
            (&private, "private"),
            (&shared, "shared"),
            (&at("one.CR3"), "sibling"),
            (&at("two.ARW"), "another photo"),
        ] {
            fs::write(path, contents).unwrap();
        }
        let outcome = photos_with(std::slice::from_ref(&photo), |path| {
            fs::rename(path, path.with_extension("test-recycled"))?;
            Ok(())
        });
        assert_eq!(outcome.removed, [0]);
        assert!(outcome.error.is_none());
        assert!(shared.exists());
        assert!(at("one.CR3").exists());
        assert!(at("two.ARW").exists());
        assert_eq!(
            fs::read_to_string(photo.with_extension("test-recycled")).unwrap(),
            "photo"
        );
        assert_eq!(
            fs::read_to_string(private.with_extension("test-recycled")).unwrap(),
            "private"
        );
    }

    #[test]
    fn failed_photo_stays_marked_and_its_sidecar_stays_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let failed = directory.path().join("one.ARW");
        let companion = failed.with_extension("xmp");
        let moved = directory.path().join("two.ARW");
        for path in [&failed, &companion, &moved] {
            fs::write(path, b"fixture").unwrap();
        }
        let outcome = photos_with(&[failed.clone(), moved.clone()], |path| {
            ensure!(path == moved, "simulated OS refusal");
            fs::rename(path, path.with_extension("test-recycled"))?;
            Ok(())
        });
        assert_eq!(outcome.removed, [1]);
        assert!(outcome.error.unwrap().contains("simulated OS refusal"));
        assert!(failed.exists());
        assert!(companion.exists());
        assert!(!moved.exists());
    }
}

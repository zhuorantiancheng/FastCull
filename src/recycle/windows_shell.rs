use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::E_ABORT,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Shell::{
            FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, FOFX_ADDUNDORECORD,
            FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
            IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
            SHCreateItemFromParsingName, TSF_DELETE_RECYCLE_IF_POSSIBLE,
        },
    },
    core::{HRESULT, PCWSTR, implement},
};

#[implement(IFileOperationProgressSink)]
struct RecycleReceipt(Arc<AtomicBool>);

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for RecycleReceipt_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Option<&IShellItem>) -> windows::core::Result<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0 {
            Ok(())
        } else {
            Err(E_ABORT.into())
        }
    }

    fn PostDeleteItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        result: HRESULT,
        new_item: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        result.ok()?;
        self.0.store(new_item.is_some(), Ordering::Relaxed);
        Ok(())
    }

    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn shell_recycle(path: &Path) -> Result<()> {
    let wide: Vec<_> = path
        .as_os_str()
        .encode_wide()
        .map(|unit| {
            if unit == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                unit
            }
        })
        .chain(Some(0))
        .collect();
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let confirmed = Arc::new(AtomicBool::new(false));
    // The background job is an STA. The Shell must return a recycle-bin item
    // via PostDeleteItem before the caller can release its source safeguard.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        operation.SetOperationFlags(
            FOFX_RECYCLEONDELETE
                | FOFX_ADDUNDORECORD
                | FOF_NOCONFIRMATION
                | FOF_WANTNUKEWARNING
                | FOFX_EARLYFAILURE
                | FOF_NOERRORUI
                | FOF_SILENT,
        )?;
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
        let sink: IFileOperationProgressSink = RecycleReceipt(confirmed.clone()).into();
        operation.DeleteItem(&item, &sink)?;
        if let Err(error) = operation.PerformOperations() {
            ensure!(
                error.code() != E_ABORT,
                "Windows 中止了操作，文件未确认进入回收站"
            );
            return Err(error.into());
        }
        ensure!(
            !operation.GetAnyOperationsAborted()?.as_bool(),
            "系统取消了回收操作"
        );
    }
    ensure!(
        confirmed.load(Ordering::Relaxed),
        "系统未确认文件进入回收站"
    );
    Ok(())
}

pub fn recycle(path: &Path) -> Result<()> {
    protect_original(path, shell_recycle)
}

fn protect_original(path: &Path, recycle: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = path.parent().context("照片缺少原目录")?;
    let guard = tempfile::Builder::new()
        .prefix(".fastcull-recycle-")
        .tempdir_in(parent)
        .context("无法在原目录建立文件保护，已停止回收")?;
    let name = path.file_name().context("照片缺少文件名")?;
    let link = guard.path().join(name);
    fs::hard_link(path, &link).context("无法保护原文件，已停止回收")?;
    let result = recycle(path);
    let original = path.try_exists();
    if result.is_ok() && matches!(original, Ok(false)) {
        return Ok(());
    }
    if !matches!(original, Ok(true))
        && let Err(error) = fs::hard_link(&link, path)
    {
        let saved = guard.keep().join(name);
        return Err(error)
            .with_context(|| format!("恢复原路径失败，原始数据位于 {}", saved.display()));
    }
    result.and_then(|()| anyhow::bail!("回收后原路径仍有文件"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_recycle_restores_original_if_shell_removed_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.ARW");
        fs::write(&path, "original").unwrap();
        let moved = directory.path().join("simulated-shell-result");
        let result = protect_original(&path, |source| {
            fs::rename(source, &moved)?;
            anyhow::bail!("no recycle receipt");
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no recycle receipt")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}

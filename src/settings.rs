//! Per-user culling preferences, independent of photo metadata.
use eframe::egui;
use std::{io::Write, path::Path};

/// Only for FastCull's small, replaceable preference files. A background
/// reader on Windows can briefly deny DELETE sharing on the old settings.
/// Keep the staged file and retry the rename, never truncate the old file.
pub(crate) fn persist_preference(
    file: tempfile::NamedTempFile,
    path: &Path,
) -> std::io::Result<()> {
    #[cfg(windows)]
    let file = {
        let mut staged = file;
        for delay in [12, 32, 64] {
            match staged.persist(path) {
                Ok(_) => return Ok(()),
                Err(e) if matches!(e.error.raw_os_error(), Some(5 | 32 | 33)) => {
                    staged = e.file;
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
                Err(e) => return Err(e.error),
            }
        }
        staged
    };
    file.persist(path).map(|_| ()).map_err(|e| e.error)
}

#[derive(Default)]
pub struct Settings {
    pub focus_on_unviewed: bool,
    pub disable_cull_raw: bool,
    disable_updates: bool,
    pub updates: crate::update::Updater,
    error: Option<String>,
}

impl Settings {
    pub fn load() -> Self {
        Self::from_path(&Self::path())
    }

    fn path() -> std::path::PathBuf {
        std::env::var_os("FASTCULL_SETTINGS_FILE")
            .map(Into::into)
            .unwrap_or_else(|| fastcull::platform::data_directory().join("settings.txt"))
    }

    fn from_path(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        Self {
            disable_updates: text.lines().any(|line| line.trim() == "auto_update=false"),
            disable_cull_raw: text.lines().any(|line| line.trim() == "cull_raw=false"),
            focus_on_unviewed: text
                .lines()
                .any(|line| line.trim() == "focus_on_unviewed=true"),
            ..Default::default()
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        writeln!(file, "focus_on_unviewed={}", self.focus_on_unviewed)?;
        writeln!(file, "cull_raw={}", !self.disable_cull_raw)?;
        writeln!(file, "auto_update={}", !self.disable_updates)?;
        persist_preference(file, path)
    }

    pub fn menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(300.);
        ui.set_max_width(340.);
        crate::appearance::options(ui);
        #[cfg(any(windows, target_os = "macos"))]
        {
            ui.separator();
            ui.strong("选片预览");
            let mut enabled = !self.disable_cull_raw;
            if ui.checkbox(&mut enabled, "停留后自动显影 RAW").changed() {
                self.disable_cull_raw = !enabled;
                self.persist();
            }
            ui.weak("先显示内嵌预览，再替换为本地 RAW 显影。曝光快调对两者都生效。");
        }
        ui.separator();
        ui.strong("放大浏览");
        let changed = ui
            .checkbox(&mut self.focus_on_unviewed, "100% 切图时自动定位对焦点")
            .changed();
        ui.weak("仅首次查看时定位，再次查看保留上次位置。")
            .on_hover_text("照片没有可用对焦点时保留当前位置。");
        if changed {
            self.persist();
        }
        ui.separator();
        self.update_menu(ui);
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        self.updates.poll(ctx, !self.disable_updates);
    }

    fn persist(&mut self) {
        self.error = self.save(&Self::path()).err().map(|e| {
            log::warn!("culling preference: {e}");
            format!("本次已生效，设置保存失败：{e}")
        });
    }

    pub fn update_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(300.);
        ui.set_max_width(340.);
        self.updates.menu(ui);
        let mut auto = !self.disable_updates;
        if ui
            .checkbox(&mut auto, "启动时自动检查更新（每天一次）")
            .changed()
        {
            self.disable_updates = !auto;
            self.persist();
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn preference_rename_retries_a_short_lock_and_preserves_a_busy_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        std::fs::write(&path, "previous").unwrap();
        let read_lock = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap()
        };
        let held = read_lock();
        let settings = Settings {
            focus_on_unviewed: true,
            ..Default::default()
        };
        assert!(settings.save(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(18));
            drop(held);
        });
        settings.save(&path).unwrap();
        release.join().unwrap();
        assert!(Settings::from_path(&path).focus_on_unviewed);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn old_settings_enable_checks_and_opt_out_preserves_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        std::fs::write(&path, "focus_on_unviewed=true\n").unwrap();
        let mut settings = Settings::from_path(&path);
        assert!(!settings.disable_updates);
        settings.disable_updates = true;
        settings.save(&path).unwrap();
        let saved = Settings::from_path(&path);
        assert!(saved.disable_updates && saved.focus_on_unviewed);
    }

    #[test]
    fn cull_raw_defaults_on_and_opt_out_survives_other_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        std::fs::write(&path, "focus_on_unviewed=true\nauto_update=false\n").unwrap();
        let mut settings = Settings::from_path(&path);
        assert!(!settings.disable_cull_raw);
        settings.disable_cull_raw = true;
        settings.save(&path).unwrap();
        let saved = Settings::from_path(&path);
        assert!(saved.disable_cull_raw && saved.disable_updates && saved.focus_on_unviewed);
    }
    #[test]
    fn focus_preference_defaults_off_and_survives_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings/settings.txt");
        let mut settings = Settings::from_path(&path);
        assert!(!settings.focus_on_unviewed);
        for enabled in [true, false, true] {
            settings.focus_on_unviewed = enabled;
            settings.save(&path).unwrap();
            assert_eq!(Settings::from_path(&path).focus_on_unviewed, enabled);
        }
        std::fs::write(&path, "focus_on_unviewed=invalid\nfuture_setting=true\n").unwrap();
        assert!(!Settings::from_path(&path).focus_on_unviewed);
    }
}

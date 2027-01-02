//! Quick adjustments in the culling toolbar. A RAW control is usable only
//! while the active pane can draw that photo's linear scene.
use super::{App, control_group, egui};
use fastcull::xmp::{BasicControl, Updates};

const EXPOSURE: [(&str, i32); 4] = [("−1", -3), ("−⅓", -1), ("+⅓", 1), ("+1", 3)];
const TONE: [(&str, i32); 4] = [("−30", -30), ("−10", -10), ("+10", 10), ("+30", 30)];

/// Reserve the readout width even when settings are pending or at the limits.
/// The buttons stay under the pointer across edits and navigation.
struct ButtonRow {
    step: f32,
    gap: f32,
    divider: f32,
    compact: bool,
}
impl ButtonRow {
    fn new(width: f32) -> Self {
        let compact = width < 730.;
        let (gap, divider) = if compact { (2., 12.) } else { (4., 24.) };
        let mut row = Self {
            step: 0.,
            gap,
            divider,
            compact,
        };
        let tone = row.width(false);
        let available = if width < 600. {
            (width - 2. * tone - divider) / 8.
        } else {
            (width - row.width(true) - 2. * (tone + divider)) / 12.
        };
        row.step = available.floor().clamp(25., 50.);
        row
    }

    fn widths(&self, ev: bool) -> (f32, f32) {
        match (ev, self.compact) {
            (true, false) => (72., 52.),
            (true, true) => (66., 42.),
            (false, false) => (40., 46.),
            (false, true) => (30., 34.),
        }
    }

    fn width(&self, ev: bool) -> f32 {
        let (label, readout) = self.widths(ev);
        label + readout + 4. * self.step + 5. * self.gap
    }

    fn separate(&self, ui: &mut egui::Ui, wrap: bool) {
        if wrap {
            ui.end_row();
            return;
        }
        let size = egui::vec2(self.divider, ui.spacing().interact_size.y);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let line = egui::Stroke::new(1., crate::appearance::palette(ui.ctx()).border);
        ui.painter()
            .vline(rect.center().x, rect.shrink(3.).y_range(), line);
    }

    /// A nonzero result is a signed step. Zero is an explicit reset.
    fn group(
        &self,
        ui: &mut egui::Ui,
        label: &str,
        ev: bool,
        value: Option<i32>,
        limit: i32,
        unavailable: Option<&str>,
    ) -> Option<i32> {
        let mut clicked = None;
        let (title_width, readout_width) = self.widths(ev);
        let current = value.unwrap_or_default();
        let palette = crate::appearance::palette(ui.ctx());
        let enabled = unavailable.is_none() && value.is_some();
        let hint = unavailable.unwrap_or("已到调节范围边界");
        let height = ui.spacing().interact_size.y;
        let font = if self.compact { 12. } else { 13. };
        control_group(ui, self.width(ev), |ui| {
            ui.spacing_mut().button_padding = egui::vec2(1., 0.);
            ui.spacing_mut().item_spacing.x = self.gap;
            ui.add_sized(
                [title_width, height],
                egui::Label::new(egui::RichText::new(label).size(font)).selectable(false),
            );
            for (text, delta) in if ev { EXPOSURE } else { TONE } {
                let in_bounds = if delta < 0 {
                    current > -limit
                } else {
                    current < limit
                };
                let step = egui::Button::new(egui::RichText::new(text).size(font))
                    .min_size(egui::vec2(self.step, height))
                    .corner_radius(4);
                if ui
                    .add_enabled(enabled && in_bounds, step)
                    .on_hover_text(format!(
                        "{label} {text}{}，立即保存",
                        if ev { " EV" } else { "" }
                    ))
                    .on_disabled_hover_text(hint)
                    .clicked()
                {
                    clicked = Some(delta);
                }
            }
            let text = match value {
                None => "—".into(),
                Some(v) if ev => format!("{:+.2}", f64::from(v) / 1e6),
                Some(0) => "0".into(),
                Some(v) => format!("{v:+}"),
            };
            let color = if current == 0 {
                palette.muted
            } else {
                palette.accent
            };
            let readout = egui::Button::new(
                egui::RichText::new(text)
                    .monospace()
                    .size(font)
                    .color(color),
            )
            .min_size(egui::vec2(readout_width, height))
            .frame_when_inactive(false);
            if ui
                .add_enabled(enabled, readout)
                .on_hover_text(format!("将{label}归零"))
                .on_disabled_hover_text(hint)
                .clicked()
                && current != 0
            {
                clicked = Some(0);
            }
        });
        clicked
    }
}

impl App {
    pub(super) fn exposure_limit(&self) -> Option<i32> {
        if fastcull::formats::is_jpeg(&self.paths[self.current]) {
            return Some(5_000_000);
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(scene) = self.scenes.get(self.current) {
            return scene.exposure_limit;
        }
        None
    }

    fn tone_unavailable(&self, enabled: bool) -> Option<&'static str> {
        if !enabled || self.photo_job.is_some() || self.close_dialog {
            return Some("请先完成当前操作并选中照片");
        }
        if self
            .exposure_preview
            .as_ref()
            .is_none_or(|r| r.error().is_some())
        {
            return Some("当前没有可用的 GPU 调光预览");
        }
        if fastcull::formats::is_jpeg(&self.paths[self.current]) {
            return None;
        }
        if self.grid {
            return Some("请在单图或对比视图中调整 RAW");
        }
        if !self.cull_raw_enabled() {
            return Some("请在设置中开启「停留后自动显影 RAW」");
        }
        #[cfg(any(windows, target_os = "macos"))]
        let zoomed = self
            .compare
            .as_ref()
            .map_or(self.zoom, |c| c.views[c.active].zoom > 0.);
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(scene) = self.scenes.get(self.current)
            && (!zoomed || scene.full)
            && scene.texture.ready_for_display()
        {
            return None;
        }
        Some("等待 RAW 显影就绪。显影失败时按 R 重试")
    }

    fn tone_supported(&self, control: BasicControl) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        if !self.scenes.get(self.current).is_some_and(|s| s.modern_tone) {
            return false;
        }
        // Don't replace an unknown Lightroom value with a guessed zero.
        self.session.is_none()
            || self
                .baselines
                .get(&self.paths[self.current])
                .is_some_and(|b| match control {
                    BasicControl::Highlights => b.highlights.is_some(),
                    BasicControl::Shadows => b.shadows.is_some(),
                    _ => false,
                })
    }

    pub(super) fn tone_controls(&mut self, ui: &mut egui::Ui, enabled: bool, width: f32) {
        let index = self.current;
        let jpeg = fastcull::formats::is_jpeg(&self.paths[index]);
        let reason = self.tone_unavailable(enabled);
        let photo = &self.photos[index];
        let ev = photo
            .exposure_base
            .filter(|_| !self.visible.is_empty())
            .map(|base| photo.values.exposure.unwrap_or(base));
        let limit = self.exposure_limit();
        let ev_reason = reason.or_else(|| {
            (ev.is_none() || limit.is_none()).then(|| {
                if self.develop_pending(index) {
                    "正在读取 Lightroom 曝光参数"
                } else {
                    "请检查 Lightroom 自动曝光设置及处理版本"
                }
            })
        });
        let row = ButtonRow::new(width);
        let inset = (ui.available_width() - width) * 0.5;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            ui.add_space(inset);
            let exposure = if jpeg { "JPEG 曝光" } else { "RAW 曝光" };
            if let Some(thirds) =
                row.group(ui, exposure, true, ev, limit.unwrap_or_default(), ev_reason)
            {
                self.adjust_exposure(thirds);
            }
            if jpeg {
                return;
            }
            let pair = 2. * row.width(false) + row.divider;
            row.separate(ui, width < row.width(true) + row.divider + pair);
            for (control, label) in [
                (BasicControl::Highlights, "高光"),
                (BasicControl::Shadows, "阴影"),
            ] {
                if control == BasicControl::Shadows {
                    row.separate(ui, width < pair);
                }
                let unsupported = reason.or_else(|| {
                    (!self.tone_supported(control))
                        .then_some("当前处理版本或 Lightroom 会话未提供此项参数")
                });
                let current = self.photos[index].values.basic.get(control).unwrap_or(0);
                let displayed =
                    (!self.visible.is_empty() && self.photos[index].loaded).then_some(current);
                if let Some(delta) = row.group(ui, label, false, displayed, 100, unsupported) {
                    let target = if delta == 0 {
                        0
                    } else {
                        (current + delta).clamp(-100, 100)
                    };
                    let mut update = Updates::default();
                    update.basic.set(control, Some(target));
                    self.save(update);
                }
            }
        });
    }
}

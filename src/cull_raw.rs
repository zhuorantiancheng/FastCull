//! One decode in flight. Keep at most two scenes, either the two visible
//! panes or the current photo and one neighbour in the direction of travel.
//! Never put a slow frame on the UI thread or queue work for the whole strip.
use crate::raw_preview::{LinearImage, LinearTexture, Preview, Settings};
use anyhow::{Result, ensure};
use eframe::egui;
use fastcull::{local_raw, xmp};
#[path = "cull_alignment.rs"]
mod alignment;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const SETTLE: Duration = Duration::from_millis(75);
const SCROLL_SETTLE: Duration = Duration::from_millis(160);

type Stamp = (u64, std::time::SystemTime);
fn stamp(path: &std::path::Path) -> std::io::Result<Stamp> {
    let m = std::fs::metadata(path)?;
    Ok((m.len(), m.modified()?))
}
fn sidecar(path: &std::path::Path) -> std::io::Result<Option<Stamp>> {
    match stamp(&path.with_extension("xmp")) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub index: usize,
    pub path: PathBuf,
    pub balance: Option<xmp::WhiteBalance>,
    pub edge: u32,
}

pub struct Scene {
    pub texture: Arc<LinearTexture>,
    pub full: bool,
    settings: Settings,
    source: Stamp,
    sidecar: Option<Stamp>,
}

impl Scene {
    fn current(&self, target: &Target) -> bool {
        stamp(&target.path).is_ok_and(|s| s == self.source)
            && sidecar(&target.path).is_ok_and(|s| s == self.sidecar)
    }
    pub fn display(&self, exposure: Option<i32>) -> Settings {
        apply_exposure(self.settings, exposure)
    }
}

fn apply_exposure(mut settings: Settings, exposure: Option<i32>) -> Settings {
    if let Some(ev) = exposure {
        settings.exposure = (f64::from(ev) / 1_000_000.) as f32;
    }
    settings
}

fn develop(
    target: &Target,
    preview: &Preview,
    stop: &AtomicBool,
    guide: Option<egui::TextureId>,
) -> Result<Scene> {
    let cancelled = || stop.load(Ordering::Acquire);
    let before = stamp(&target.path)?;
    let xmp_before = sidecar(&target.path)?;
    let packet = crate::raw_editor::initial_packet(&target.path)?;
    let values = xmp::parse_values(&packet)?;
    ensure!(!cancelled(), "已切换照片");
    let rendered = local_raw::render_culling_scene(
        &local_raw::SceneRequest {
            source: target.path.clone(),
            xmp: packet,
            max_edge: target.edge,
        },
        target.balance,
        &cancelled,
    )?;
    ensure!(
        !cancelled() && stamp(&target.path)? == before,
        "显影期间原片已更改"
    );
    let (image, _) = LinearImage::from_frame(rendered.frame);
    let mut settings = apply_exposure(
        Settings {
            basic: xmp::BasicControl::ALL
                .map(|c| values.basic.get(c).unwrap_or_default() as f32 / 100.),
            ..Default::default()
        },
        values.exposure,
    );
    let texture = preview.prepare_linear(image).map_err(anyhow::Error::msg)?;
    let started = Instant::now();
    if !cancelled()
        && let Some(samples) = preview.cull_samples(&texture)
        && !cancelled()
    {
        let size = texture.size_vec2();
        let reference = guide
            .and_then(|id| preview.preview_guide(id))
            .or_else(|| fastcull::imaging::culling_guide(&target.path));
        ensure!(!cancelled(), "已切换照片");
        let crop = values
            .crop
            .filter(|_| fastcull::formats::is_dng(&target.path));
        settings.cull = alignment::measure(reference, size, crop, &samples);
        log::info!(
            "cull RAW radial_noise={:?} analysis_ms={:.2}",
            settings.cull,
            started.elapsed().as_secs_f64() * 1000.
        );
    }
    ensure!(
        !cancelled() && stamp(&target.path)? == before,
        "显影已取消或原片已更改"
    );
    Ok(Scene {
        texture,
        full: target.edge == 0,
        settings,
        source: before,
        sidecar: xmp_before,
    })
}

type Outcome = Result<Scene, String>;
struct Slot {
    target: Target,
    since: Instant,
    result: Option<Outcome>,
    speculative: bool,
}
struct Job {
    target: Target,
    stop: Arc<AtomicBool>,
    receive: mpsc::Receiver<Outcome>,
    speculative: bool,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub struct Scenes {
    slots: Vec<Slot>,
    job: Option<Job>,
    warmed: bool,
    last: Option<(usize, Instant)>,
    scrolling: bool,
}
impl Scenes {
    pub fn pending(&self, index: usize) -> bool {
        self.slots
            .iter()
            .any(|s| !s.speculative && s.target.index == index && s.result.is_none())
    }
    pub fn neighbor_ready(&self, index: usize) -> bool {
        self.slots
            .iter()
            .any(|s| s.target.index == index && s.speculative && matches!(s.result, Some(Ok(_))))
    }
    pub fn get(&self, index: usize) -> Option<&Scene> {
        self.slots
            .iter()
            .find(|s| !s.speculative && s.target.index == index)?
            .result
            .as_ref()?
            .as_ref()
            .ok()
    }
    pub fn status(&self, index: usize, zoom: bool) -> Option<&'static str> {
        let slot = self
            .slots
            .iter()
            .find(|s| !s.speculative && s.target.index == index)?;
        Some(match &slot.result {
            Some(Ok(scene)) if scene.full => "RAW 已显影",
            Some(Ok(_)) if zoom => "100% 原预览",
            Some(Ok(_)) => "RAW 适屏",
            Some(Err(_)) => "原预览 · RAW 失败，按 R 重试",
            None if self
                .job
                .as_ref()
                .is_some_and(|job| job.target == slot.target) =>
            {
                "预览 · RAW 显影中"
            }
            None => "快速预览",
        })
    }
    pub fn invalidate(&mut self, index: usize) {
        self.slots.retain(|s| s.target.index != index);
        if let Some(job) = &self.job
            && job.target.index == index
        {
            job.stop.store(true, Ordering::Release);
        }
    }
    fn retain(&mut self, wanted: &[Target], now: Instant) {
        if let Some(job) = &self.job
            && !wanted.contains(&job.target)
        {
            job.stop.store(true, Ordering::Release);
        }
        self.slots.retain(|s| wanted.contains(&s.target));
        for target in wanted {
            if !self.slots.iter().any(|s| s.target == *target) {
                self.slots.push(Slot {
                    target: target.clone(),
                    since: now,
                    result: None,
                    speculative: false,
                });
            }
        }
    }
    fn plan(&mut self, visible: &[Target], next: Option<Target>, now: Instant) {
        if let Some(active) = visible.first()
            && self.last.is_none_or(|(id, _)| id != active.index)
        {
            self.scrolling = self
                .last
                .is_some_and(|(_, at)| now.duration_since(at) < SCROLL_SETTLE);
            self.last = Some((active.index, now));
        }
        if let Some(job) = &self.job
            && !visible.contains(&job.target)
            && (!job.speculative
                || visible
                    .first()
                    .is_none_or(|active| self.get(active.index).is_none()))
        {
            job.stop.store(true, Ordering::Release);
        }
        if let ([active], Some(next)) = (visible, next)
            && next.index != active.index
        {
            self.retain(&[active.clone(), next], now);
        } else {
            self.retain(visible, now);
        }
        for slot in &mut self.slots {
            let speculative = !visible.contains(&slot.target);
            if slot.speculative && !speculative {
                slot.since = now;
                if let Some(outcome) = &slot.result {
                    if outcome
                        .as_ref()
                        .is_ok_and(|scene| scene.current(&slot.target))
                    {
                        log::info!("cull RAW prefetch hit index={}", slot.target.index);
                    } else {
                        // A failed speculative job must not suppress a visible retry.
                        slot.result = None;
                    }
                }
            }
            slot.speculative = speculative;
        }
    }
    fn receive(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.receive.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("显影任务提前退出".into()),
        };
        // Even A -> B -> A must reject the first A after it was cancelled.
        if !job.stop.load(Ordering::Acquire)
            && let Some(slot) = self.slots.iter_mut().find(|s| s.target == job.target)
        {
            if job.speculative
                && !slot.speculative
                && !result
                    .as_ref()
                    .is_ok_and(|scene| scene.current(&slot.target))
            {
                self.job = None;
                return;
            }
            match &result {
                Ok(_) if slot.speculative => {
                    log::info!("cull RAW prefetched index={}", slot.target.index)
                }
                Ok(scene) => log::info!(
                    "cull RAW ready index={} size={:?} since_preview_ms={:.1}",
                    slot.target.index,
                    scene.texture.size_vec2(),
                    slot.since.elapsed().as_secs_f64() * 1000.
                ),
                Err(e) => log::warn!("cull RAW fallback index={} {e}", slot.target.index),
            }
            slot.result = Some(result);
        }
        self.job = None;
    }
    fn candidate(&self, wanted: &[Target]) -> Option<usize> {
        let visible = wanted.iter().find_map(|key| {
            self.slots
                .iter()
                .position(|s| s.target == *key && s.result.is_none())
        });
        if visible.is_some() {
            return visible;
        }
        if wanted.len() != 1 || self.get(wanted[0].index).is_none() {
            return None;
        }
        self.slots
            .iter()
            .position(|s| s.speculative && s.result.is_none())
    }
    pub fn update(
        &mut self,
        ctx: &egui::Context,
        preview: &Arc<Preview>,
        wanted: &[Target],
        next: Option<Target>,
        guide: impl FnOnce(usize) -> Option<egui::TextureHandle>,
    ) {
        let now = Instant::now();
        self.plan(wanted, next, now);
        if !self.warmed && !wanted.is_empty() {
            self.warmed = true;
            preview.prewarm();
        }
        self.receive();
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
            return;
        }
        let Some(index) = self.candidate(wanted) else {
            return;
        };
        let slot = &mut self.slots[index];
        let delay = if self.scrolling {
            SCROLL_SETTLE
        } else {
            SETTLE
        };
        let remaining = delay.saturating_sub(now.duration_since(slot.since));
        if !remaining.is_zero() {
            ctx.request_repaint_after(remaining);
            return;
        }
        let (send, receive) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let job = Job {
            target: slot.target.clone(),
            stop: stop.clone(),
            receive,
            speculative: slot.speculative,
        };
        let target = slot.target.clone();
        // Keep egui's handle alive until the worker has submitted its read.
        // Cache eviction can otherwise destroy the underlying GPU texture.
        let reference = guide(target.index);
        let repaint = ctx.clone();
        let preview = preview.clone();
        log::info!(
            "cull RAW start index={} edge={} prefetch={} wait_ms={:.1}",
            target.index,
            target.edge,
            slot.speculative,
            slot.since.elapsed().as_secs_f64() * 1000.
        );
        match std::thread::Builder::new()
            .name("cull-raw".into())
            .spawn(move || {
                let id = reference.as_ref().map(egui::TextureHandle::id);
                let result = develop(&target, &preview, &stop, id).map_err(|e| format!("{e:#}"));
                let _ = send.send(result);
                repaint.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(job);
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            Err(e) => {
                slot.result = Some(Err(e.to_string()));
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(index: usize) -> Target {
        Target {
            index,
            path: PathBuf::from(format!("{index}.NEF")),
            balance: None,
            edge: 0,
        }
    }
    fn running(scenes: &mut Scenes) -> (Arc<AtomicBool>, mpsc::Sender<Outcome>) {
        let (send, receive) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        scenes.job = Some(Job {
            target: key(0),
            stop: stop.clone(),
            receive,
            speculative: false,
        });
        (stop, send)
    }
    #[test]
    fn cull_raw_exposure_is_absolute_and_does_not_rebake_the_scene() {
        let initial = Settings {
            exposure: -0.75,
            basic: [0.12; 7],
            ..Default::default()
        };
        assert_eq!(apply_exposure(initial, None), initial);
        let mut display = initial;
        for ev in [250_000, 250_000, -750_000, 0, 333333] {
            display = apply_exposure(display, Some(ev));
            assert_eq!(display.exposure, (f64::from(ev) / 1_000_000.) as f32);
            assert_eq!(display.basic, initial.basic);
        }
    }
    #[test]
    fn cull_raw_rejects_late_a_after_navigating_a_b_a_and_keeps_the_other_pane() {
        let mut scenes = Scenes::default();
        let now = Instant::now();
        scenes.retain(&[key(0), key(2)], now);
        let (stop, send) = running(&mut scenes);
        scenes.retain(&[key(1), key(2)], now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
        scenes.retain(&[key(0), key(2)], now + SETTLE);
        send.send(Err("stale".into())).ok().unwrap();
        scenes.receive();
        assert!(scenes.job.is_none());
        assert_eq!(scenes.slots.len(), 2);
        assert_eq!(scenes.slots[0].since, now);
        assert_eq!(scenes.slots[1].since, now + SETTLE);
        assert!(scenes.slots[1].result.is_none());
        scenes.retain(&[], now + SETTLE);
        assert!(scenes.slots.is_empty());
    }
    #[test]
    fn cull_raw_failed_scene_waits_for_retry_and_balance_changes_cancel_work() {
        let mut scenes = Scenes::default();
        let now = Instant::now();
        scenes.retain(&[key(0)], now);
        let (_, send) = running(&mut scenes);
        send.send(Err("invalid data".into())).ok().unwrap();
        scenes.receive();
        scenes.retain(&[key(0)], now + SETTLE);
        assert!(scenes.slots[0].result.as_ref().unwrap().is_err());
        assert!(scenes.get(0).is_none());
        scenes.invalidate(0);
        scenes.retain(&[key(0)], now + SETTLE);
        assert!(scenes.slots[0].result.is_none());
        let (stop, _send) = running(&mut scenes);
        let mut changed = key(0);
        changed.balance = Some(xmp::WhiteBalance::AsShot);
        scenes.retain(&[changed], now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn cull_raw_neighbor_is_hidden_retried_and_superseded_by_comparison() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(1)], Some(key(2)), now);
        assert_eq!(s.slots.len(), 2);
        assert_eq!(s.candidate(&[key(1)]), Some(0));
        assert_eq!(s.status(2, false), None);
        s.slots[1].result = Some(Err("unavailable".into()));
        s.plan(&[key(2)], Some(key(3)), now + SETTLE);
        assert!(s.scrolling);
        assert_eq!(s.status(2, false), Some("快速预览"));
        assert_eq!(s.candidate(&[key(2)]), Some(0));
        s.plan(&[key(2), key(4)], Some(key(3)), now + SCROLL_SETTLE);
        assert_eq!(s.slots.len(), 2);
        assert!(s.slots.iter().all(|slot| !slot.speculative));
        assert!(s.status(3, false).is_none());
        s.plan(&[], Some(key(3)), now + SCROLL_SETTLE);
        assert!(s.slots.is_empty());
    }

    #[test]
    fn cull_raw_inflight_neighbor_is_promoted_only_for_the_same_target() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(1)], Some(key(0)), now);
        let (stop, _send) = running(&mut s);
        s.job.as_mut().unwrap().speculative = true;
        s.plan(&[key(0)], Some(key(2)), now + SCROLL_SETTLE);
        assert!(!stop.load(Ordering::Acquire));
        assert!(!s.scrolling);
        assert_eq!(s.status(0, false), Some("预览 · RAW 显影中"));
        let mut changed = key(0);
        changed.path = "renamed.NEF".into();
        s.plan(&[changed], Some(key(2)), now + SCROLL_SETTLE);
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn cull_raw_fast_reversal_cancels_old_foreground_even_if_now_adjacent() {
        let mut s = Scenes::default();
        let now = Instant::now();
        s.plan(&[key(0)], Some(key(1)), now);
        let (stop, send) = running(&mut s);
        s.plan(&[key(1)], Some(key(0)), now + SETTLE);
        assert!(stop.load(Ordering::Acquire));
        send.send(Err("stale".into())).ok().unwrap();
        s.receive();
        assert_eq!(s.slots[s.candidate(&[key(1)]).unwrap()].target, key(1));
        assert!(s.slots.iter().all(|s| s.result.is_none()));
    }
}

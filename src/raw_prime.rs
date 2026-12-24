//! One speculative, read-only full scene for the session's current photo.
//! Never request LR exports, create a sidecar or write a full frame to disk.
use super::*;
use fastcull::{arw::ArwInfo, raw_color::Frame, raw_trace};

struct Prepared {
    stamp: Stamp,
    packet: String,
    frame: Frame,
}

pub struct Prime {
    source: PathBuf,
    info: mpsc::Receiver<(Stamp, ArwInfo)>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<Result<Prepared>>>,
    ready: Option<Prepared>,
}

impl Prime {
    pub fn start(path: &Path, speculative: bool) -> Option<Self> {
        if !supported(path) || std::env::var("FASTCULL_RAW_PRIME").is_ok_and(|v| v == "0") {
            return None;
        }
        let source = std::path::absolute(path).ok()?;
        let input = source.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (send, info) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("raw-first-scene".into())
            .spawn(move || {
                let started = Instant::now();
                let source_stamp = stamp(&input)?;
                let metadata = ArwInfo::read(&input)?;
                let (w, h) = metadata
                    .image_size
                    .or(metadata.raw_size)
                    .context("RAW 尺寸未知")?;
                // Keep idle residency bounded. Larger frames retain the editor's
                // normal fit/full policy when the user actually opens them.
                let limit = if speculative { 36_000_000 } else { 60_000_000 };
                ensure!(
                    w > 0 && h > 0 && u64::from(w) * u64::from(h) <= limit,
                    "RAW 超出预读取预算"
                );
                let _ = send.send((source_stamp.clone(), metadata));
                let packet = initial_packet(&input)?;
                ensure!(!cancel.load(Ordering::Acquire), "取消预读取");
                raw_trace::event(
                    "prime_started",
                    vec![("speculative", speculative.to_string())],
                );
                let rendered = local_raw::render_scene(&local_raw::SceneRequest {
                    source: input.clone(),
                    xmp: packet.clone(),
                    max_edge: 0,
                })?;
                ensure!(
                    !cancel.load(Ordering::Acquire) && stamp(&input)? == source_stamp,
                    "RAW 预读取已失效"
                );
                raw_trace::event(
                    "prime_ready",
                    vec![(
                        "ms",
                        format!("{:.3}", started.elapsed().as_secs_f64() * 1000.),
                    )],
                );
                Ok(Prepared {
                    stamp: source_stamp,
                    packet,
                    frame: rendered.frame,
                })
            })
            .ok()?;
        Some(Self {
            source,
            info,
            stop,
            thread: Some(thread),
            ready: None,
        })
    }

    pub fn matches(&self, path: &Path) -> bool {
        self.source == path
    }

    pub(super) fn metadata(&mut self, path: &Path) -> Option<ArwInfo> {
        let (expected, info) = self.info.try_recv().ok()?;
        if !self.matches(path) || stamp(path).ok()? != expected {
            return None;
        }
        if self.thread.as_ref().is_some_and(|t| t.is_finished()) {
            self.ready = self.thread.take()?.join().ok()?.ok().filter(|prepared| {
                initial_packet(path).is_ok_and(|packet| {
                    matches_scene(&expected, &packet, &prepared.stamp, &prepared.packet)
                })
            });
        }
        Some(info)
    }

    pub(super) fn ready(&self) -> bool {
        self.ready.is_some()
    }

    pub(super) fn consume(mut self, job: &PreviewJob) -> Option<Frame> {
        if job.edge != 0 || job.nonce != 0 || !self.matches(&job.source) {
            return None;
        }
        let ready = self.ready.is_some();
        let prepared = match self.ready.take() {
            Some(prepared) => prepared,
            None => self.thread.take()?.join().ok()?.ok()?,
        };
        if !matches_scene(
            &prepared.stamp,
            &prepared.packet,
            &job.source_stamp,
            &job.packet,
        ) {
            raw_trace::event("prime_stale", Vec::new());
            return None;
        }
        raw_trace::event(
            "prime_matched",
            vec![("ready_at_request", ready.to_string())],
        );
        Some(prepared.frame)
    }
}

impl Drop for Prime {
    fn drop(&mut self) {
        if let Some(task) = self.thread.take() {
            self.stop.store(true, Ordering::Release);
            local_raw::cancel_pending();
            // The native bridge has one active decode. Retire this one before
            // submitting a replacement, including on navigation and shutdown.
            let _ = task.join();
            local_raw::release_idle_cache();
            raw_trace::event("prime_released", Vec::new());
        }
    }
}

fn matches_scene(a: &Stamp, packet: &str, b: &Stamp, requested: &str) -> bool {
    a == b && packet == requested
}

pub(crate) fn initial_packet(path: &Path) -> Result<String> {
    let raw = xmp::packet(path)?;
    let values = raw
        .as_deref()
        .map(xmp::parse_values)
        .transpose()?
        .unwrap_or_default();
    let profile = initial_profile(path, &values);
    let materialize = needs_payload(&profile, raw.as_deref());
    let packet = raw.unwrap_or_else(xmp::template);
    if profile != fastcull::raw_color::requested_profile(&values) || materialize {
        xmp::patch(
            &packet,
            &Updates {
                camera_profile: Some(profile),
                ..Default::default()
            },
        )
    } else {
        Ok(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_matches_editor_defaults_but_rejects_changed_source_or_packet() {
        let root = tempfile::tempdir().unwrap();
        for ext in ["ARW", "NEF", "DNG"] {
            let path = root.path().join(format!("测试.{ext}"));
            fs::write(&path, [1]).unwrap();
            let sidecar = path.with_extension("xmp");
            fs::write(&sidecar, xmp::template()).unwrap();
            let packet = initial_packet(&path).unwrap();
            let source = stamp(&path).unwrap();
            let mut editor =
                Editor::new(path.clone(), &egui::Context::default(), None, None).unwrap();
            assert!(matches_scene(
                &source,
                &packet,
                &editor.source_stamp,
                &editor.scene_packet().unwrap()
            ));
            editor.balance = Balance::Custom;
            editor.temperature = "6400".into();
            editor.tint = "12".into();
            assert!(!matches_scene(
                &source,
                &packet,
                &source,
                &editor.scene_packet().unwrap()
            ));
            drop(editor);
            fs::write(&path, [1, 2]).unwrap();
            assert!(!matches_scene(
                &source,
                &packet,
                &stamp(&path).unwrap(),
                &packet
            ));
            assert_eq!(fs::read_to_string(sidecar).unwrap(), xmp::template());
        }
    }
}

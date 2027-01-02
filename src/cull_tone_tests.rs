//! Render the real culling toolbar and its paint callback to an offscreen DX12
//! target. Edits go to a private copy. The test never opens a native window.
use super::*;
use egui::{Event, PointerButton};

struct View {
    state: egui_wgpu::RenderState,
    ctx: egui::Context,
    width: u32,
}
const HEIGHT: u32 = 640;

impl View {
    fn frame(&self, app: &mut App, events: Vec<Event>) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(self.width as f32, HEIGHT as f32),
            )),
            max_texture_side: Some(self.state.device.limits().max_texture_dimension_2d as usize),
            events,
            ..Default::default()
        };
        let out = self.ctx.run(input, |ctx| {
            egui::TopBottomPanel::bottom("toolbar")
                .frame(
                    egui::Frame::new()
                        .fill(crate::appearance::palette(ctx).panel)
                        .inner_margin(egui::Margin::symmetric(10, 7)),
                )
                .show(ctx, |ui| app.toolbar(ui));
            egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
        });
        let mut renderer = self.state.renderer.write();
        for (id, delta) in &out.textures_delta.set {
            renderer.update_texture(&self.state.device, &self.state.queue, *id, delta);
        }
        out
    }

    fn pointer(&self, app: &mut App, pos: Pos2, pressed: bool) {
        self.frame(
            app,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    pressed,
                    button: PointerButton::Primary,
                    modifiers: Default::default(),
                },
            ],
        );
    }

    fn click(&self, app: &mut App, label: &str) {
        let pos = text_rect(&self.frame(app, vec![]), label).center();
        self.pointer(app, pos, true);
        self.pointer(app, pos, false);
    }

    fn click_step(&self, app: &mut App, control: &str, label: &str) {
        let out = self.frame(app, vec![]);
        let name = text_rect(&out, control);
        let button = text_rects(&out, label)
            .filter(|r| r.left() > name.right() && (r.center().y - name.center().y).abs() < 5.)
            .min_by(|a, b| a.left().total_cmp(&b.left()))
            .unwrap();
        assert!(button.right() < self.width as f32);
        self.pointer(app, button.center(), true);
        self.pointer(app, button.center(), false);
    }

    fn pixels(&self, app: &mut App, name: &str) -> Vec<u8> {
        let out = self.frame(app, vec![]);
        let top = text_rect(&out, "拾取").top().floor() as usize - 12;
        let jobs = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut renderer = self.state.renderer.write();
        let device = &self.state.device;
        let queue = &self.state.queue;
        let width = self.width;
        let descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, HEIGHT],
            pixels_per_point: 1.,
        };
        let size = wgpu::Extent3d {
            width,
            height: HEIGHT,
            depth_or_array_layers: 1,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.state.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let commands = renderer.update_buffers(device, queue, &mut encoder, &jobs, &descriptor);
        {
            let view = target.create_view(&Default::default());
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations::default(),
                })],
                ..Default::default()
            });
            renderer.render(&mut pass.forget_lifetime(), &jobs, &descriptor);
        }
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(width * HEIGHT * 4),
            mapped_at_creation: false,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        });
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &output,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: None,
                },
            },
            size,
        );
        queue.submit(commands.into_iter().chain([encoder.finish()]));
        let (tx, rx) = std::sync::mpsc::channel();
        output
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |v| tx.send(v).unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        rx.recv().unwrap().unwrap();
        let rgba = output.slice(..).get_mapped_range().to_vec();
        output.unmap();
        if let Some(dir) = std::env::var_os("FASTCULL_TONE_QA_DIR") {
            let dir = PathBuf::from(dir);
            save_png(
                &dir.join(format!("{name}.png")),
                [width as usize, HEIGHT as usize],
                &rgba,
            )
            .unwrap();
            save_png(
                &dir.join(format!("{name}-toolbar.png")),
                [width as usize, HEIGHT as usize - top],
                &rgba[top * width as usize * 4..],
            )
            .unwrap();
        }
        rgba
    }
}

fn text_rects<'a>(out: &'a egui::FullOutput, label: &'a str) -> impl Iterator<Item = Rect> + 'a {
    out.shapes.iter().filter_map(move |s| match &s.shape {
        egui::Shape::Text(t) if t.galley.job.text == label => {
            Some(Rect::from_min_size(t.pos, t.galley.size()))
        }
        _ => None,
    })
}

fn text_rect(out: &egui::FullOutput, label: &str) -> Rect {
    text_rects(out, label)
        .next()
        .unwrap_or_else(|| panic!("missing toolbar control {label}"))
}

#[test]
fn tone_button_rows_keep_every_step_visible_at_different_scales() {
    let ctx = egui::Context::default();
    configure(&ctx);
    let cc = eframe::CreationContext::_new_kittest(ctx.clone());
    let mut app = App::new(&cc, vec![PathBuf::from("photo.ARW")]);
    app.photos[0].loaded = true;
    app.photos[0].exposure_base = Some(0);
    for scale in [1., 1.25, 1.5, 2.] {
        for width in [
            384., 480., 620., 640., 750., 768., 832., 960., 1024., 1280., 1920.,
        ] {
            let frame = |app: &mut App, value| {
                app.photos[0].values.basic.highlights = Some(value);
                app.photos[0].values.basic.shadows = Some(-value);
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 480.))),
                    ..Default::default()
                };
                input
                    .viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(scale);
                ctx.run(input, |ctx| {
                    egui::TopBottomPanel::bottom("toolbar")
                        .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(10, 7)))
                        .show(ctx, |ui| app.toolbar(ui));
                })
            };
            let _ = frame(&mut app, 0);
            let initial = frame(&mut app, 0);
            let out = frame(&mut app, 100);
            assert_eq!(scale, out.pixels_per_point);
            for label in ["−30", "−10", "+10", "+30"] {
                let positions = text_rects(&out, label).collect::<Vec<_>>();
                assert_eq!(positions.len(), 2, "{width} @ {scale} {label}");
                assert_eq!(
                    positions,
                    text_rects(&initial, label).collect::<Vec<_>>(),
                    "{width} @ {scale} {label}"
                );
            }
            let ev = text_rect(&out, "RAW 曝光");
            let high = text_rect(&out, "高光");
            let shadow = text_rect(&out, "阴影");
            assert!(
                (high.center().y - shadow.center().y).abs() < 3.,
                "{width} @ {scale} {high:?} {shadow:?}"
            );
            if width >= 620. {
                assert!(
                    (ev.center().y - shadow.center().y).abs() < 3.,
                    "{width} @ {scale} {ev:?} {shadow:?}"
                );
            }
            let last = text_rect(&out, "-100");
            assert!(
                last.right() <= width && last.left() > shadow.right(),
                "{width} @ {scale} {last:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires DX12, native DLLs and FASTCULL_TONE_TEST_FILE pointing to a RAW"]
fn raw_tone_toolbar_steps_draw_linear_pixels_and_update_only_the_selected_setting() {
    let dir = tempfile::tempdir().unwrap();
    let source = PathBuf::from(std::env::var_os("FASTCULL_TONE_TEST_FILE").unwrap());
    let raw = dir.path().join(source.file_name().unwrap());
    std::fs::copy(source, &raw).unwrap();
    xmp::write(
        &raw,
        &Updates {
            exposure: Some(250_000),
            basic: xmp::BasicAdjustments {
                highlights: Some(0),
                shadows: Some(0),
                contrast: Some(7),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut view = View {
        state: render_state(),
        ctx: egui::Context::default(),
        width: 1280,
    };
    let ctx = &view.ctx;
    configure(ctx);
    let renderer = crate::raw_preview::Preview::new(&view.state);
    let jpeg = dir.path().join("second.jpg");
    std::fs::copy("tests/fixtures/preview-3x2.jpg", &jpeg).unwrap();
    let mut app = App::from_context(ctx, Some(renderer), vec![raw.clone(), jpeg.clone()], None);
    app.settings.disable_cull_raw = true;
    app.request(0, Level::Fit(1024));
    wait_for(&mut app, ctx, |a| {
        a.photos[0].loaded && a.fit.items.contains_key(&0)
    });
    assert!(app.preview_for(0, false, None).is_none());
    view.frame(&mut app, vec![]);
    view.click(&mut app, "+1");
    view.click_step(&mut app, "高光", "−10");
    assert_eq!(xmp::read(&raw).unwrap().basic.highlights, Some(0));
    assert_eq!(xmp::read(&raw).unwrap().exposure, Some(250_000));
    app.settings.disable_cull_raw = false;
    assert!(app.preview_for(0, false, None).is_none());
    wait_for(&mut app, ctx, |a| a.scenes.get(0).is_some());
    let first = Arc::downgrade(&app.scenes.get(0).unwrap().texture);
    let baseline = view.pixels(&mut app, "base");
    view.click(&mut app, "+1");
    assert_eq!(xmp::read(&raw).unwrap().exposure, Some(1_250_000));
    assert_eq!(
        app.preview_for(0, false, None)
            .unwrap()
            .display
            .settings
            .exposure,
        1.25
    );
    let bright = view.pixels(&mut app, "exposure");
    view.click(&mut app, "−1");
    for _ in 0..2 {
        view.click_step(&mut app, "高光", "−30");
    }
    let preview = app.preview_for(0, false, None).unwrap();
    let saved = xmp::read(&raw).unwrap();
    let hi = saved.basic.highlights.unwrap();
    assert_eq!((hi, saved.basic.shadows), (-60, Some(0)));
    assert_eq!(preview.display.settings.basic[1], hi as f32 / 100.);
    let pulled = view.pixels(&mut app, "highlights");
    view.click(&mut app, &format!("{hi:+}"));
    assert_eq!(xmp::read(&raw).unwrap().basic.highlights, Some(0));
    for _ in 0..2 {
        view.click_step(&mut app, "阴影", "+30");
    }
    let saved = xmp::read(&raw).unwrap();
    let lo = saved.basic.shadows.unwrap();
    assert_eq!((lo, saved.basic.highlights), (60, Some(0)));
    assert_eq!(
        (saved.basic.contrast, saved.exposure),
        (Some(7), Some(250_000))
    );
    let lifted = view.pixels(&mut app, "shadows");
    app.update_scenes(ctx);
    assert!(first.ptr_eq(&Arc::downgrade(&app.scenes.get(0).unwrap().texture)));
    // The central region excludes the toolbar, borders and the filmstrip.
    let mut sums = [0i64; 3];
    for y in 100..520 {
        for x in 400..880 {
            let i = (y * 1280 + x) * 4 + 1;
            for (sum, frame) in sums.iter_mut().zip([&bright, &pulled, &lifted]) {
                *sum += i64::from(frame[i]) - i64::from(baseline[i]);
            }
        }
    }
    eprintln!(
        "hi={hi} lo={lo} means={:?}",
        sums.map(|n| n as f64 / (420. * 480.))
    );
    assert!(sums[0] > 0 && sums[1] < 0 && sums[2] > 0);
    // Combine all three edits. Navigating past a standalone JPEG must not
    // carry a tone adjustment over or bake one twice on a cache hit.
    for _ in 0..2 {
        view.click_step(&mut app, "高光", "−30");
    }
    view.click(&mut app, "+1");
    let adjusted = app.preview_for(0, false, None).unwrap().display.settings;
    assert_eq!(adjusted.exposure, 1.25);
    assert_eq!(adjusted.basic[1], hi as f32 / 100.);
    assert_eq!(adjusted.basic[2], lo as f32 / 100.);
    app.go(1);
    app.request(1, Level::Fit(1024));
    wait_for(&mut app, ctx, |a| {
        a.photos[1].loaded && a.fit.items.contains_key(&1)
    });
    assert!(app.preview_for(1, false, None).is_none());
    text_rect(&view.frame(&mut app, vec![]), "JPEG 曝光");
    view.click(&mut app, "+1");
    let jpg = app.preview_for(1, false, None).unwrap();
    assert!(jpg.linear.is_none());
    assert_eq!(jpg.display.settings.exposure, 1.);
    assert_eq!(jpg.display.settings.basic, [0.; 7]);
    app.go(0);
    app.update_scenes(ctx);
    let cached = app.preview_for(0, false, None).unwrap();
    assert!(first.ptr_eq(&Arc::downgrade(cached.linear.as_ref().unwrap())));
    assert_eq!(adjusted, cached.display.settings);
    if app.scenes.get(0).unwrap().full {
        assert_eq!(
            app.preview_for(0, true, None).unwrap().display.settings,
            adjusted
        );
    } else {
        assert!(app.preview_for(0, true, None).is_none());
    }
    for width in [1280, 768, 640, 384] {
        view.width = width;
        view.frame(&mut app, vec![Event::PointerGone]);
        let out = view.frame(&mut app, vec![]);
        view.pixels(&mut app, &format!("inline-{width}"));
        let ev = text_rect(&out, "RAW 曝光");
        let high = text_rect(&out, "高光");
        let shadow = text_rect(&out, "阴影");
        assert!(
            high.right() < shadow.left(),
            "width {width}: {high:?} {shadow:?}"
        );
        assert!((high.center().y - shadow.center().y).abs() < 3.);
        if width >= 640 {
            assert!(
                ev.right() < high.left() && (ev.center().y - shadow.center().y).abs() < 3.,
                "width {width}: {ev:?} {high:?} {shadow:?}"
            );
        } else {
            assert!(ev.bottom() < high.top());
        }
        for (minus, plus, step) in [("−30", "+30", 30), ("−10", "+10", 10)] {
            assert_eq!(text_rects(&out, minus).count(), 2);
            assert_eq!(text_rects(&out, plus).count(), 2);
            view.click_step(&mut app, "高光", minus);
            view.click_step(&mut app, "阴影", plus);
            let pair = xmp::read(&raw).unwrap();
            assert_eq!(pair.basic.highlights, Some(hi - step));
            assert_eq!(pair.basic.shadows, Some(lo + step));
            assert_eq!(pair.exposure, Some(1_250_000));
            view.click_step(&mut app, "高光", plus);
            view.click_step(&mut app, "阴影", minus);
        }
        let restored = xmp::read(&raw).unwrap().basic;
        assert_eq!(
            (restored.highlights, restored.shadows),
            (Some(hi), Some(lo))
        );
    }
    view.click(&mut app, &format!("{lo:+}"));
    let saved = xmp::read(&raw).unwrap();
    assert_eq!(saved.basic.shadows, Some(0));
    assert_eq!(saved.basic.highlights, Some(hi));
    assert_eq!(saved.exposure, Some(1_250_000));

    view.width = 1280;
    if std::env::var_os("FASTCULL_TONE_QA_DIR").is_some() {
        ctx.set_theme(egui::Theme::Light);
        view.frame(&mut app, vec![Event::PointerGone]);
        view.pixels(&mut app, "light");
        ctx.set_theme(egui::Theme::Dark);
    }
    view.frame(&mut app, vec![]);
    for _ in 0..3 {
        view.click_step(&mut app, "高光", "−30");
    }
    assert_eq!(xmp::read(&raw).unwrap().basic.highlights, Some(-100));
    view.click(&mut app, "-100");
    assert_eq!(xmp::read(&raw).unwrap().basic.highlights, Some(0));
    view.click(&mut app, "+1.25");
    assert_eq!(xmp::read(&raw).unwrap().exposure, Some(0));
    for _ in 0..3 {
        view.click(&mut app, "+⅓");
    }
    assert_eq!(xmp::read(&raw).unwrap().exposure, Some(1_000_000));
    app.enter_compare();
    assert_eq!(app.current, 1);
    app.activate_compare(0);
    wait_for(&mut app, ctx, |a| a.scenes.get(0).is_some());
    view.frame(&mut app, vec![]);
    view.click(&mut app, "−1");
    assert_eq!(xmp::read(&raw).unwrap().exposure, Some(0));
    assert_eq!(xmp::read(&jpeg).unwrap().exposure, Some(1_000_000));

    // A concurrent sidecar edit must not be replaced on pointer release.
    let pos = text_rects(&view.frame(&mut app, vec![]), "+30")
        .last()
        .unwrap()
        .center();
    view.pointer(&mut app, pos, true);
    let mut external = Updates::default();
    external.basic.shadows = Some(-35);
    external.exposure = Some(-1_750_000);
    xmp::write(&raw, &external).unwrap();
    view.pointer(&mut app, pos, false);
    assert!(app.error.as_ref().is_some_and(|e| e.contains("未保存")));
    assert_eq!(xmp::read(&raw).unwrap().basic.shadows, Some(-35));
    wait_for(&mut app, ctx, |a| {
        a.photos[0].loaded && a.scenes.get(0).is_some()
    });
    assert_eq!(app.photos[0].exposure_base, Some(-1_750_000));
    assert_eq!(
        app.preview_for(0, false, None)
            .unwrap()
            .display
            .settings
            .basic[2],
        -0.35
    );
}

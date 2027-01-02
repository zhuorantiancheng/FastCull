//! Offscreen Windows integration test. All edits are confined to private copies.
use super::*;
use eframe::{egui_wgpu, wgpu};
use std::time::Duration;

#[path = "cull_tone_tests.rs"]
mod tone;

fn render_state() -> egui_wgpu::RenderState {
    let backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends,
        ..Default::default()
    });
    let available_adapters = instance.enumerate_adapters(backends);
    let adapter = available_adapters
        .iter()
        .find(|a| a.get_info().device_type == wgpu::DeviceType::DiscreteGpu)
        .expect("discrete GPU required")
        .clone();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let target_format = wgpu::TextureFormat::Rgba8Unorm;
    let renderer = Arc::new(egui::epaint::mutex::RwLock::new(egui_wgpu::Renderer::new(
        &device,
        target_format,
        Default::default(),
    )));
    egui_wgpu::RenderState {
        adapter,
        available_adapters,
        device,
        queue,
        target_format,
        renderer,
    }
}

fn preview() -> Arc<crate::raw_preview::Preview> {
    crate::raw_preview::Preview::new(&render_state())
}

fn wait_for(app: &mut App, ctx: &egui::Context, ready: impl Fn(&App) -> bool) {
    let start = Instant::now();
    loop {
        app.receive_metadata();
        app.receive_develop();
        app.receive(ctx);
        app.update_scenes(ctx);
        if ready(app) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timeout at {}: {:?}",
            app.current,
            app.scenes.status(app.current, false)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn step(app: &mut App, ctx: &egui::Context, key: Key, expected: usize) {
    let start = Instant::now();
    let mut input = tests::key_input(&[key]);
    input.max_texture_side = Some(16_384);
    let _ = ctx.run(input, |ctx| app.keyboard(ctx));
    assert_eq!(app.current, expected);
    app.receive(ctx);
    app.update_scenes(ctx);
    eprintln!(
        "navigation index={expected} hit={} lookup_ms={:.4}",
        app.scenes.get(expected).is_some(),
        start.elapsed().as_secs_f64() * 1000.
    );
}

#[test]
#[ignore = "requires DX12, native DLLs and FASTCULL_CULL_TEST_FILES with three small RAWs"]
fn cull_raw_backtrack_reuses_developed_texture() {
    let dir = tempfile::tempdir().unwrap();
    let files = std::env::var_os("FASTCULL_CULL_TEST_FILES").unwrap();
    let paths: Vec<_> = std::env::split_paths(&files)
        .enumerate()
        .map(|(i, source)| {
            let path = dir
                .path()
                .join(i.to_string())
                .with_extension(source.extension().unwrap());
            std::fs::copy(source, &path).unwrap();
            path
        })
        .collect();
    assert_eq!(paths.len(), 3);
    let ctx = egui::Context::default();
    let mut app = App::from_context(&ctx, Some(preview()), paths, None);
    app.settings.disable_cull_raw = false;
    eprintln!(
        "offscreen cache budget {} MiB",
        app.pool.raw_cache_budget(true) >> 20
    );
    let start = Instant::now();
    for i in 0..3 {
        app.request(i, Level::Fit(1024));
    }
    app.request(1, Level::Full);
    wait_for(&mut app, &ctx, |a| a.scenes.get(0).is_some());
    eprintln!("cold_ms={:.4}", start.elapsed().as_secs_f64() * 1000.);
    let first = Arc::downgrade(&app.scenes.get(0).unwrap().texture);
    wait_for(&mut app, &ctx, |a| a.scenes.neighbor_ready(1));
    eprintln!("first neighbor ready after {:?}", start.elapsed());
    wait_for(&mut app, &ctx, |a| a.scenes.neighbor_ready(2));
    assert!(app.scenes.get(2).is_none());
    // The JPEG pool is independent and can evict a fit preview first.
    app.fit.items.remove(&2);
    app.thumbs.items.remove(&2);
    app.full.items.remove(&2);
    app.set_zoom(true);
    step(&mut app, &ctx, Key::ArrowRight, 1);
    assert!(app.scenes.get(1).is_some_and(|s| s.full));
    assert!(!app.photos[1].image_errors.contains_key(&Level::Full));
    assert!(
        !app.full.items.contains_key(&1),
        "avoid uploading a redundant full JPEG on a RAW hit"
    );
    step(&mut app, &ctx, Key::ArrowRight, 2);
    assert!(app.scenes.get(2).is_some());
    let frame = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
    });
    assert!(
        frame
            .shapes
            .iter()
            .any(|s| matches!(s.shape, egui::Shape::Callback(_))),
        "a cached RAW should draw even before its JPEG arrives"
    );
    drop(frame);
    step(&mut app, &ctx, Key::ArrowLeft, 1);
    assert!(app.scenes.get(1).is_some());
    step(&mut app, &ctx, Key::ArrowLeft, 0);
    let scene = app
        .scenes
        .get(0)
        .expect("previous photo should be ready in the same frame");
    assert!(first.ptr_eq(&Arc::downgrade(&scene.texture)));
    app.rating(4);
    assert!(app.error.is_none());
    step(&mut app, &ctx, Key::ArrowRight, 1);
    step(&mut app, &ctx, Key::ArrowLeft, 0);
    assert!(
        app.scenes
            .get(0)
            .is_some_and(|s| first.ptr_eq(&Arc::downgrade(&s.texture))),
        "rating a photo must not discard its developed pixels"
    );
    step(&mut app, &ctx, Key::ArrowRight, 1);
    xmp::write(
        &app.paths[0],
        &Updates {
            exposure: Some(1_000_000),
            ..Default::default()
        },
    )
    .unwrap();
    step(&mut app, &ctx, Key::ArrowLeft, 0);
    assert!(
        app.scenes.get(0).is_none(),
        "external XMP changes must invalidate cached frames"
    );
    wait_for(&mut app, &ctx, |a| a.scenes.get(0).is_some());
    let changed = app.scenes.get(0).unwrap();
    assert_eq!(app.photos[0].exposure_base, Some(1_000_000));
    assert_eq!(changed.display(None, Default::default()).exposure, 1.);
    assert_eq!(
        app.preview_for(0, true, None)
            .unwrap()
            .display
            .settings
            .exposure,
        1.
    );
    assert!(!first.ptr_eq(&Arc::downgrade(&changed.texture)));
    let revised = Arc::downgrade(&changed.texture);
    app.set_zoom(false);
    app.enter_compare();
    app.update_scenes(&ctx);
    assert!(app.scenes.get(0).is_some() && app.scenes.get(1).is_some());
    app.enter_grid();
    app.update_scenes(&ctx);
    assert!(app.scenes.get(0).is_none());
    app.go(0);
    app.grid = false;
    app.update_scenes(&ctx);
    assert!(revised.ptr_eq(&Arc::downgrade(&app.scenes.get(0).unwrap().texture)));
    app.settings.disable_cull_raw = true;
    app.update_scenes(&ctx);
    assert!(
        revised.upgrade().is_none(),
        "disabling RAW should release cached pixels"
    );
    app.visible = vec![0, 2];
    app.settings.disable_cull_raw = false;
    step(&mut app, &ctx, Key::ArrowRight, 2);
    app.request(2, Level::Fit(1024));
    wait_for(&mut app, &ctx, |a| a.scenes.neighbor_ready(0));
    assert!(
        !app.scenes.neighbor_ready(1),
        "do not prefetch a filtered photo"
    );
    let raw = std::fs::OpenOptions::new()
        .write(true)
        .open(&app.paths[0])
        .unwrap();
    raw.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000))
        .unwrap();
    drop(raw);
    step(&mut app, &ctx, Key::ArrowLeft, 0);
    assert!(
        app.scenes.get(0).is_none(),
        "changed original must not be reused"
    );
}

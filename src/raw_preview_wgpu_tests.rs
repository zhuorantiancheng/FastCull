use super::*;
use crate::raw_preview::{HsvLookup, evaluate_scene};

#[test]
fn panorama_extent_keeps_all_pixels_and_rejects_overflow() {
    use crate::raw_preview::texture_extent;
    for size in [[17589, 5633], [5633, 17589], [16385, 1], [1, 16385]] {
        let [w, h] = texture_extent(size, 16384).unwrap();
        assert!(w <= 16384 && h <= 16384);
        assert!((h - 1) * w < size[0] * size[1] && w * h >= size[0] * size[1]);
    }
    assert_eq!(texture_extent([128, 64], 128), Some([128, 64]));
    for size in [[0, 1], [1, 0], [usize::MAX, 2], [60000, 60000], [257, 64]] {
        assert_eq!(texture_extent(size, 128), None);
    }
}

#[test]
fn resident_crops_validate_the_actual_two_dimensional_sample_shape() {
    let limits = wgpu::Limits::default();
    for size in [[7, 11], [127, 127], [1, 1600], [1600, 1], [6192, 4128]] {
        let pixels = vec![[0.18, 0.18, 0.18, 1.]; size[0].min(128) * size[1].min(128)];
        assert!(
            validate_resident(size, &pixels, &Recipe::default(), &limits).is_ok(),
            "crop {size:?}"
        );
        assert!(
            validate_resident(
                size,
                &pixels[..pixels.len() - 1],
                &Recipe::default(),
                &limits
            )
            .is_err()
        );
    }
    assert!(validate_resident([0, 1], &[], &Recipe::default(), &limits).is_err());
    assert!(
        validate_resident(
            [limits.max_texture_dimension_2d as usize + 1, 1],
            &[[0.; 4]],
            &Recipe::default(),
            &limits
        )
        .is_err()
    );
}

#[test]
fn invalid_float_frames_are_rejected_before_gpu_upload() {
    let limits = wgpu::Limits::default();
    let pixels = [[0.18, 0.18, 0.18, 1.]];
    let mut recipe = Recipe::default();
    assert!(validate_image([1, 1], &pixels, &recipe, &limits).is_ok());
    assert!(validate_image([2, 1], &pixels, &recipe, &limits).is_err());
    assert!(validate_image([1, 1], &[[f32::NAN; 4]], &recipe, &limits).is_err());
    recipe.curve = vec![0.];
    assert!(validate_image([1, 1], &pixels, &recipe, &limits).is_err());
    recipe = Recipe::default();
    recipe.look = Some(HsvLookup {
        dims: [2, 2, 2],
        data: vec![[0., 1., 1.]],
        encoding: 0,
    });
    assert!(validate_image([1, 1], &pixels, &recipe, &limits).is_err());
    recipe.look = None;
    recipe.baseline_exposure = f32::INFINITY;
    assert!(validate_image([1, 1], &pixels, &recipe, &limits).is_err());
    recipe = Recipe::default();
    recipe.hue_sat = Some(fastcull::dcp::HsvMap {
        dims: [0, 2, 1],
        data: vec![],
        encoding: fastcull::dcp::Encoding::Linear,
    });
    assert!(validate_image([1, 1], &pixels, &recipe, &limits).is_err());
}

fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipelines: &Pipelines,
    image: &GpuImage,
    params: Parameters,
    scene: bool,
) -> Vec<u8> {
    let extent = wgpu::Extent3d {
        width: 64,
        height: 1,
        depth_or_array_layers: 1,
    };
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("DirectX regression output"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: if pipelines.srgb_target {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        },
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let draw = Draw::new(device, pipelines, image, params);
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let view = output.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(if scene {
            &pipelines.scene
        } else {
            &pipelines.jpeg
        });
        pass.set_bind_group(0, &draw.bindings, &[]);
        pass.draw(0..6, 0..1);
    }
    encoder.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: None,
            },
        },
        extent,
    );
    queue.submit([encoder.finish()]);
    let (send, recv) = std::sync::mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |r| send.send(r).unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    recv.recv().unwrap().unwrap();
    let result = readback.slice(..).get_mapped_range().to_vec();
    readback.unmap();
    result
}

#[test]
#[ignore = "requires a real native GPU adapter; run explicitly for graphics acceptance"]
fn native_gpu_pixels_match_cpu_scene_and_jpeg_reference() {
    let backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::DX12
    };
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends,
        ..Default::default()
    });
    let adapter = instance
        .enumerate_adapters(backends)
        .into_iter()
        .min_by_key(|a| u8::from(a.get_info().vendor != 0x10de))
        .expect("native GPU adapter");
    println!("GPU acceptance: {:?}", adapter.get_info());
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipelines = Pipelines::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let error = pollster::block_on(device.pop_error_scope());
    assert!(error.is_none(), "shader/pipeline validation: {error:?}");
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64., 1.));
    let uvs = [
        egui::pos2(0., 0.),
        egui::pos2(1., 0.),
        egui::pos2(1., 1.),
        egui::pos2(0., 1.),
    ];
    let samples: Vec<[f32; 4]> = (0..64)
        .map(|i| {
            if i == 0 {
                [0., 0., 0., 1.]
            } else if i == 1 {
                [0.18, 0.18, 0.18, 1.]
            } else if i == 2 {
                [4., 2., 1.1, 1.]
            } else if i == 3 {
                [-0.1, 0.5, 0.2, 1.]
            } else if i == 4 {
                [-0.1, -0.2, -0.3, 1.]
            } else {
                [
                    (i % 13) as f32 / 12.,
                    (i % 17) as f32 / 16.,
                    (i % 23) as f32 / 22.,
                    1.,
                ]
            }
        })
        .collect();
    // The auto-developed loupe has to remove noise in smooth patches without
    // softening an in-focus transition. Exercise the real display shader.
    let chart: Vec<_> = (0..64)
        .map(|i| {
            let v = match i {
                0..=27 => 0.18 + ((i * 37 % 13) as f32 - 6.) * 0.003,
                28..=30 => 0.18,
                31 => 0.24,
                32 => 0.38,
                _ => 0.44,
            };
            [v, v, v, 1.]
        })
        .collect();
    let recipe = Recipe::default();
    // Two highlights that clip to the same display white must separate
    // again with negative EV. This is impossible on a clipped JPEG.
    let ramp: Vec<_> = (0..64)
        .map(|i| {
            let v = [0.018, 0.7, 1.2, 1.8][i / 16];
            [v, v, v, 1.]
        })
        .collect();
    let ramp = upload_image(&device, &queue, [64, 1], &ramp, &recipe).unwrap();
    let tones = |exposure, high, shadow| {
        let s = Settings {
            exposure,
            basic: [0., high, shadow, 0., 0., 0., 0.],
            cull: [0., 0., 0., 0.004],
            ..Default::default()
        };
        let params = parameters(rect, rect, uvs, s, &recipe, true, false);
        let row = render(&device, &queue, &pipelines, &ramp, params, true);
        [8, 24, 40, 56].map(|i| i32::from(row[i * 4 + 1]))
    };
    let base = tones(0., 0., 0.);
    let darker = tones(-1., 0., 0.);
    let high = tones(0., -1., 0.);
    let shadow = tones(0., 0., 1.);
    println!(
        "linear ramp: base={base:?} EV-1={darker:?} highlights-100={high:?} shadows+100={shadow:?}"
    );
    assert!(base[2] >= 254 && base[3] >= 254 && darker[3] - darker[2] > 20);
    assert!(darker[0] < base[0] && darker[1] < base[1]);
    assert!(base[1] - high[1] > 20 && (base[0] - high[0]).abs() <= 2);
    assert!(shadow[0] - base[0] > 10 && (shadow[1] - base[1]).abs() <= 6);
    let chart = upload_image(&device, &queue, [64, 1], &chart, &recipe).unwrap();
    let draw = |cull| {
        let s = Settings {
            cull,
            ..Default::default()
        };
        let params = parameters(rect, rect, uvs, s, &recipe, true, false);
        render(&device, &queue, &pipelines, &chart, params, true)
            .chunks_exact(4)
            .map(|px| px[1] as f32)
            .collect::<Vec<_>>()
    };
    let original = draw([0.; 4]);
    let developed = draw([0., 0., 0., 0.016]);
    let rms = |row: &[f32]| {
        let flat = &row[2..26];
        let mean = flat.iter().sum::<f32>() / flat.len() as f32;
        (flat.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / flat.len() as f32).sqrt()
    };
    assert!(
        rms(&developed) < rms(&original) * 0.7,
        "flat patch noise unchanged"
    );
    assert!(
        developed[32] - developed[31] > original[32] - original[31],
        "edge lost"
    );
    // A 4:1 reduction of a repeating two-light/two-dark pattern must have
    // the same mean at every phase, including after a mirrored crop.
    let bars: Vec<_> = (0..256 * 4)
        .map(|i| {
            let v = if (i + 1) % 4 < 2 { 0.1 } else { 0.3 };
            [v, v, v, 1.]
        })
        .collect();
    let bars = upload_image(&device, &queue, [256, 4], &bars, &recipe).unwrap();
    let cull = Settings {
        cull: [0., 0., 0., 0.004],
        ..Default::default()
    };
    let expected = evaluate_scene([0.2; 3], cull, &recipe)[1] * 255.;
    for phase in 0..4 {
        let uv = uvs.map(|p| egui::pos2(1. - p.x + phase as f32 / 256., p.y));
        let fitted = render(
            &device,
            &queue,
            &pipelines,
            &bars,
            parameters(rect, rect, uv, cull, &recipe, true, false),
            true,
        );
        assert!(
            fitted
                .chunks_exact(4)
                .skip(2)
                .take(60)
                .all(|p| (p[1] as f32 - expected).abs() < 2.),
            "fit aliased the source pattern at phase {phase}, expected {expected}, row {:?}",
            fitted.chunks_exact(4).map(|px| px[1]).collect::<Vec<_>>()
        );
    }
    let mut cases = 0;
    for encoding in 0..7 {
        let mut recipe = Recipe::default();
        if encoding < 2 {
            recipe.baseline_exposure = 0.3;
            recipe.curve = vec![0., 0.14, 0.45, 0.8, 1.];
            recipe.look = Some(HsvLookup {
                dims: [3, 2, 2],
                encoding,
                data: (0..12)
                    .map(|i| {
                        [
                            (i % 3) as f32 * 2. - 2.,
                            0.85 + i as f32 * 0.01,
                            0.95 + i as f32 * 0.01,
                        ]
                    })
                    .collect(),
            });
        }
        if encoding == 3 || encoding >= 4 {
            recipe.look = Some(HsvLookup {
                dims: [1, 2, 1],
                data: vec![[0., 1., 1.], [8., 0.8, 1.1]],
                encoding: 0,
            });
            recipe.extra_look = Some(HsvLookup {
                dims: [1, 2, 2],
                data: vec![
                    [0., 1., 1.],
                    [-15., 1.2, 0.9],
                    [0., 1., 1.],
                    [20., 0.85, 1.15],
                ],
                encoding: 1,
            });
        }
        if encoding >= 4 {
            let nv = if encoding == 4 { 1 } else { 2 };
            recipe.hue_sat = Some(
                fastcull::dcp::HsvMap::new(
                    [3, 3, nv],
                    (0..9 * nv)
                        .map(|i| {
                            [
                                (i % 7) as f32 * 5. - 15.,
                                0.7 + (i % 5) as f32 * 0.1,
                                if i % 3 == 0 {
                                    1.
                                } else {
                                    0.9 + (i % 4) as f32 * 0.08
                                },
                            ]
                        })
                        .collect(),
                    if encoding == 6 {
                        fastcull::dcp::Encoding::Srgb
                    } else {
                        fastcull::dcp::Encoding::Linear
                    },
                )
                .unwrap(),
            );
        }
        let image = upload_image(&device, &queue, [64, 1], &samples, &recipe).unwrap();
        let mut settings = vec![
            Settings::default(),
            Settings {
                exposure: -2.,
                ..Default::default()
            },
            Settings {
                exposure: 1.,
                wb: [1.1, 0.95, 0.8],
                ..Default::default()
            },
        ];
        for control in 0..7 {
            for value in [-1., 0.8] {
                let mut s = Settings::default();
                s.basic[control] = value;
                settings.push(s);
            }
        }
        settings.push(Settings {
            basic: [0.2, -0.35, 0.25, 0.15, -0.1, 1., -1.],
            ..Default::default()
        });
        settings.push(Settings {
            basic: [0., 0., 0., 0., 0., 1., 1.],
            ..Default::default()
        });
        for exposure in [0.5, 1., 2., 3., 5.] {
            for (highlights, whites) in [(0., 0.), (-0.7, -0.3), (0.5, 1.)] {
                settings.push(Settings {
                    exposure,
                    basic: [0., highlights, 0., whites, 0., 0., 0.],
                    ..Default::default()
                });
            }
        }
        for s in settings {
            let params = parameters(rect, rect, uvs, s, &recipe, true, false);
            let result = render(&device, &queue, &pipelines, &image, params, true);
            for (i, pixel) in result.chunks_exact(4).enumerate() {
                let expected =
                    evaluate_scene([samples[i][0], samples[i][1], samples[i][2]], s, &recipe);
                for c in 0..3 {
                    assert!(
                        (pixel[c] as f32 - expected[c] * 255.).abs() <= 1.1,
                        "scene case={cases} sample={i} channel={c} actual={} expected={} settings={s:?}",
                        pixel[c],
                        expected[c] * 255.
                    );
                }
            }
            cases += 1;
        }
    }
    // A nonlinear HueSatMap must precede bilinear resampling. Compare actual
    // fractional/mirrored samples with a separately CPU-baked source texture.
    let deferred = Recipe {
        hue_sat: Some(
            fastcull::dcp::HsvMap::new(
                [1, 2, 1],
                vec![[0., 1., 1.], [115., 0.65, 1.25]],
                fastcull::dcp::Encoding::Linear,
            )
            .unwrap(),
        ),
        ..Default::default()
    };
    let raw: Vec<[f32; 4]> = (0..64)
        .map(|i| {
            if i % 2 == 0 {
                [0.8, 0.05, 0.02, 1.]
            } else {
                [0.02, 0.15, 0.7, 1.]
            }
        })
        .collect();
    let baked: Vec<[f32; 4]> = raw
        .iter()
        .map(|p| {
            let q = deferred.hue_sat.as_ref().unwrap().apply([p[0], p[1], p[2]]);
            [q[0], q[1], q[2], 1.]
        })
        .collect();
    let a = upload_image(&device, &queue, [64, 1], &raw, &deferred).unwrap();
    let plain = Recipe::default();
    let b = upload_image(&device, &queue, [64, 1], &baked, &plain).unwrap();
    for (left, right) in [(0.25 / 64., 1. - 0.25 / 64.), (1. - 0.25 / 64., 0.25 / 64.)] {
        let uv = [
            egui::pos2(left, 0.),
            egui::pos2(right, 0.),
            egui::pos2(right, 1.),
            egui::pos2(left, 1.),
        ];
        let got = render(
            &device,
            &queue,
            &pipelines,
            &a,
            parameters(rect, rect, uv, Settings::default(), &deferred, true, false),
            true,
        );
        let reference = render(
            &device,
            &queue,
            &pipelines,
            &b,
            parameters(rect, rect, uv, Settings::default(), &plain, true, false),
            true,
        );
        assert!(
            got.iter().zip(reference).all(|(a, b)| a.abs_diff(b) <= 1),
            "HueSatMap was moved after resampling"
        );
    }
    let jpeg: Vec<[f32; 4]> = (0..64)
        .map(|i| [i as f32 / 63., (63 - i) as f32 / 63., 0.18, 1.])
        .collect();
    let recipe = Recipe::default();
    let image = upload_image(&device, &queue, [64, 1], &jpeg, &recipe).unwrap();
    // Use a small, non-integral number of packed rows with conspicuous
    // padding. Both sampling paths must interpolate over logical neighbors.
    let mut padded = jpeg.clone();
    padded.resize(70, [1., 0., 1., 1.]);
    let packed = upload_image(&device, &queue, [10, 7], &padded, &recipe).unwrap();
    let target_format = wgpu::TextureFormat::Rgba8Unorm;
    let renderer = egui_wgpu::Renderer::new(&device, target_format, Default::default());
    let preview = Preview::new(&egui_wgpu::RenderState {
        adapter: adapter.clone(),
        available_adapters: vec![adapter],
        device: device.clone(),
        queue: queue.clone(),
        target_format,
        renderer: Arc::new(egui::epaint::mutex::RwLock::new(renderer)),
    });
    let grid = preview.measure_texture(&image.texture, [64, 1]).unwrap();
    let unpacked = preview.measure_texture(&packed.texture, [64, 1]).unwrap();
    assert_eq!(grid.len(), 768 * 512);
    assert!(grid[0][0] > grid[767][0]);
    assert!(grid == unpacked, "registration sampled packed row padding");
    for (scene, settings) in [
        (false, Settings::default()),
        (true, Settings::default()),
        (true, cull),
    ] {
        for coords in [uvs, uvs.map(|p| egui::pos2(0.91 - p.x * 0.77, p.y))] {
            let mut params = parameters(rect, rect, coords, settings, &recipe, scene, false);
            let expected = render(&device, &queue, &pipelines, &image, params, scene);
            params[10] = [64., 1., 0., 0.];
            assert_eq!(
                render(&device, &queue, &pipelines, &packed, params, scene),
                expected
            );
        }
    }
    for exposure in [-2., -1. / 3., 0., 1. / 3., 1., 2.] {
        let s = Settings {
            exposure,
            ..Default::default()
        };
        let result = render(
            &device,
            &queue,
            &pipelines,
            &image,
            parameters(rect, rect, uvs, s, &recipe, false, false),
            false,
        );
        for (i, pixel) in result.chunks_exact(4).enumerate() {
            for (c, value) in pixel.iter().take(3).enumerate() {
                let expected = crate::raw_preview::encode(
                    (crate::raw_preview::decode(jpeg[i][c]) * 2f32.powf(exposure)).clamp(0., 1.),
                );
                assert!(
                    (*value as f32 - expected * 255.).abs() <= 1.1,
                    "JPEG exposure={exposure} sample={i}"
                );
            }
        }
        cases += 1;
    }
    // Reversed UVs use the same binding/uniform path as rotated/cropped canvases.
    let reverse = [uvs[1], uvs[0], uvs[3], uvs[2]];
    let result = render(
        &device,
        &queue,
        &pipelines,
        &image,
        parameters(
            rect,
            rect,
            reverse,
            Settings::default(),
            &recipe,
            false,
            false,
        ),
        false,
    );
    for (i, pixel) in result.chunks_exact(4).enumerate() {
        for (c, value) in pixel.iter().take(3).enumerate() {
            assert!(
                (*value as f32 - jpeg[63 - i][c] * 255.).abs() <= 1.1,
                "mirrored UVs sample={i}"
            );
        }
    }
    let error = pollster::block_on(device.pop_error_scope());
    assert!(error.is_none(), "{error:?}");
    // Metal can expose an sRGB render target. The shader must compensate for
    // hardware encoding so the result stays identical to an Unorm drawable.
    let srgb = Pipelines::new(&device, wgpu::TextureFormat::Rgba8UnormSrgb);
    // A shallow, edited gray ramp spans less than one 8-bit code. The
    // spatial mean must still resolve sub-code steps, without colored noise
    // or temporal flicker. Test the final quantizer on both target types.
    for pipeline in [&pipelines, &srgb] {
        let settings = Settings {
            exposure: 1.,
            ..Default::default()
        };
        let params = parameters(
            rect,
            rect,
            uvs,
            settings,
            &recipe,
            true,
            pipeline.srgb_target,
        );
        let mut previous = 0.;
        for step in 1..=3 {
            let target = 112. + step as f32 * 0.25;
            let v = crate::raw_preview::decode(target / 255.) / 2.;
            let patch =
                upload_image(&device, &queue, [64, 1], &[[v, v, v, 1.]; 64], &recipe).unwrap();
            let pixels = render(&device, &queue, pipeline, &patch, params, true);
            assert_eq!(
                pixels,
                render(&device, &queue, pipeline, &patch, params, true)
            );
            let mean = pixels
                .chunks_exact(4)
                .map(|p| {
                    assert!(
                        p[0] == p[1] && p[1] == p[2] && p[3] == 255 && (112..=113).contains(&p[0])
                    );
                    p[0] as f32
                })
                .sum::<f32>()
                / 64.;
            println!(
                "sub-code gradient: sRGB={} target={target} mean={mean}",
                pipeline.srgb_target
            );
            assert!(
                (mean - target).abs() < 0.12 && mean > previous,
                "banded gray ramp {mean} vs {target}"
            );
            previous = mean;
        }
    }
    let result = render(
        &device,
        &queue,
        &srgb,
        &image,
        parameters(rect, rect, uvs, Settings::default(), &recipe, false, true),
        false,
    );
    for (i, pixel) in result.chunks_exact(4).enumerate() {
        for (c, value) in pixel.iter().take(3).enumerate() {
            assert!(
                (*value as f32 - jpeg[i][c] * 255.).abs() <= 1.1,
                "sRGB target double-encoding sample={i}"
            );
        }
    }
    println!(
        "Native GPU acceptance passed: {cases} color cases * 64 pixels plus mirrored UVs; <=1.1 code-value error"
    );
}

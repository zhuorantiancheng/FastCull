//! Bounded GPU AHD execution; LibRaw supplies black/WB-corrected Bayer pixels.
use super::*;
pub struct Bayer<'a> {
    pub image: &'a [[u16; 4]],
    pub width: usize,
    pub height: usize,
    pub filters: u32,
    pub xyz: [[f32; 4]; 3],
    pub cube_root: &'a [f32],
}
/// Unrotated camera values, before noise reduction. Each buffer contains
/// whole rows, with no padding. Kept only until the scene pass completes.
pub(crate) struct CameraStripes {
    pub(super) buffers: Vec<wgpu::Buffer>,
    pub(super) device: wgpu::Device,
    pub(crate) size: [usize; 2],
    pub(crate) factor: f32,
}

pub(crate) fn camera_stripes(
    b: &Bayer<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<CameraStripes>> {
    if !(4_000_000..=60_000_000).contains(&b.image.len())
        || std::env::var("FASTCULL_RAW_RESIDENT").is_ok_and(|v| v == "0")
        || std::env::var("FASTCULL_RAW_COMPUTE").is_ok_and(|v| v == "cpu")
        || std::env::var("FASTCULL_RAW_DEMOSAIC").is_ok_and(|v| v == "cpu")
    {
        return Ok(None);
    }
    let Some(ctx) = editor_context() else {
        return Ok(None);
    };
    let limit = ctx.device.limits().max_texture_dimension_2d as usize;
    if b.width.max(b.height) > limit || b.width.min(b.height) < 16 {
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let mut buffers = Vec::new();
    ctx.run_demosaic(b, cancelled, Some(&mut buffers))?;
    log::info!(
        "RAW GPU camera {}x{} filters={} ms={:.3} full_readback_bytes=0",
        b.width,
        b.height,
        b.filters,
        started.elapsed().as_secs_f64() * 1000.
    );
    Ok(Some(CameraStripes {
        buffers,
        device: ctx.device.clone(),
        size: [b.width, b.height],
        factor: 1.,
    }))
}
pub(super) struct Pipelines {
    layout: wgpu::BindGroupLayout,
    stages: [wgpu::ComputePipeline; 4],
}

struct PendingStripe {
    pixels: std::ops::Range<usize>,
    buffer: wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    ready: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

impl PendingStripe {
    fn collect(self, device: &wgpu::Device, result: &mut [[u16; 4]]) -> Result<()> {
        device.poll(wgpu::PollType::Wait {
            submission_index: Some(self.submission),
            timeout: Some(Duration::from_secs(10)),
        })?;
        self.ready.recv_timeout(Duration::from_secs(1))??;
        let bytes = (self.pixels.len() * 8) as u64;
        {
            let mapped = self.buffer.slice(..bytes).get_mapped_range();
            result[self.pixels].copy_from_slice(bytemuck::cast_slice(&mapped));
        }
        self.buffer.unmap();
        Ok(())
    }
}
impl Context {
    pub(super) fn prewarm_demosaic(&self) -> Result<()> {
        let _gate = self.gate.lock().unwrap();
        let started = std::time::Instant::now();
        let _ = self.ahd_pipelines()?;
        log::info!(
            "RAW AHD prewarm_ms={:.3}",
            started.elapsed().as_secs_f64() * 1000.
        );
        Ok(())
    }
    fn ahd_pipelines(&self) -> Result<&Pipelines> {
        self.ahd
            .get_or_init(|| self.create_ahd().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.clone()))
    }
    fn create_ahd(&self) -> Result<Pipelines> {
        let d = &self.device;
        d.push_error_scope(wgpu::ErrorFilter::Validation);
        d.push_error_scope(wgpu::ErrorFilter::Internal);
        let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("RAW GPU AHD"),
            source: wgpu::ShaderSource::Wgsl(include_str!("raw_ahd.wgsl").into()),
        });
        let entries: Vec<_> = (0..5)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: if binding == 4 {
                        wgpu::BufferBindingType::Uniform
                    } else {
                        wgpu::BufferBindingType::Storage {
                            read_only: binding == 0 || binding == 3,
                        }
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("RAW AHD layout"),
            entries: &entries,
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("RAW AHD pipelines"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let stages = ["ahd_green", "ahd_rgb_lab", "ahd_homogeneity", "ahd_combine"].map(|entry| {
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        });
        let internal = pollster::block_on(d.pop_error_scope());
        let validation = pollster::block_on(d.pop_error_scope());
        if let Some(e) = internal.or(validation) {
            anyhow::bail!("GPU AHD shader: {e}");
        }
        Ok(Pipelines { layout, stages })
    }
    pub fn demosaic(
        &self,
        b: &Bayer<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<[u16; 4]>> {
        self.run_demosaic(b, cancelled, None)
    }
    fn run_demosaic(
        &self,
        b: &Bayer<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
        resident: Option<&mut Vec<wgpu::Buffer>>,
    ) -> Result<Vec<[u16; 4]>> {
        ensure!(
            b.width >= 16
                && b.height >= 16
                && b.width.checked_mul(b.height) == Some(b.image.len())
                && b.image.len() <= 160_000_000,
            "invalid Bayer dimensions"
        );
        ensure!(
            (b.filters == 0 && resident.is_some())
                || b.cube_root.len() == 65536
                    && b.xyz
                        .iter()
                        .flatten()
                        .chain(b.cube_root)
                        .all(|v| v.is_finite()),
            "invalid AHD colour data"
        );
        ensure!(!cancelled(), "已取消 GPU 去马赛克");
        let _gate = self.gate.lock().unwrap();
        let p = if b.filters == 0 {
            None
        } else {
            Some(self.ahd_pipelines()?)
        };
        let d = &self.device;
        d.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        d.push_error_scope(wgpu::ErrorFilter::Validation);
        d.push_error_scope(wgpu::ErrorFilter::Internal);
        let result = if let Some(p) = p {
            self.ahd_stripes(b, cancelled, p, resident)
        } else {
            let buffers = resident.context("missing linear DNG destination");
            buffers.and_then(|buffers| {
                for rows in b.image.chunks(384 * b.width) {
                    ensure!(!cancelled(), "已取消线性 DNG 上传");
                    crate::raw_trace::add_h2d(std::mem::size_of_val(rows) as u64);
                    buffers.push(d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("linear DNG camera stripe"),
                        contents: bytemuck::cast_slice(rows),
                        usage: wgpu::BufferUsages::COPY_SRC,
                    }));
                }
                Ok(Vec::new())
            })
        };
        let internal = pollster::block_on(d.pop_error_scope());
        let validation = pollster::block_on(d.pop_error_scope());
        let allocation = pollster::block_on(d.pop_error_scope());
        ensure!(
            internal.is_none() && validation.is_none() && allocation.is_none(),
            "GPU AHD device: {internal:?} {validation:?} {allocation:?}"
        );
        result
    }
    fn ahd_stripes(
        &self,
        b: &Bayer<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
        p: &Pipelines,
        mut resident: Option<&mut Vec<wgpu::Buffer>>,
    ) -> Result<Vec<[u16; 4]>> {
        let d = &self.device;
        let limits = d.limits();
        let max = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            .min(128 * 1024 * 1024);
        let rows = max / (b.width * 64);
        ensure!(rows > 10, "Bayer row exceeds GPU buffer limit");
        let stripe = (rows - 10).min(384);
        ensure!(
            b.width.div_ceil(16) <= limits.max_compute_workgroups_per_dimension as usize,
            "Bayer dispatch exceeds GPU limits"
        );
        let table = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("AHD cube root table"),
            contents: bytemuck::cast_slice(b.cube_root),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let mut result = if resident.is_some() {
            Vec::new()
        } else {
            vec![[0u16; 4]; b.image.len()]
        };
        // Submissions are ordered on the same queue. Each stage writes all
        // the values consumed within the next stage's shrinking halo.
        // Only the two CPU mappings need independent storage.
        let alloc = |label, size, usage| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let scratch = alloc(
            "AHD scratch",
            (b.width * b.height.min(stripe + 10) * 64) as u64,
            wgpu::BufferUsages::STORAGE,
        );
        let bytes = (b.width * b.height.min(stripe) * 8) as u64;
        let reusable = resident.is_none().then(|| {
            alloc(
                "AHD output",
                bytes,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            )
        });
        let mappings = if resident.is_some() {
            0
        } else {
            b.height.div_ceil(stripe).min(2)
        };
        let readbacks: Vec<_> = (0..mappings)
            .map(|_| {
                alloc(
                    "AHD readback",
                    bytes,
                    wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                )
            })
            .collect();
        let mut pending = None;
        for (index, first) in (0..b.height).step_by(stripe).enumerate() {
            ensure!(!cancelled(), "已取消 GPU 去马赛克");
            let last = (first + stripe).min(b.height);
            let start = first.saturating_sub(5);
            let end = (last + 5).min(b.height);
            let input = &b.image[start * b.width..end * b.width];
            let count = (last - first) * b.width;
            crate::raw_trace::add_h2d(std::mem::size_of_val(input) as u64);
            let source = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("AHD Bayer stripe"),
                contents: bytemuck::cast_slice(input),
                usage: wgpu::BufferUsages::STORAGE,
            });
            let output = reusable.clone().unwrap_or_else(|| {
                alloc(
                    "resident AHD output",
                    (count * 8) as u64,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                )
            });
            let mut params = vec![
                b.width as u32,
                b.height as u32,
                (end - start) as u32,
                start as u32,
                (first - start) as u32,
                (last - first) as u32,
                b.filters,
                0,
            ];
            params.extend(b.xyz.iter().flatten().map(|v| v.to_bits()));
            let uniform = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("AHD parameters"),
                contents: bytemuck::cast_slice(&params),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let entries: Vec<_> = [&source, &scratch, &output, &table, &uniform]
                .iter()
                .enumerate()
                .map(|(binding, v)| wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: v.as_entire_binding(),
                })
                .collect();
            let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("AHD stripe"),
                layout: &p.layout,
                entries: &entries,
            });
            let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            for (i, pipeline) in p.stages.iter().enumerate() {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &group, &[]);
                let h = if i == 3 { last - first } else { end - start };
                pass.dispatch_workgroups((b.width as u32).div_ceil(16), (h as u32).div_ceil(8), 1);
            }
            let len = (count * 8) as u64;
            if let Some(buffers) = resident.as_deref_mut() {
                // Keep the completed stripe; the scene consumes it on this queue.
                let submission = self.queue.submit([encoder.finish()]);
                buffers.push(output);
                if last == b.height || index % 4 == 3 {
                    d.poll(wgpu::PollType::Wait {
                        submission_index: Some(submission),
                        timeout: Some(Duration::from_secs(10)),
                    })?;
                }
                continue;
            }
            let readback = &readbacks[index % readbacks.len()];
            crate::raw_trace::add_d2h(len);
            encoder.copy_buffer_to_buffer(&output, 0, readback, 0, len);
            let submission = self.queue.submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            readback
                .slice(..len)
                .map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx.send(r);
                });
            // Submit N+1 before copying N. No partial image is ever committed.
            if let Some(previous) = pending.replace(PendingStripe {
                pixels: first * b.width..last * b.width,
                buffer: readback.clone(),
                submission,
                ready: rx,
            }) {
                previous.collect(d, &mut result)?;
            }
        }
        if let Some(last) = pending {
            last.collect(d, &mut result)?;
        }
        ensure!(!cancelled(), "已取消 GPU 去马赛克");
        Ok(result)
    }
}
pub fn try_demosaic(
    b: Bayer<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<[u16; 4]>>> {
    if std::env::var("FASTCULL_RAW_COMPUTE").is_ok_and(|v| v == "cpu")
        || std::env::var("FASTCULL_RAW_DEMOSAIC").is_ok_and(|v| v == "cpu")
    {
        return Ok(None);
    }
    let Some(context) = editor_context() else {
        return Ok(None);
    };
    let start = std::time::Instant::now();
    match context.demosaic(&b, cancelled) {
        Ok(result) => {
            log::info!(
                "RAW GPU AHD {}x{} ms={:.3}",
                b.width,
                b.height,
                start.elapsed().as_secs_f64() * 1000.
            );
            Ok(Some(result))
        }
        Err(error) => {
            ensure!(!cancelled(), "已取消 GPU 去马赛克");
            log::warn!("GPU AHD unavailable; using CPU: {error:#}");
            Ok(None)
        }
    }
}

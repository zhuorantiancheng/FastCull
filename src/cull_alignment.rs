//! Estimate the mapping from the camera preview to unrotated sensor pixels.
//! All measurements are made on small luminance images in normalized coordinates.
use eframe::egui::Vec2;
use fastcull::crop::Crop;

const W: usize = 768;
const H: usize = 512;

pub(super) fn measure(
    reference: Option<(f32, Vec<f32>)>,
    size: Vec2,
    crop: Option<Crop>,
    samples: &[[f32; 2]],
) -> [f32; 4] {
    if samples.len() != W * H {
        return [0.; 4];
    }
    // Robust scale of the Laplacian in square-root light. Ignore near-black
    // and clipped highlights. Use a lower quantile to discount real texture.
    let mut residuals: Vec<_> = samples
        .iter()
        .filter_map(|&[y, d]| ((0.04..0.96).contains(&y) && d.is_finite()).then_some(d))
        .collect();
    let sigma = if residuals.len() >= 1024 {
        let rank = residuals.len() / 3;
        (*residuals.select_nth_unstable_by(rank, f32::total_cmp).1 * 2.1).clamp(0.0008, 0.045)
    } else {
        0.003
    };
    let aspect = size.x / size.y;
    let [a, b, c] = reference
        .and_then(|(ratio, guide)| {
            if guide.len() != W * H {
                return None;
            }
            if (ratio / aspect - 1.).abs() <= 0.01 {
                return Some(guide);
            }
            let crop =
                crop.filter(|c| c.matches_rendered_preview(size, Vec2::new(512. * ratio, 512.)))?;
            Some(uncrop(&guide, size, crop))
        })
        .map(|jpeg| {
            let raw: Vec<_> = samples.iter().map(|p| p[0]).collect();
            estimate(&jpeg, &raw, aspect)
        })
        .unwrap_or_default();
    [a, b, c, sigma]
}

// Only for matching. Place a baked DNG crop back in the original sensor
// coordinate system, ignoring patches outside the available field of view.
fn uncrop(guide: &[f32], size: Vec2, crop: Crop) -> Vec<f32> {
    let uv = crop.raw_uvs(size);
    let x = (uv[1] - uv[0]) * size;
    let y = (uv[3] - uv[0]) * size;
    let mut result = vec![0.; W * H];
    for (i, value) in result.iter_mut().enumerate() {
        let p = Vec2::new(
            ((i % W) as f32 + 0.5) / W as f32,
            ((i / W) as f32 + 0.5) / H as f32,
        );
        let d = (p - uv[0].to_vec2()) * size;
        let a = d.dot(x) / x.length_sq() * W as f32 - 0.5;
        let b = d.dot(y) / y.length_sq() * H as f32 - 0.5;
        if (0.0..(W - 1) as f32).contains(&a) && (0.0..(H - 1) as f32).contains(&b) {
            let j = a as usize + b as usize * W;
            let row = |j: usize| guide[j] * (1. - a.fract()) + guide[j + 1] * a.fract();
            *value = row(j) * (1. - b.fract()) + row(j + W) * b.fract();
        }
    }
    result
}

// Fit displacement along a radius, rather than arbitrary motion. One bounded
// mapping for the whole photo keeps lines, crops and both zoom levels coherent.
struct Match {
    radius: f64,
    r2: f64,
    shift: f64,
    weight: f64,
}

fn offset(k: [f64; 3], u: f64) -> f64 {
    k[0] + u * (k[1] + u * k[2])
}

fn fit(matches: &[Match]) -> Option<[f32; 3]> {
    if matches.len() < 32 {
        return None;
    }
    // Robust least squares in pixel units. Repetitive texture sometimes
    // matches the next edge over, especially near the corners.
    let mut k = [0.; 3];
    for width in [12., 4., 1.5, 0.65, 0.35, 0.25] {
        let mut a = [[0_f64; 4]; 3];
        for m in matches {
            let error = m.radius * offset(k, m.r2) - m.shift;
            let weight = m.weight / (1. + (error / width).powi(2));
            let v = [m.radius, m.radius * m.r2, m.radius * m.r2 * m.r2, m.shift];
            for (i, row) in a.iter_mut().enumerate() {
                for (entry, x) in row.iter_mut().zip(v) {
                    *entry += weight * v[i] * x;
                }
            }
        }
        for i in 0..3 {
            let pivot = a[i][i];
            if pivot < 1e-6 {
                return None;
            }
            let row = a[i].map(|x| x / pivot);
            for (j, other) in a.iter_mut().enumerate() {
                if j != i {
                    let scale = other[i];
                    for (value, x) in other.iter_mut().zip(row) {
                        *value -= scale * x;
                    }
                }
            }
            a[i] = row;
        }
        k = a.map(|row| row[3]);
    }
    let mut good = 0;
    let mut improved = 0;
    let mut bands = [0; 5];
    for m in matches {
        let residual = (m.radius * offset(k, m.r2) - m.shift).abs();
        if residual < 0.65 {
            good += 1;
            bands[(m.r2 * 5.) as usize] += 1;
            if m.shift.abs() > residual + 0.35 {
                improved += 1;
            }
        }
    }
    // No measurable correction, weak spatial coverage, inconsistent content
    // or an implausible extrapolation: use the original RAW coordinates.
    if good * 2 < matches.len()
        || improved < good / 5
        || bands.iter().filter(|&&n| n >= 4).count() < 3
    {
        return None;
    }
    for i in 0..=32 {
        let u = i as f64 / 32.;
        let s = offset(k, u);
        let slope = s + 2. * u * (k[1] + 2. * k[2] * u);
        if !(-0.08..=0.08).contains(&s) || slope.abs() > 0.25 {
            return None;
        }
    }
    Some(k.map(|v| v as f32))
}

fn estimate(jpeg: &[f32], raw: &[f32], aspect: f32) -> [f32; 3] {
    let gradient = |luma: &[f32]| {
        let mut out = vec![[0.; 2]; W * H];
        for i in W..W * H - W {
            let x = luma[i + 1] - luma[i - 1];
            let y = luma[i + W] - luma[i - W];
            // Limit the influence of very bright edges and exposure changes.
            let norm = (x * x + y * y + 0.0004).sqrt();
            out[i] = [x / norm, y / norm];
        }
        out
    };
    let guide = gradient(jpeg);
    let sensor = gradient(raw);
    let mut matches = Vec::new();
    for y in (12..H - 10).step_by(18) {
        for x in (12..W - 10).step_by(18) {
            let dx = x as f32 + 0.5 - W as f32 * 0.5;
            let dy = y as f32 + 0.5 - H as f32 * 0.5;
            let r = dx.hypot(dy);
            if r < 40. {
                continue;
            }
            let r2 = ((2. * dx / W as f32 * aspect).powi(2) + (2. * dy / H as f32).powi(2))
                / (1. + aspect * aspect);
            let patches = (y - 6..=y + 6)
                .step_by(2)
                .flat_map(|j| (x - 6..=x + 6).step_by(2).map(move |i| j * W + i));
            let power: f32 = patches
                .clone()
                .map(|i| {
                    let [a, b] = guide[i];
                    a * a + b * b
                })
                .sum();
            if power < 4. {
                continue;
            }
            // Correlate gradients on a radial line. The peak is refined to
            // subpixel precision; the JPEG never contributes display pixels.
            let score = |distance: f32| {
                let (sx, sy) = (distance * dx / r, distance * dy / r);
                let (a, b) = (sx.floor(), sy.floor());
                if !(8.0..(W - 9) as f32).contains(&(x as f32 + a))
                    || !(8.0..(H - 9) as f32).contains(&(y as f32 + b))
                {
                    return -1.;
                }
                let (u, v) = (sx - a, sy - b);
                let base = b as isize * W as isize + a as isize;
                let mut corr = 0.;
                let mut energy = 0.;
                for i in patches.clone() {
                    let j = i.wrapping_add_signed(base);
                    for c in 0..2 {
                        let top = sensor[j][c] * (1. - u) + sensor[j + 1][c] * u;
                        let bot = sensor[j + W][c] * (1. - u) + sensor[j + W + 1][c] * u;
                        let value = top * (1. - v) + bot * v;
                        corr += guide[i][c] * value;
                        energy += value * value;
                    }
                }
                corr / (power * energy + 0.01).sqrt()
            };
            let limit = (r * 0.065).ceil() as i32;
            let mut best = (-1., 0);
            for j in -limit..=limit {
                let s = score(j as f32);
                if s > best.0 {
                    best = (s, j);
                }
            }
            let (peak, d) = best;
            if peak < 0.68 || d.abs() == limit {
                continue;
            }
            let (lo, hi) = (score(d as f32 - 1.), score(d as f32 + 1.));
            let curvature = 2. * peak - lo - hi;
            if curvature < 0.06 || lo <= -1. || hi <= -1. {
                continue;
            }
            let shift = d as f32 + 0.5 * (hi - lo) / curvature;
            matches.push(Match {
                radius: r.into(),
                r2: r2.into(),
                shift: shift.into(),
                weight: (peak * peak * curvature.min(0.6)).into(),
            });
        }
    }
    fit(&matches).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_and_raw_land_on_the_same_features_across_the_frame() {
        // The JPEG includes a lens correction and a different tone curve.
        let chart = |x: f32, y: f32| {
            0.5 + 0.13 * (x * 0.63 + y * 0.07).sin()
                + 0.17 * (y * 0.47 - x * 0.23).sin()
                + 0.15 * (0.001 * x * y).cos()
        };
        let raster = |k: [f32; 3]| -> Vec<_> {
            (0..W * H)
                .map(|i| {
                    let x = (i % W) as f32 + 0.5 - W as f32 * 0.5;
                    let y = (i / W) as f32 + 0.5 - H as f32 * 0.5;
                    let u = 4. * (x * x + y * y) / (W * W + H * H) as f32;
                    let f = 1. + k[0] + u * (k[1] + u * k[2]);
                    chart(x * f, y * f)
                })
                .collect()
        };
        let raw = raster([0.; 3]);
        for k in [[-0.031, 0.027, 0.004], [0.022, -0.084, 0.041]] {
            let jpeg: Vec<_> = raster(k).into_iter().map(|v| v.powf(0.8)).collect();
            let p = estimate(&jpeg, &raw, 1.5);
            for u in [0.05_f32, 0.25, 0.5, 0.75, 0.92] {
                let error = (p[0] - k[0]) + u * ((p[1] - k[1]) + u * (p[2] - k[2]));
                assert!(
                    error.abs() * u.sqrt() * 3700. < 2.,
                    "warp {p:?} expected {k:?} at {u}"
                );
            }
        }
        assert_eq!(estimate(&raw, &raw, 1.5), [0.; 3]);
        assert_eq!(estimate(&vec![0.18; W * H], &raw, 1.5), [0.; 3]);
    }
}

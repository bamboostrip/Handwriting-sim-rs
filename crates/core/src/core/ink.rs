//! 墨迹级后处理：对已完成笔画扰动的墨迹 alpha 层做弹性形变、墨色浓淡和干笔飞白。
//!
//! 算法对应 MarkdownToHandwrite 的 `_apply_second_layer` / `_warp_ink_mask` /
//! `_vary_ink_density`，但作用在整页（或文字区域）的墨迹层上，不依赖 SDT 或字体。
//! 默认参数 `enabled=false`，关闭时调用方走原有直接写色路径，输出逐字节不变。

use std::f32::consts::TAU;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rand_distr::{Distribution, Normal};

use crate::core::models::InkEffects;

/// 由全局 seed 派生某一页 / 某一层 / 某一区域的墨迹后处理随机源。
pub fn effect_seed(base: u64, tag: &str, page: usize, part: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "ink-effects".hash(&mut h);
    base.hash(&mut h);
    tag.hash(&mut h);
    page.hash(&mut h);
    part.hash(&mut h);
    h.finish()
}

/// 墨迹包围盒：(min_x, min_y, max_x_exclusive, max_y_exclusive)；无墨迹返回 None。
fn ink_bbox(alpha: &[u8], width: usize, height: usize) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut any = false;
    for y in 0..height {
        let row = &alpha[y * width..(y + 1) * width];
        let mut row_has = false;
        for (x, &a) in row.iter().enumerate() {
            if a != 0 {
                row_has = true;
                min_x = min_x.min(x);
                max_x = max_x.max(x + 1);
            }
        }
        if row_has {
            any = true;
            min_y = min_y.min(y);
            max_y = y + 1;
        }
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

/// 对墨迹 alpha 层应用墨迹后处理，并把结果按 `fill` 墨色 alpha 混合进页面画布。
///
/// `alpha` 与 `(width, height)` 描述一个局部墨迹层；`(ox, oy)` 是它在
/// `canvas`（`page_width * page_height * 3` RGB）里的左上角偏移。
#[allow(clippy::too_many_arguments)]
pub fn apply_and_blend(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    effects: &InkEffects,
    em_size: f32,
    fill: [u8; 3],
    canvas: &mut [u8],
    page_width: usize,
    page_height: usize,
    ox: isize,
    oy: isize,
    seed: u64,
) {
    if width == 0 || height == 0 {
        return;
    }
    if effects.is_active() {
        if let Some(bbox) = ink_bbox(alpha, width, height) {
            let mut rng = StdRng::seed_from_u64(seed);
            if effects.elasticity > 0.0 {
                let warped =
                    warp_elastic(alpha, width, height, bbox, em_size, effects.elasticity, &mut rng);
                alpha.copy_from_slice(&warped);
            }
            // 形变后的包围盒可能略有扩张，重新取一次保证浓淡 / 飞白覆盖完整。
            let bbox = ink_bbox(alpha, width, height).unwrap_or(bbox);
            // 按“行墨迹带”逐行处理：每行独立取浓淡相位与飞白方向，
            // 与参考实现按行/图块处理一致；整页共用一条渐变时几乎看不出来。
            for band in ink_bands(alpha, width, height, bbox) {
                if effects.density_jitter > 0.0 {
                    vary_density(alpha, width, band, effects.density_jitter, &mut rng);
                }
                if effects.dry_brush_probability > 0.0 && effects.dry_brush_min_opacity < 1.0 {
                    dry_brush(
                        alpha,
                        width,
                        band,
                        effects.dry_brush_probability,
                        effects.dry_brush_min_opacity,
                        em_size,
                        &mut rng,
                    );
                }
            }
        }
    }
    blend_alpha(
        alpha,
        width,
        height,
        fill,
        canvas,
        page_width,
        page_height,
        ox,
        oy,
    );
}

/// 把墨迹层按“连续非空行”切成行带（文字行之间通常有空行），每带返回自身包围盒。
/// 行距很紧、上下行墨迹相接时会并成一带，按更粗的“段落带”处理，不会破坏效果。
fn ink_bands(
    alpha: &[u8],
    width: usize,
    height: usize,
    bbox: (usize, usize, usize, usize),
) -> Vec<(usize, usize, usize, usize)> {
    let (min_x, min_y, max_x, max_y) = bbox;
    if width == 0 || height == 0 || min_x >= max_x || min_y >= max_y {
        return Vec::new();
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    let mut band_min_x = width;
    let mut band_max_x = 0usize;
    for y in min_y..max_y {
        let row = &alpha[y * width..(y + 1) * width];
        let first = row[min_x..max_x].iter().position(|&a| a != 0);
        match first {
            Some(offset) => {
                let last = row[min_x..max_x]
                    .iter()
                    .rposition(|&a| a != 0)
                    .unwrap_or(offset);
                if start.is_none() {
                    start = Some(y);
                }
                band_min_x = band_min_x.min(min_x + offset);
                band_max_x = band_max_x.max(min_x + last + 1);
            }
            None => {
                if let Some(band_start) = start.take() {
                    bands.push((band_min_x, band_start, band_max_x, y));
                    band_min_x = width;
                    band_max_x = 0;
                }
            }
        }
    }
    if let Some(band_start) = start {
        bands.push((band_min_x, band_start, band_max_x, max_y));
    }
    if bands.is_empty() {
        bands.push(bbox);
    }
    bands
}

/// alpha（0..=255）逐像素混合进 RGB 画布；a=255 时与旧路径「直接写墨色」一致。
#[allow(clippy::too_many_arguments)]
fn blend_alpha(
    alpha: &[u8],
    width: usize,
    height: usize,
    fill: [u8; 3],
    canvas: &mut [u8],
    page_width: usize,
    page_height: usize,
    ox: isize,
    oy: isize,
) {
    if page_width == 0 || page_height == 0 {
        return;
    }
    let skip_x = (-ox).max(0) as usize;
    let skip_y = (-oy).max(0) as usize;
    if skip_x >= width || skip_y >= height {
        return;
    }
    let dst_x = (ox + skip_x as isize).max(0) as usize;
    let dst_y = (oy + skip_y as isize).max(0) as usize;
    if dst_x >= page_width || dst_y >= page_height {
        return;
    }
    let copy_w = (width - skip_x).min(page_width - dst_x);
    let copy_h = (height - skip_y).min(page_height - dst_y);
    for y in 0..copy_h {
        let src_row = &alpha[(skip_y + y) * width + skip_x..(skip_y + y) * width + skip_x + copy_w];
        let dst_base = ((dst_y + y) * page_width + dst_x) * 3;
        let dst_row = &mut canvas[dst_base..dst_base + copy_w * 3];
        for (&a, px) in src_row.iter().zip(dst_row.as_chunks_mut::<3>().0.iter_mut()) {
            if a == 0 {
                continue;
            }
            if a == 255 {
                px[0] = fill[0];
                px[1] = fill[1];
                px[2] = fill[2];
            } else {
                let inv = 255 - u32::from(a);
                let alpha = u32::from(a);
                px[0] = ((u32::from(fill[0]) * alpha + u32::from(px[0]) * inv + 127) / 255) as u8;
                px[1] = ((u32::from(fill[1]) * alpha + u32::from(px[1]) * inv + 127) / 255) as u8;
                px[2] = ((u32::from(fill[2]) * alpha + u32::from(px[2]) * inv + 127) / 255) as u8;
            }
        }
    }
}

/// 低频弹性形变：用平滑高斯位移场做前向双线性 splat（只处理有墨迹的像素）。
#[allow(clippy::too_many_arguments)]
fn warp_elastic(
    alpha: &[u8],
    width: usize,
    height: usize,
    bbox: (usize, usize, usize, usize),
    em_size: f32,
    strength_ratio: f32,
    rng: &mut StdRng,
) -> Vec<u8> {
    let (min_x, min_y, max_x, max_y) = bbox;
    let strength = em_size.max(1.0) * 0.003 * strength_ratio;
    let smoothness = (em_size * 0.55).max(2.0);
    let pad = (strength * 2.5 + 2.0).ceil() as usize;
    let x0 = min_x.saturating_sub(pad);
    let y0 = min_y.saturating_sub(pad);
    let x1 = (max_x + pad).min(width);
    let y1 = (max_y + pad).min(height);
    if x0 >= x1 || y0 >= y1 {
        return alpha.to_vec();
    }
    let grid_step = smoothness.round().max(2.0);
    let grid_w = ((x1 - x0) as f32 / grid_step).ceil() as usize + 2;
    let grid_h = ((y1 - y0) as f32 / grid_step).ceil() as usize + 2;
    let normal = Normal::new(0.0, 1.0).unwrap();
    let mut field_x = vec![0.0f32; grid_w * grid_h];
    let mut field_y = vec![0.0f32; grid_w * grid_h];
    for v in field_x.iter_mut() {
        *v = normal.sample(rng) as f32;
    }
    for v in field_y.iter_mut() {
        *v = normal.sample(rng) as f32;
    }
    // 归一化到标准差 1（对应参考实现 _smooth_random_field 的归一化）。
    normalize_field(&mut field_x);
    normalize_field(&mut field_y);

    let sample = |field: &[f32], lx: f32, ly: f32| -> f32 {
        let fx = (lx / grid_step).clamp(0.0, (grid_w - 1) as f32);
        let fy = (ly / grid_step).clamp(0.0, (grid_h - 1) as f32);
        let ix = fx.floor() as usize;
        let iy = fy.floor() as usize;
        let ix1 = (ix + 1).min(grid_w - 1);
        let iy1 = (iy + 1).min(grid_h - 1);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let top = field[iy * grid_w + ix] * (1.0 - tx) + field[iy * grid_w + ix1] * tx;
        let bottom =
            field[iy1 * grid_w + ix] * (1.0 - tx) + field[iy1 * grid_w + ix1] * tx;
        top * (1.0 - ty) + bottom * ty
    };

    let mut out = vec![0u8; width * height];
    for y in min_y..max_y {
        let row = &alpha[y * width..(y + 1) * width];
        for (x, &a) in row.iter().enumerate().take(max_x).skip(min_x) {
            if a == 0 {
                continue;
            }
            let lx = (x - x0) as f32;
            let ly = (y - y0) as f32;
            let dx = sample(&field_x, lx, ly).clamp(-2.5, 2.5) * strength;
            let dy = sample(&field_y, lx, ly).clamp(-2.5, 2.5) * strength;
            let sx = x as f32 + dx;
            let sy = y as f32 + dy;
            let ix = sx.floor();
            let iy = sy.floor();
            let tx = sx - ix;
            let ty = sy - iy;
            let ix = ix as isize;
            let iy = iy as isize;
            let weights = [
                (ix, iy, (1.0 - tx) * (1.0 - ty)),
                (ix + 1, iy, tx * (1.0 - ty)),
                (ix, iy + 1, (1.0 - tx) * ty),
                (ix + 1, iy + 1, tx * ty),
            ];
            for (px, py, w) in weights {
                if px < 0 || py < 0 || px >= width as isize || py >= height as isize {
                    continue;
                }
                let v = (f32::from(a) * w).round().clamp(0.0, 255.0) as u8;
                if v == 0 {
                    continue;
                }
                let dst = &mut out[py as usize * width + px as usize];
                // 前向 splat 用饱和累加：纯墨内部相邻 4 个源像素的权重和 ≈ 1，
                // 累加后仍保持不透明；边缘自然得到双线性半透明过渡。
                *dst = dst.saturating_add(v);
            }
        }
    }
    out
}

fn normalize_field(field: &mut [f32]) {
    if field.is_empty() {
        return;
    }
    let mean = field.iter().sum::<f32>() / field.len() as f32;
    let var = field
        .iter()
        .map(|v| {
            let d = *v - mean;
            d * d
        })
        .sum::<f32>()
        / field.len() as f32;
    let std = var.sqrt();
    if std > 1e-6 {
        for v in field.iter_mut() {
            *v /= std;
        }
    }
}

/// 墨色浓淡：沿水平方向缓慢的正弦起伏（参考实现 `_vary_ink_density` 的 jitter 部分）。
fn vary_density(
    alpha: &mut [u8],
    width: usize,
    bbox: (usize, usize, usize, usize),
    jitter: f32,
    rng: &mut StdRng,
) {
    let (min_x, min_y, max_x, max_y) = bbox;
    let jitter = jitter.clamp(0.0, 1.0);
    let phase = rng.random_range(0.0..TAU);
    let cycles = rng.random_range(0.5..=1.8);
    let band_gain = 1.0 - jitter * rng.random_range(0.0..=0.35);
    let span = (max_x - min_x).max(1) as f32;
    let mut flow = vec![1.0f32; width];
    for (x, item) in flow.iter_mut().enumerate().take(max_x).skip(min_x) {
        let t = (x - min_x) as f32 / span;
        let wave = 0.5 + 0.5 * (TAU * cycles * t + phase).sin();
        *item = band_gain * (1.0 - jitter * (0.3 + 0.7 * wave));
    }
    for y in min_y..max_y {
        let row_start = y * width + min_x;
        let row = &mut alpha[row_start..row_start + (max_x - min_x)];
        for (a, factor) in row.iter_mut().zip(flow[min_x..max_x].iter()) {
            if *a != 0 {
                *a = (f32::from(*a) * factor).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// 干笔飞白：按概率选一个方向，把墨色从边缘向对侧线性渐浓。
#[allow(clippy::too_many_arguments)]
fn dry_brush(
    alpha: &mut [u8],
    width: usize,
    bbox: (usize, usize, usize, usize),
    probability: f32,
    min_opacity: f32,
    em_size: f32,
    rng: &mut StdRng,
) {
    if rng.random::<f32>() >= probability.clamp(0.0, 1.0) {
        return;
    }
    let min_opacity = min_opacity.clamp(0.0, 1.0);
    let (min_x, min_y, max_x, max_y) = bbox;
    let direction = rng.random_range(0..4u8);
    // 低分辨率随机纹理：让飞白不是一条均匀的渐隐，而是有斑驳的干笔感。
    // 采样粒度随字号缩放，保证导出大图与预览缩略图都有可见的浓淡层次。
    let step = (em_size.max(1.0) * 0.10).max(2.0);
    let grid_w = (((max_x - min_x) as f32 / step).ceil() as usize + 2).max(2);
    let grid_h = (((max_y - min_y) as f32 / step).ceil() as usize + 2).max(2);
    let texture: Vec<f32> = (0..grid_w * grid_h).map(|_| rng.random::<f32>()).collect();
    let sample_texture = |x: usize, y: usize| -> f32 {
        let fx = ((x - min_x) as f32 / step).clamp(0.0, (grid_w - 1) as f32);
        let fy = ((y - min_y) as f32 / step).clamp(0.0, (grid_h - 1) as f32);
        let ix = fx.floor() as usize;
        let iy = fy.floor() as usize;
        let ix1 = (ix + 1).min(grid_w - 1);
        let iy1 = (iy + 1).min(grid_h - 1);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let top = texture[iy * grid_w + ix] * (1.0 - tx) + texture[iy * grid_w + ix1] * tx;
        let bottom =
            texture[iy1 * grid_w + ix] * (1.0 - tx) + texture[iy1 * grid_w + ix1] * tx;
        top * (1.0 - ty) + bottom * ty
    };
    match direction {
        0 | 1 => {
            let len = max_x - min_x;
            let mut factor = vec![1.0f32; len];
            for (i, f) in factor.iter_mut().enumerate() {
                let t = if len > 1 { i as f32 / (len - 1) as f32 } else { 0.0 };
                *f = min_opacity + (1.0 - min_opacity) * t;
            }
            if direction == 1 {
                factor.reverse();
            }
            for y in min_y..max_y {
                let row_start = y * width + min_x;
                let row = &mut alpha[row_start..row_start + (max_x - min_x)];
                for (offset, (a, factor)) in
                    row.iter_mut().zip(factor.iter()).enumerate()
                {
                    if *a != 0 {
                        let x = min_x + offset;
                        let n = sample_texture(x, y);
                        // n³ 让斑驳集中在少数区域：避免整行均匀变灰，
                        // 保留大部分浓墨、局部出现干笔缺墨。
                        let dry = 1.0 - (1.0 - min_opacity) * n * n * n;
                        *a = (f32::from(*a) * factor * dry)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        _ => {
            let len = max_y - min_y;
            let mut factor = vec![1.0f32; len];
            for (i, f) in factor.iter_mut().enumerate() {
                let t = if len > 1 { i as f32 / (len - 1) as f32 } else { 0.0 };
                *f = min_opacity + (1.0 - min_opacity) * t;
            }
            if direction == 3 {
                factor.reverse();
            }
            for y in min_y..max_y {
                let factor_y = factor[y - min_y];
                let row_start = y * width + min_x;
                let row = &mut alpha[row_start..row_start + (max_x - min_x)];
                for (offset, a) in row.iter_mut().enumerate() {
                    if *a != 0 {
                        let x = min_x + offset;
                        let n = sample_texture(x, y);
                        let dry = 1.0 - (1.0 - min_opacity) * n * n * n;
                        *a = (f32::from(*a) * factor_y * dry)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> InkEffects {
        InkEffects {
            enabled: true,
            elasticity: 0.0,
            density_jitter: 0.0,
            dry_brush_probability: 0.0,
            dry_brush_min_opacity: 0.72,
        }
    }

    #[test]
    fn disabled_is_passthrough_fill() {
        let effects = InkEffects::default();
        let (w, h) = (8usize, 8usize);
        let mut alpha = vec![0u8; w * h];
        alpha[3 * w + 4] = 255;
        let mut canvas = vec![255u8; w * h * 3];
        apply_and_blend(
            &mut alpha,
            w,
            h,
            &effects,
            36.0,
            [10, 20, 30],
            &mut canvas,
            w,
            h,
            0,
            0,
            1,
        );
        let idx = (3 * w + 4) * 3;
        assert_eq!(&canvas[idx..idx + 3], &[10, 20, 30]);
        assert_eq!(&canvas[0..3], &[255, 255, 255]);
    }

    #[test]
    fn elastic_moves_ink_within_bbox() {
        let (w, h) = (64usize, 64usize);
        let mut alpha = vec![0u8; w * h];
        for y in 28..36 {
            for x in 28..36 {
                alpha[y * w + x] = 255;
            }
        }
        let mut effects = style();
        effects.elasticity = 1.0;
        let mut canvas = vec![255u8; w * h * 3];
        apply_and_blend(
            &mut alpha,
            w,
            h,
            &effects,
            64.0,
            [0, 0, 0],
            &mut canvas,
            w,
            h,
            0,
            0,
            7,
        );
        // 黑墨应仍在附近，但像素分布被轻微改变
        assert!(canvas.as_chunks::<3>().0.iter().any(|px| px == &[0, 0, 0]));
    }

    #[test]
    fn density_changes_opacity_and_dry_brush_is_deterministic() {
        let (w, h) = (32usize, 16usize);
        let make_alpha = || {
            let mut alpha = vec![0u8; w * h];
            for y in 4..12 {
                for x in 4..28 {
                    alpha[y * w + x] = 255;
                }
            }
            alpha
        };
        let mut effects = style();
        effects.density_jitter = 0.3;
        effects.dry_brush_probability = 1.0;
        effects.dry_brush_min_opacity = 0.5;
        let mut a1 = make_alpha();
        let mut a2 = make_alpha();
        let mut c1 = vec![255u8; w * h * 3];
        let mut c2 = vec![255u8; w * h * 3];
        apply_and_blend(&mut a1, w, h, &effects, 32.0, [0, 0, 0], &mut c1, w, h, 0, 0, 42);
        apply_and_blend(&mut a2, w, h, &effects, 32.0, [0, 0, 0], &mut c2, w, h, 0, 0, 42);
        assert_eq!(c1, c2, "同 seed 应确定");
        assert!(a1.iter().any(|&v| v > 0 && v < 255), "应出现半透明墨迹");
    }

    #[test]
    fn region_offset_blend_respects_bounds() {
        let (w, h) = (4usize, 4usize);
        let mut alpha = vec![255u8; w * h];
        let style = style();
        let (pw, ph) = (8usize, 8usize);
        let mut canvas = vec![255u8; pw * ph * 3];
        apply_and_blend(&mut alpha, w, h, &style, 10.0, [1, 2, 3], &mut canvas, pw, ph, 6, 6, 1);
        let idx = (7 * pw + 7) * 3;
        assert_eq!(&canvas[idx..idx + 3], &[1, 2, 3]);
        assert_eq!(&canvas[0..3], &[255, 255, 255]);
    }

    #[test]
    fn ink_bands_split_text_lines_by_blank_rows() {
        let (w, h) = (8usize, 10usize);
        let mut alpha = vec![0u8; w * h];
        for y in [1usize, 2, 5, 6] {
            alpha[y * w + 2] = 255;
            alpha[y * w + 5] = 255;
        }
        let bands = ink_bands(&alpha, w, h, (0, 0, w, h));
        assert_eq!(bands, vec![(2, 1, 6, 3), (2, 5, 6, 7)]);
    }
}

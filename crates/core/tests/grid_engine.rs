//! 格子对齐的端到端回归：合成一张方格纸 → 引擎渲染 → 逐格检查墨迹是否落在格内。
//!
//! 之所以要这层测试：`layout_grid_text` 只保证掩码落点，真正决定观感的还有
//! 预览参数缩放、笔画扰动叠加、前景合成。这里直接从输出像素反查"一字一格"。

use std::path::Path;

use image::{Rgb, RgbImage};
use rand::rngs::StdRng;
use rand::SeedableRng;

use handwrite_sim::core::engine;
use handwrite_sim::core::font::FontFace;
use handwrite_sim::core::grid::{detect_grid, layout_grid_text, GridLayout};
use handwrite_sim::core::models::HandwritingParams;

fn system_font() -> Option<String> {
    for path in [
        r"C:\Windows\Fonts\simkai.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    ] {
        if std::path::Path::new(path).is_file() {
            return Some(path.to_string());
        }
    }
    None
}

/// 方格纸：每格 60px，行步进 90px（格高 60 + 空 30），6 列 4 行。
fn paper() -> (RgbImage, GridLayout) {
    let (w, h) = (420u32, 440u32);
    let mut img = RgbImage::from_pixel(w, h, Rgb([252, 252, 248]));
    let red = Rgb([178, 58, 58]);
    let (x0, y0, cell, step, cols, rows) = (20u32, 20u32, 60u32, 90u32, 6u32, 4u32);
    for r in 0..rows {
        let top = y0 + r * step;
        for c in 0..=cols {
            let x = x0 + c * cell;
            for y in top..=top + cell {
                img.put_pixel(x, y, red);
            }
        }
        for y in [top, top + cell] {
            for x in x0..=x0 + cols * cell {
                img.put_pixel(x, y, red);
            }
        }
    }
    let grid = GridLayout {
        x0: x0 as f32,
        y0: y0 as f32,
        cell_w: cell as f32,
        row_step: step as f32,
        cell_h: cell as f32,
        cols,
        rows,
        center: true,
    };
    (img, grid)
}

#[test]
fn every_character_lands_in_its_own_cell() {
    let Some(font_path) = system_font() else {
        eprintln!("跳过：未找到 CJK 字体");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let bg_path = dir.path().join("paper.png");
    let (img, grid) = paper();
    img.save(&bg_path).unwrap();

    let text: String = "永国中一".repeat(6);
    let params = HandwritingParams {
        font_path: font_path.clone(),
        background_path: bg_path.to_string_lossy().into_owned(),
        text,
        font_size: 46.0,
        word_spacing: 0.0,
        line_spacing: 0.0,
        left_margin: 0.0,
        right_margin: 0.0,
        top_margin: 0.0,
        bottom_margin: 0.0,
        word_spacing_sigma: 0.0,
        line_spacing_sigma: 0.0,
        font_size_sigma: 0.0,
        perturb_x_sigma: 1.5,
        perturb_y_sigma: 1.5,
        perturb_theta_sigma: 0.02,
        fill: [10, 10, 10],
        grid: Some(grid),
        ..HandwritingParams::default()
    };

    let page = engine::render_preview(&params, 7).expect("渲染应成功");
    let (pw, ph) = page.dimensions();
    // 420 宽 < PREVIEW_MAX_WIDTH：预览与导出同尺寸，格子坐标可直接用
    assert_eq!((pw, ph), (420, 440));

    let mut empty_cells = Vec::new();
    let mut out_of_cell = Vec::new();
    for r in 0..grid.rows {
        for c in 0..grid.cols {
            let left = grid.x0 + c as f32 * grid.cell_w;
            let top = grid.y0 + r as f32 * grid.row_step;
            let mut min_x = f32::MAX;
            let mut max_x = f32::MIN;
            let mut min_y = f32::MAX;
            let mut max_y = f32::MIN;
            let x_lo = left as u32;
            let x_hi = (left + grid.cell_w) as u32;
            let y_lo = top as u32;
            let y_hi = (top + grid.cell_h) as u32;
            for y in y_lo..y_hi.min(ph) {
                for x in x_lo..x_hi.min(pw) {
                    let p = page.get_pixel(x, y).0;
                    // 只认黑色墨迹（格线是红的：R 远大于 G/B）
                    let black = p[0] < 90 && p[1] < 90 && p[2] < 90;
                    if black {
                        min_x = min_x.min(x as f32);
                        max_x = max_x.max(x as f32);
                        min_y = min_y.min(y as f32);
                        max_y = max_y.max(y as f32);
                    }
                }
            }
            if min_x == f32::MAX {
                empty_cells.push((r, c));
                continue;
            }
            // 笔画扰动 σ=1.5，留 4px 容忍
            if min_x < left - 4.0
                || max_x > left + grid.cell_w + 4.0
                || min_y < top - 4.0
                || max_y > top + grid.cell_h + 4.0
            {
                out_of_cell.push((r, c, min_x, max_x, min_y, max_y));
            }
        }
    }
    assert!(empty_cells.is_empty(), "这些格子没墨迹：{empty_cells:?}");
    assert!(out_of_cell.is_empty(), "这些格子的墨迹越界：{out_of_cell:?}");
}

/// 超过一页时按格数分页：第二页从第一格重新开始，不丢字、不重叠。
#[test]
fn overflow_text_continues_on_next_page_from_first_cell() {
    let Some(font_path) = system_font() else {
        eprintln!("跳过：未找到 CJK 字体");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let bg_path = dir.path().join("paper.png");
    let (img, grid) = paper(); // 6 列 × 4 行 = 24 格/页
    img.save(&bg_path).unwrap();

    // 25 个字：第 1 页 24 个，第 25 个进第 2 页第 1 格
    let text: String = "永".repeat(25);
    let params = HandwritingParams {
        font_path,
        background_path: bg_path.to_string_lossy().into_owned(),
        text,
        font_size: 46.0,
        word_spacing_sigma: 0.0,
        line_spacing_sigma: 0.0,
        font_size_sigma: 0.0,
        perturb_x_sigma: 0.0,
        perturb_y_sigma: 0.0,
        perturb_theta_sigma: 0.0,
        fill: [10, 10, 10],
        grid: Some(grid),
        ..HandwritingParams::default()
    };
    let pages = engine::render_all_pages_preview_with_diag(&params, 3)
        .expect("两页渲染应成功")
        .0;
    assert_eq!(pages.len(), 2, "25 个字在 24 格/页的纸上应分成两页");

    let cell_has_ink = |page: &image::RgbaImage, r: u32, c: u32| -> bool {
        let left = (grid.x0 + c as f32 * grid.cell_w) as u32;
        let top = (grid.y0 + r as f32 * grid.row_step) as u32;
        (top..top + grid.cell_h as u32)
            .flat_map(|y| (left..left + grid.cell_w as u32).map(move |x| (x, y)))
            .any(|(x, y)| {
                if x >= page.width() || y >= page.height() {
                    return false;
                }
                let p = page.get_pixel(x, y).0;
                p[0] < 90 && p[1] < 90 && p[2] < 90
            })
    };
    assert!(cell_has_ink(&pages[0], 3, 5), "第 1 页最后一行最后一格应有字");
    assert!(cell_has_ink(&pages[1], 0, 0), "第 2 页第一格应有第 25 个字");
    assert!(!cell_has_ink(&pages[1], 0, 1), "第 2 页第二格不应有字");
}

/// 仓库自带的真实作文纸：自动识别 → 400 字整页排版 → 每个格都有字、格子外无墨迹。
///
/// 覆盖「识别精度 + 真实扫描件的格距累积误差」：合成纸上的测试查不出
/// 真实扫描件格宽/起点略有偏差时，越往右下角歪得越明显的问题。
#[test]
fn detected_real_essay_paper_centers_every_character_in_its_cell() {
    let Some(font_path) = system_font() else {
        eprintln!("跳过：未找到 CJK 字体");
        return;
    };
    let bg_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../backgrounds/红作文格子.webp");
    if !bg_path.is_file() {
        eprintln!("跳过：缺少 backgrounds/红作文格子.webp");
        return;
    }
    let img = image::open(&bg_path).expect("作文纸背景应可读取").to_rgb8();
    let det = detect_grid(&img).expect("真实作文纸应能识别出格子");
    let grid = det.grid;
    assert_eq!((grid.cols, grid.rows), (20, 20), "识别格数不符合作文纸");
    assert!((grid.cell_w - 178.3).abs() < 1.0, "格宽 {}", grid.cell_w);
    assert!((grid.row_step - 292.7).abs() < 1.0, "行步进 {}", grid.row_step);

    let font = FontFace::load(Path::new(&font_path), 150.0).expect("字体加载失败");
    let params = HandwritingParams {
        font_size: 150.0,
        font_size_sigma: 0.0,
        fill: [0, 0, 0],
        ..HandwritingParams::default()
    };
    let text: String = "永".repeat((grid.cols * grid.rows) as usize);
    let mut rng = StdRng::seed_from_u64(1);
    let (w, h) = (img.width() as usize, img.height() as usize);
    let res = layout_grid_text(&params, &font, &mut rng, &text, 0, w, h, &grid);
    assert_eq!(res.consumed, text.chars().count(), "整页 400 字都应被消费");

    let mut counts = vec![0usize; (grid.cols * grid.rows) as usize];
    let mut stray = 0usize;
    for y in 0..h {
        for x in 0..w {
            if !res.mask[y * w + x] {
                continue;
            }
            let fx = x as f32;
            let fy = y as f32;
            let mut inside = None;
            if fx >= grid.x0 && fy >= grid.y0 {
                let c = ((fx - grid.x0) / grid.cell_w).floor() as i64;
                let r = ((fy - grid.y0) / grid.row_step).floor() as i64;
                if c >= 0 && r >= 0 && c < grid.cols as i64 && r < grid.rows as i64 {
                    let top = grid.y0 + r as f32 * grid.row_step;
                    if fy < top + grid.cell_h {
                        inside = Some((r as usize, c as usize));
                    }
                }
            }
            match inside {
                Some((r, c)) => counts[r * grid.cols as usize + c] += 1,
                None => stray += 1,
            }
        }
    }
    assert_eq!(stray, 0, "格间空隙/页边距不应出现文字墨迹（共 {stray} px）");
    let empty: Vec<usize> = counts
        .iter()
        .enumerate()
        .filter(|(_, &n)| n == 0)
        .map(|(i, _)| i)
        .collect();
    assert!(empty.is_empty(), "存在没有墨迹的格子：{empty:?}");
}

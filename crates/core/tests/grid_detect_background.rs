//! 真实稿纸背景的格子识别回归：仓库自带两张 4200×5940 的红作文扫描稿纸
//! （20 列方格 + 行间空隙），识别出的格距必须稳定，否则「一键对齐格子」
//! 会把文字排歪。两张扫描件都测：预设用的是不带空格的 `红作文格子.webp`，
//! 另一张是常见备用纸，避免改预设时把两张纸的格距张冠李戴。

use std::path::PathBuf;

use handwrite_sim::core::grid::detect_grid;

fn background(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../backgrounds")
        .join(name);
    path.is_file().then_some(path)
}

#[test]
fn detects_red_essay_paper_grid() {
    // (文件名, x0, 格宽, 格高, 行步进)：均为对各自扫描件实测的识别值。
    let cases = [
        ("红作文格子.webp", 336.0, 178.5, 175.6, 294.0),
        ("红作文 格子.webp", 332.2, 178.3, 179.5, 294.0),
    ];
    let mut checked = 0;
    for (name, exp_x0, exp_w, exp_h, exp_step) in cases {
        let Some(path) = background(name) else {
            eprintln!("跳过：缺少 backgrounds/{name}");
            continue;
        };
        checked += 1;
        let img = image::open(&path).expect("背景应能解码").to_rgb8();
        let det = detect_grid(&img).expect("稿纸应识别出格子");
        assert!(
            (det.grid.cell_w - exp_w).abs() < 2.0,
            "{name} 格宽应≈{exp_w}，实际 {}",
            det.grid.cell_w
        );
        assert!(
            (det.grid.cell_h - exp_h).abs() < 4.0,
            "{name} 格高应≈{exp_h}，实际 {}",
            det.grid.cell_h
        );
        assert!(
            (det.grid.row_step - exp_step).abs() < 2.0,
            "{name} 行步进应≈{exp_step}，实际 {}",
            det.grid.row_step
        );
        assert_eq!(det.grid.cols, 20, "{name} 应为 20 列");
        assert_eq!(det.grid.rows, 20, "{name} 应为 20 行");
        assert!(
            (det.grid.x0 - exp_x0).abs() < 4.0,
            "{name} 格子左边界应≈{exp_x0}，实际 {}",
            det.grid.x0
        );
        assert!(det.confidence > 0.5, "{name} 置信度应偏高：{}", det.confidence);
    }
    assert!(checked > 0, "仓库应至少带一张作文纸背景");
}

#[test]
fn lined_paper_is_not_treated_as_grid() {
    let Some(path) = background("实线信纸.webp") else {
        eprintln!("跳过：缺少 backgrounds/实线信纸.webp");
        return;
    };
    let img = image::open(&path).expect("背景应能解码").to_rgb8();
    let detected = detect_grid(&img);
    // 横线信纸没有成规模的竖线：允许识别失败
    if let Some(det) = detected {
        panic!("横线信纸不应被识别成方格：{:?}", det.grid);
    }
}

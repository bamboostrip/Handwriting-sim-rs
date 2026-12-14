//! Markdown 导入 → 现有段落排版/公式/引擎渲染的端到端回归。

use image::{Rgb, RgbImage};

use handwrite_sim::core::engine;
use handwrite_sim::core::markdown_io::parse_markdown;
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

#[test]
fn markdown_import_renders_headings_lists_tables_code_and_formulas() {
    let Some(font_path) = system_font() else {
        eprintln!("跳过：未找到 CJK 字体");
        return;
    };
    let md = "\
# 实验报告

## 一、实验原理

单摆周期满足 $T=2\\pi\\sqrt{l/g}$，因此：

行内代码里的 `$\\frac{$` 不应触发公式诊断。

$$
g=\\frac{4\\pi^2 l}{T^2}
$$

> 注意事项：摆角要小。

1. 第一项
2. 第二项
   - 嵌套项

- [x] 已完成
- [ ] 未完成

| 次数 | 摆长 | 周期 |
| ---: | ---: | ---: |
| 1 | 0.500 | 1.421 |
| 12 | 0.55 | 1.49 |

```rust
fn main() {
    println!(\"hi\");
    println!(\"$\\frac{$\");
}
```

![实验装置](figures/device.png)
";
    let imported = parse_markdown(md, 36.0);
    assert!(imported.warnings.is_empty(), "warnings: {:?}", imported.warnings);
    assert!(imported.paragraphs.len() >= 12, "段落数 {}", imported.paragraphs.len());

    let dir = tempfile::tempdir().unwrap();
    let bg_path = dir.path().join("paper.png");
    RgbImage::from_pixel(900, 1200, Rgb([253, 253, 250])).save(&bg_path).unwrap();

    let params = HandwritingParams {
        font_path,
        background_path: bg_path.to_string_lossy().into_owned(),
        paragraphs: imported.paragraphs,
        font_size: 36.0,
        word_spacing: 3.0,
        line_spacing: 30.0,
        left_margin: 40.0,
        right_margin: 40.0,
        top_margin: 40.0,
        bottom_margin: 30.0,
        font_size_sigma: 0.0,
        perturb_x_sigma: 0.0,
        perturb_y_sigma: 0.0,
        perturb_theta_sigma: 0.0,
        fill: [10, 10, 10],
        ..HandwritingParams::default()
    };
    let (pages, diag) = engine::render_all_pages_preview_with_diag(&params, 9)
        .expect("Markdown 段落渲染应成功");
    assert!(!pages.is_empty());
    assert!(
        diag.math.is_empty(),
        "示例里的公式应全部可解析：{:?}",
        diag.math
    );
    let ink: usize = pages
        .iter()
        .flat_map(|p| p.pixels())
        .filter(|p| p[0] < 128 && p[1] < 128 && p[2] < 128)
        .count();
    assert!(ink > 5000, "渲染结果应有足够墨迹，实际 {ink} 像素");
}

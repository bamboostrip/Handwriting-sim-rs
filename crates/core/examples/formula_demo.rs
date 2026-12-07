//! 公式样张：把 issue #10 提到的各类公式渲染成 PNG，供目检手写观感。
//!
//! 用法：
//! ```text
//! cargo run -p handwrite-sim --example formula_demo -- [字体路径] [输出目录]
//! ```
//! 字体缺省用系统楷体（中文手写风格）；输出目录缺省 `target/formula_demo`。

use std::path::PathBuf;

use handwrite_sim::core::engine::DefaultEngine;
use handwrite_sim::core::models::{HandwritingParams, Paragraph};

const FORMULAS: &[&str] = &[
    r"求根公式：$x = \frac{-b \pm \sqrt{b^2-4ac}}{2a}$",
    r"求和：$\sum_{i=1}^{n} i = \frac{n(n+1)}{2}$",
    r"积分：$\int_0^1 x^2\,dx = \frac{1}{3}$",
    r"括号与指数：$\left( \frac{a}{b} \right)^2 + \left[ \frac{c}{d} \right]^3$",
    r"向量：$\vec{v} \cdot \vec{w} = \|\vec{v}\|\,\|\vec{w}\|\cos\theta$",
    r"矩阵：$\begin{pmatrix} a & b \\ c & d \end{pmatrix}$",
    r"方程组：$\begin{cases} x + y = 1 \\ x - y = 0 \end{cases}$",
    r"分段函数：$f(x) = \begin{cases} x^2 & x > 0 \\ 0 & x \le 0 \end{cases}$",
    r"希腊字母：$\alpha + \beta = \gamma$，$\Delta = b^2 - 4ac$",
    r"上划线/帽子：$\overline{AB}$ 与 $\widehat{ABC}$ 与 $\bar{x}$",
    r"独立公式：$$E = mc^2$$",
    r"混排：已知 $a^2 + b^2 = c^2$，求 $c$ 的值。",
    r"根式：$\sqrt{x^2 + y^2} + \sqrt[3]{z}$",
    r"长公式折行：$(a+b)^2 + (c+d)^2 + (e+f)^2 + (g+h)^2 = a^2 + b^2 + c^2 + d^2 + e^2 + f^2 + g^2 + h^2 + 2ab + 2cd + 2ef + 2gh$",
    r"负指数：$x^{-1} + 2^{-n}$",
    r"公式里的中文：$\text{已知 } a^2 + b^2 = c^2$",
    r"方括号矩阵：$\begin{bmatrix} 1 & 0 \\ 0 & 1 \end{bmatrix}$",
    r"组合数：$\binom{n}{k} = \frac{n!}{k!(n-k)!}$",
    r"上大括号：$\overbrace{a+b+c}^{n}$",
    r"方框：$\boxed{E = mc^2}$",
    r"罕见符号：$\frac{\partial f}{\partial x} + \cdots + \circ\ \mathbb{R}$",
    r"多行对齐：$\begin{aligned} a &= b + c \\ &= d \end{aligned}$",
];

fn main() {
    let mut args = std::env::args().skip(1);
    let font_path = args
        .next()
        .or_else(|| {
            [
                r"C:\Windows\Fonts\simkai.ttf",
                r"C:\Windows\Fonts\Inkfree.ttf",
                r"/usr/share/fonts/truetype/arphic/ukai.ttc",
            ]
            .iter()
            .find(|p| std::path::Path::new(p).is_file())
            .map(|p| p.to_string())
        })
        .expect("找不到可用字体，请把字体路径作为第一个参数传入");
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/formula_demo".into()));
    std::fs::create_dir_all(&out_dir).expect("创建输出目录失败");

    // 背景：A4 比例白纸（150 DPI）
    let (w, h) = (1240u32, 1754u32);
    let bg_path = out_dir.join("blank.png");
    image::RgbImage::from_pixel(w, h, image::Rgb([255, 255, 255]))
        .save(&bg_path)
        .expect("写背景失败");

    let paragraphs: Vec<Paragraph> = FORMULAS
        .iter()
        .map(|line| Paragraph {
            text: (*line).to_string(),
            ..Default::default()
        })
        .collect();

    let params = HandwritingParams {
        font_path,
        background_path: bg_path.to_string_lossy().to_string(),
        text: String::new(),
        paragraphs,
        font_size: 40.0,
        word_spacing: 6.0,
        line_spacing: 72.0,
        left_margin: 60.0,
        right_margin: 60.0,
        top_margin: 60.0,
        bottom_margin: 60.0,
        ..Default::default()
    };

    let (pages, diag) = DefaultEngine::new(42)
        .render_pages_with_diag(&params)
        .expect("渲染失败");
    for (i, page) in pages.iter().enumerate() {
        let path = out_dir.join(format!("page_{}.png", i + 1));
        page.save(&path).expect("写 PNG 失败");
        println!("已输出 {}", path.display());
    }
    for d in &diag.math {
        println!("公式诊断：第 {} 段 位置 {}：{}（{}）", d.para, d.col, d.message, d.src);
    }

    // 公式对话框的实时预览（与 render_formula_preview 命令同一条路径）
    let face = handwrite_sim::core::font::FontFace::load(
        std::path::Path::new(&params.font_path),
        36.0,
    )
    .expect("加载字体失败");
    let (w, h, mask, _notes) = handwrite_sim::core::math_render::render_source_mask(
        r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}",
        true,
        &face,
        36.0,
        false,
    )
    .expect("公式预览失败");
    let mut img = image::RgbaImage::from_pixel(w as u32, h as u32, image::Rgba([255, 255, 255, 255]));
    for (idx, &on) in mask.iter().enumerate() {
        if on {
            let (x, y) = ((idx % w) as u32, (idx / w) as u32);
            img.put_pixel(x, y, image::Rgba([20, 20, 20, 255]));
        }
    }
    let preview_path = out_dir.join("dialog_preview.png");
    img.save(&preview_path).expect("写预览 PNG 失败");
    println!("已输出 {}", preview_path.display());
}

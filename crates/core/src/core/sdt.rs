//! SDT 轨迹后端：读取「每字一个 .npy」的轨迹包（zip 或目录），把笔顺折线
//! 画成字迹掩码。
//!
//! 默认使用编译进二进制的内置轨迹包 `assets/sdt_trajectories.zip`；也支持
//! 调用方传入自定义包：
//! - zip 或目录里是 `<小写码点>.npy`（如 `4e00.npy`）；zip 内允许 `coords/` 前缀；
//! - 每个 `.npy` 是 float32 `(N, 4..)` 数组：前两列是相对 dx/dy 增量，第 4 列
//!   （下标 3）为笔画结束标记，第 5 列（下标 4，可选）为整字结束标记。
//!
//! 覆盖字符用轨迹画，其余字符由调用方回退到字体轮廓（字宽/基线仍来自字体）。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rand::rngs::StdRng;
use rand::SeedableRng;
use rand_distr::{Distribution, Normal};

/// 轨迹渲染风格（默认值对齐参考实现的 TrajectoryStyle / config）。
#[derive(Debug, Clone, Copy)]
pub struct SdtStyle {
    /// 统一笔宽（em 的 1/256 单位；16 = 6.25% em）。
    pub stroke_width: f32,
    /// 沿轨迹的低频坐标扰动（em 的 1/256 单位）。
    pub coordinate_jitter: f32,
    /// 噪声相关长度（重采样点数）。
    pub jitter_correlation: f32,
    /// 单条笔画内的相对笔压抖动。
    pub width_jitter: f32,
    /// 起笔 / 收笔渐细比例。
    pub taper: f32,
    /// 整字轻微旋转的标准差（度）。
    pub rotation_sigma_deg: f32,
}

impl Default for SdtStyle {
    fn default() -> Self {
        Self {
            stroke_width: 16.0,
            coordinate_jitter: 0.6,
            jitter_correlation: 10.0,
            width_jitter: 0.15,
            taper: 0.30,
            rotation_sigma_deg: 0.45,
        }
    }
}

type GlyphStrokes = Arc<Vec<Vec<[f32; 2]>>>;

/// 字形缓存上限：6763 字全解压也只有十几 MB，设 4096 足够覆盖常用文档。
const GLYPH_CACHE_LIMIT: usize = 4096;
/// 单个字形文件大小上限：正常轨迹只有几 KB；防坏包 / 压弹把内存撑爆。
const MAX_GLYPH_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 内置轨迹包（6763 个常用汉字），随二进制一起分发。
const BUNDLED_PACK: &[u8] = include_bytes!("../../../../assets/sdt_trajectories.zip");

/// zip 后端的读取器：文件或内嵌字节。
trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

enum Source {
    Zip {
        reader: Mutex<zip::ZipArchive<Box<dyn ReadSeek>>>,
        index: HashMap<char, String>,
    },
    Dir {
        index: HashMap<char, PathBuf>,
    },
}

/// 一个轨迹包（zip 或目录）及按需加载的字形缓存。
pub struct SdtStore {
    source: Source,
    glyphs: Mutex<HashMap<char, Option<GlyphStrokes>>>,
    style: SdtStyle,
}

impl SdtStore {
    /// 打开轨迹包（zip 文件或 npy 目录）。只读；不要求 SDT 训练仓库或模型运行时。
    pub fn open(path: &Path) -> Result<Self, String> {
        if path.is_dir() {
            let mut index = HashMap::new();
            // 目录布局兼容两种：`<dir>/4e00.npy` 与 `<dir>/coords/4e00.npy`。
            for scan_dir in [path.to_path_buf(), path.join("coords")] {
                if !scan_dir.is_dir() {
                    continue;
                }
                let rd = std::fs::read_dir(&scan_dir)
                    .map_err(|e| format!("读取 SDT 轨迹目录失败 {scan_dir:?}：{e}"))?;
                for entry in rd.flatten() {
                    let p = entry.path();
                    if !p
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("npy"))
                    {
                        continue;
                    }
                    if let Some(file) = p.file_name().and_then(|n| n.to_str()) {
                        if let Some(ch) = char_from_npy_name(file) {
                            index.entry(ch).or_insert(p);
                        }
                    }
                }
            }
            if index.is_empty() {
                return Err(format!(
                    "SDT 轨迹目录里没有找到 <码点>.npy 轨迹文件：{path:?}"
                ));
            }
            return Ok(Self {
                source: Source::Dir { index },
                glyphs: Mutex::new(HashMap::new()),
                style: SdtStyle::default(),
            });
        }

        let file = File::open(path).map_err(|e| format!("打开 SDT 轨迹包失败 {path:?}：{e}"))?;
        Self::open_zip(BufReader::new(file), &format!("{path:?}"))
    }

    /// 打开内置轨迹包（编译进二进制，不依赖外部文件）。
    pub fn open_bundled() -> Result<Self, String> {
        Self::open_zip(Cursor::new(BUNDLED_PACK), "内置 sdt_trajectories.zip")
    }

    fn open_zip<R: Read + Seek + Send + 'static>(reader: R, label: &str) -> Result<Self, String> {
        let archive = zip::ZipArchive::new(Box::new(reader) as Box<dyn ReadSeek>)
            .map_err(|e| format!("读取 SDT 轨迹包失败 {label}：{e}"))?;
        let mut index = HashMap::new();
        for name in archive.file_names() {
            let Ok(name) = name else {
                continue;
            };
            if !name.to_ascii_lowercase().ends_with(".npy") {
                continue;
            }
            // 允许 `coords/4e00.npy` 这类前缀：只看文件名。
            let base = name.rsplit(['/', '\\']).next().unwrap_or(name.as_ref());
            if let Some(ch) = char_from_npy_name(base) {
                index.insert(ch, name.to_string());
            }
        }
        if index.is_empty() {
            return Err(format!(
                "SDT 轨迹包里没有找到 <码点>.npy 轨迹文件：{label}"
            ));
        }
        Ok(Self {
            source: Source::Zip {
                reader: Mutex::new(archive),
                index,
            },
            glyphs: Mutex::new(HashMap::new()),
            style: SdtStyle::default(),
        })
    }

    pub fn style(&self) -> SdtStyle {
        self.style
    }

    /// 轨迹包里是否有这个字符的轨迹文件。
    pub fn contains(&self, ch: char) -> bool {
        match &self.source {
            Source::Zip { index, .. } => index.contains_key(&ch),
            Source::Dir { index } => index.contains_key(&ch),
        }
    }

    /// 取该字符的折线轨迹（绝对坐标，SDT 单位）；缓存常用字。
    pub fn strokes(&self, ch: char) -> Option<GlyphStrokes> {
        if let Some(cached) = self.glyphs.lock().ok().and_then(|g| g.get(&ch).cloned()) {
            return cached;
        }
        let parsed = self
            .read_glyph_bytes(ch)
            .and_then(|bytes| parse_npy(&bytes).ok())
            .map(Arc::new);
        let mut cache = self.glyphs.lock().ok()?;
        if cache.len() >= GLYPH_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(ch, parsed.clone());
        parsed
    }

    fn read_glyph_bytes(&self, ch: char) -> Option<Vec<u8>> {
        match &self.source {
            Source::Dir { index } => {
                let path = index.get(&ch)?;
                let len = std::fs::metadata(path).ok()?.len();
                if len > MAX_GLYPH_FILE_BYTES {
                    return None;
                }
                std::fs::read(path).ok()
            }
            Source::Zip { reader, index } => {
                let name = index.get(&ch)?.clone();
                let mut guard = reader.lock().ok()?;
                let mut entry = guard.by_name(&name).ok()?;
                let size = entry.size();
                if size > MAX_GLYPH_FILE_BYTES {
                    return None;
                }
                let mut buf = Vec::with_capacity(size as usize);
                entry.read_to_end(&mut buf).ok()?;
                Some(buf)
            }
        }
    }

    /// 把一个字符的轨迹画进目标掩码（bool，阈值语义与字体栅格化一致）。
    ///
    /// `left` / `top` 是该字符字体字形墨迹框左上角在目标掩码里的坐标（基线原点
    /// 加字体 bbox 偏移）；`box_w` / `box_h` 是墨迹框尺寸。`em_size` 用于统一笔宽、
    /// 噪声尺度与起收笔长度（对应参考实现的字号）。返回 false 表示没有可用轨迹，
    /// 调用方应回退到字体轮廓。打印体不经过这条路径（调用方直接用字体轮廓）。
    #[allow(clippy::too_many_arguments)]
    pub fn rasterize_char(
        &self,
        ch: char,
        left: f32,
        top: f32,
        box_w: f32,
        box_h: f32,
        em_size: f32,
        mask: &mut [bool],
        width: usize,
        height: usize,
    ) -> bool {
        let Some(strokes) = self.strokes(ch) else {
            return false;
        };
        if strokes.is_empty() || width == 0 || height == 0 {
            return false;
        }
        let w = box_w.round().max(1.0);
        let h = box_h.round().max(1.0);
        let em = em_size.max(1.0);
        let style = self.style;
        let pen = (style.stroke_width * em / 256.0).max(0.5);
        let fitted = fit_strokes(&strokes, w, h, 0.045);
        let offset = (left.round(), top.round());
        let seed = glyph_seed(ch, em, left, top);
        let mut rng = StdRng::seed_from_u64(seed);

        let spacing = (em / 80.0).max(0.5);
        let jitter_scale = em / 256.0;
        let normal_rot = Normal::new(0.0, f64::from(style.rotation_sigma_deg)).unwrap();
        let angle = (normal_rot.sample(&mut rng) as f32).to_radians();
        let (sin_a, cos_a) = (angle.sin(), angle.cos());
        let (cw, chh) = (w * 0.5, h * 0.5);
        let normal_pressure =
            Normal::new(0.0, f64::from(style.width_jitter * 0.45)).unwrap();

        for stroke in &fitted {
            let mut points = resample_stroke(stroke, spacing);
            if points.is_empty() {
                continue;
            }
            let n = points.len();
            for p in &mut points {
                let dx = p[0] - cw;
                let dy = p[1] - chh;
                p[0] = cw + dx * cos_a - dy * sin_a;
                p[1] = chh + dx * sin_a + dy * cos_a;
            }
            if style.coordinate_jitter > 0.0 {
                let sigma = style.coordinate_jitter * jitter_scale;
                let noise_x =
                    smooth_noise(&mut rng, n, sigma, style.jitter_correlation);
                let noise_y =
                    smooth_noise(&mut rng, n, sigma, style.jitter_correlation);
                for i in 0..n {
                    points[i][0] += noise_x[i];
                    points[i][1] += noise_y[i];
                }
            }
            let mut pressure = vec![1.0f32; n];
            if style.width_jitter > 0.0 {
                let noise = smooth_noise(
                    &mut rng,
                    n,
                    style.width_jitter,
                    style.jitter_correlation,
                );
                let global = (1.0 + normal_pressure.sample(&mut rng) as f32)
                    .clamp(0.82, 1.18);
                for i in 0..n {
                    pressure[i] = (1.0 + noise[i]) * global;
                }
            }
            if n >= 4 && style.taper > 0.0 {
                let edge = (n / 3).min((n as f32 * 0.16).ceil() as usize).max(2);
                let start = 1.0 - style.taper.min(0.8);
                for k in 0..edge {
                    let t = if edge > 1 {
                        k as f32 / (edge - 1) as f32
                    } else {
                        0.0
                    };
                    let ramp = start + (1.0 - start) * t;
                    pressure[k] *= ramp;
                    pressure[n - 1 - k] *= ramp;
                }
            }
            let widths: Vec<f32> = pressure
                .iter()
                .map(|p| pen.max(0.35) * p.clamp(0.62, 1.38))
                .collect();
            draw_variable_stroke(mask, width, height, &points, &widths, offset);
        }
        true
    }
}

/// 把 `4e00.npy` / `4E00.NPY` 解析成 '一'。
fn char_from_npy_name(name: &str) -> Option<char> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".npy")?;
    let code = u32::from_str_radix(stem, 16).ok()?;
    char::from_u32(code)
}

/// 解析 npy 头并转成绝对坐标折线。只支持 float32、C 顺序、二维数组。
fn parse_npy(bytes: &[u8]) -> Result<Vec<Vec<[f32; 2]>>, String> {
    const MAGIC: &[u8; 6] = b"\x93NUMPY";
    if bytes.len() < 10 || &bytes[..6] != MAGIC {
        return Err("不是 .npy 文件".into());
    }
    let major = bytes[6];
    let (header_len, header_start) = match major {
        1 => (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10usize),
        2 | 3 => {
            if bytes.len() < 12 {
                return Err("npy 头部被截断".into());
            }
            (
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize,
                12usize,
            )
        }
        _ => return Err(format!("不支持的 npy 版本：{major}")),
    };
    let header_end = header_start
        .checked_add(header_len)
        .ok_or_else(|| "npy 头部长度异常".to_string())?;
    if header_end > bytes.len() {
        return Err("npy 头部越界".into());
    }
    let header = std::str::from_utf8(&bytes[header_start..header_end])
        .map_err(|_| "npy 头部不是 UTF-8".to_string())?;
    let descr = value_after(header, "descr")
        .and_then(unquote)
        .ok_or_else(|| "npy 缺少 descr".to_string())?;
    if descr != "<f4" && descr != "|f4" {
        return Err(format!("不支持的 npy dtype：{descr}（只支持 float32）"));
    }
    let order = value_after(header, "fortran_order").ok_or_else(|| "npy 缺少 fortran_order".to_string())?;
    if order.trim_start().starts_with("True") {
        return Err("不支持 Fortran 顺序的 npy".into());
    }
    let shape = value_after(header, "shape").ok_or_else(|| "npy 缺少 shape".to_string())?;
    let open = shape.find('(').ok_or_else(|| "npy shape 格式错误".to_string())?;
    let close = shape[open..]
        .find(')')
        .map(|i| i + open)
        .ok_or_else(|| "npy shape 格式错误".to_string())?;
    let dims: Vec<usize> = shape[open + 1..close]
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            s.trim()
                .parse::<usize>()
                .map_err(|_| format!("npy shape 格式错误：{shape}"))
        })
        .collect::<Result<_, _>>()?;
    if dims.len() != 2 {
        return Err(format!("npy 轨迹必须是二维数组（当前 shape={shape}）"));
    }
    let (rows, cols) = (dims[0], dims[1]);
    if cols < 4 {
        return Err(format!("npy 轨迹列数不足 4（当前 {cols}）"));
    }
    let data_len = rows
        .checked_mul(cols)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "npy 数据长度溢出".to_string())?;
    if header_end + data_len > bytes.len() {
        return Err("npy 数据被截断".into());
    }

    let mut x = 0.0f32;
    let mut y = 0.0f32;
    let mut strokes: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut current: Vec<[f32; 2]> = Vec::new();
    for row in 0..rows {
        let base = header_end + row * cols * 4;
        let read = |col: usize| -> f32 {
            let o = base + col * 4;
            f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
        };
        x += read(0);
        y += read(1);
        let stroke_end = read(3) == 1.0;
        let char_end = cols > 4 && read(4) == 1.0;
        if char_end {
            break;
        }
        current.push([x, y]);
        if stroke_end && !current.is_empty() {
            strokes.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        strokes.push(current);
    }
    Ok(strokes)
}

fn value_after<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    let pos = header.find(key)?;
    let rest = &header[pos + key.len()..];
    let colon = rest.find(':')?;
    Some(rest[colon + 1..].trim_start())
}

fn unquote(s: &str) -> Option<&str> {
    let quote = s.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &s[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

/// 把整字轨迹按包围盒等比缩放、居中放进字形框（参考实现 `_fit_strokes`）。
fn fit_strokes(
    strokes: &[Vec<[f32; 2]>],
    width: f32,
    height: f32,
    pad_ratio: f32,
) -> Vec<Vec<[f32; 2]>> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for stroke in strokes {
        for p in stroke {
            min_x = min_x.min(p[0]);
            min_y = min_y.min(p[1]);
            max_x = max_x.max(p[0]);
            max_y = max_y.max(p[1]);
        }
    }
    if !min_x.is_finite() {
        return Vec::new();
    }
    let ex = (max_x - min_x).max(1e-4);
    let ey = (max_y - min_y).max(1e-4);
    let pad_x = (width * pad_ratio).max(0.5);
    let pad_y = (height * pad_ratio).max(0.5);
    let scale = ((width - 2.0 * pad_x).max(1.0) / ex)
        .min((height - 2.0 * pad_y).max(1.0) / ey);
    let used_x = ex * scale;
    let used_y = ey * scale;
    let off_x = (width - used_x) * 0.5;
    let off_y = (height - used_y) * 0.5;
    strokes
        .iter()
        .map(|stroke| {
            stroke
                .iter()
                .map(|p| [(p[0] - min_x) * scale + off_x, (p[1] - min_y) * scale + off_y])
                .collect()
        })
        .collect()
}

/// 按弧长等距重采样（参考实现 `_resample_stroke`）；首尾点保留。
fn resample_stroke(points: &[[f32; 2]], spacing: f32) -> Vec<[f32; 2]> {
    if points.len() <= 1 {
        return points.to_vec();
    }
    let mut clean: Vec<[f32; 2]> = Vec::with_capacity(points.len());
    for p in points {
        if let Some(last) = clean.last() {
            let dx = p[0] - last[0];
            let dy = p[1] - last[1];
            if dx * dx + dy * dy <= 1e-10 {
                continue;
            }
        }
        clean.push(*p);
    }
    if clean.len() <= 1 {
        return clean;
    }
    let mut dist = vec![0.0f32; clean.len()];
    for i in 1..clean.len() {
        let dx = clean[i][0] - clean[i - 1][0];
        let dy = clean[i][1] - clean[i - 1][1];
        dist[i] = dist[i - 1] + (dx * dx + dy * dy).sqrt();
    }
    let total = dist.last().copied().unwrap_or(0.0);
    if total <= 1e-5 {
        return vec![clean[0]];
    }
    let step = spacing.max(0.1);
    let mut out = Vec::new();
    let mut seg = 0usize;
    let mut s = 0.0f32;
    while s < total {
        while seg + 2 < dist.len() && dist[seg + 1] < s {
            seg += 1;
        }
        let d0 = dist[seg];
        let d1 = dist[seg + 1];
        let t = if d1 > d0 {
            ((s - d0) / (d1 - d0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        out.push([
            clean[seg][0] + (clean[seg + 1][0] - clean[seg][0]) * t,
            clean[seg][1] + (clean[seg + 1][1] - clean[seg][1]) * t,
        ]);
        s += step;
    }
    let last = *clean.last().unwrap();
    let needs_last = out.last().is_none_or(|p| {
        let dx = p[0] - last[0];
        let dy = p[1] - last[1];
        dx * dx + dy * dy > 1e-8
    });
    if needs_last {
        out.push(last);
    }
    out
}

/// 平滑相关噪声：在少量节点上抽正态样本后线性插值（参考实现 `_smooth_noise`）。
fn smooth_noise(rng: &mut StdRng, count: usize, sigma: f32, correlation: f32) -> Vec<f32> {
    if count == 0 {
        return Vec::new();
    }
    if sigma <= 0.0 {
        return vec![0.0; count];
    }
    let correlation = correlation.max(1.0);
    let span = count.saturating_sub(1).max(1) as f32;
    let knot_count = (((span / correlation).ceil() as usize) + 1).max(3);
    let dist = Normal::new(0.0, f64::from(sigma)).unwrap();
    let values: Vec<f32> = (0..knot_count).map(|_| dist.sample(rng) as f32).collect();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let pos = if count > 1 {
            i as f32 * (knot_count - 1) as f32 / span
        } else {
            0.0
        };
        let i0 = (pos.floor() as usize).min(knot_count - 1);
        let i1 = (i0 + 1).min(knot_count - 1);
        let t = pos - i0 as f32;
        out.push(values[i0] * (1.0 - t) + values[i1] * t);
    }
    out
}

fn glyph_seed(ch: char, em: f32, left: f32, top: f32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "sdt".hash(&mut h);
    ch.hash(&mut h);
    em.to_bits().hash(&mut h);
    left.to_bits().hash(&mut h);
    top.to_bits().hash(&mut h);
    h.finish()
}

/// 可变笔宽笔画：逐段按端点平均笔宽画胶囊（圆头）。
fn draw_variable_stroke(
    mask: &mut [bool],
    width: usize,
    height: usize,
    points: &[[f32; 2]],
    widths: &[f32],
    offset: (f32, f32),
) {
    if points.is_empty() {
        return;
    }
    if points.len() == 1 {
        draw_capsule(
            mask,
            width,
            height,
            points[0][0] + offset.0,
            points[0][1] + offset.1,
            points[0][0] + offset.0,
            points[0][1] + offset.1,
            (widths[0] * 0.5).max(0.5),
        );
        return;
    }
    for i in 0..points.len() - 1 {
        let r = ((widths[i] + widths[i + 1]) * 0.25).max(0.5);
        draw_capsule(
            mask,
            width,
            height,
            points[i][0] + offset.0,
            points[i][1] + offset.1,
            points[i + 1][0] + offset.0,
            points[i + 1][1] + offset.1,
            r,
        );
    }
}

/// 点 (px,py)（像素中心）到线段 a-b 的距离 ≤ r 时置位，即一个胶囊。
#[allow(clippy::too_many_arguments)]
fn draw_capsule(
    mask: &mut [bool],
    width: usize,
    height: usize,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    r: f32,
) {
    if width == 0 || height == 0 || !r.is_finite() {
        return;
    }
    let min_x = (ax.min(bx) - r - 0.5).floor().max(0.0) as usize;
    let min_y = (ay.min(by) - r - 0.5).floor().max(0.0) as usize;
    let max_x = ((ax.max(bx) + r + 0.5).ceil() as isize).min(width as isize - 1);
    let max_y = ((ay.max(by) + r + 0.5).ceil() as isize).min(height as isize - 1);
    if max_x < min_x as isize || max_y < min_y as isize {
        return;
    }
    let max_x = max_x as usize;
    let max_y = max_y as usize;
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let r2 = r * r;
    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        let row = &mut mask[y * width..(y + 1) * width];
        for (x, cell) in row.iter_mut().enumerate().take(max_x + 1).skip(min_x) {
            let px = x as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let qx = ax + t * dx;
            let qy = ay + t * dy;
            let ddx = px - qx;
            let ddy = py - qy;
            if ddx * ddx + ddy * ddy <= r2 {
                *cell = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn npy_bytes(rows: &[[f32; 5]]) -> Vec<u8> {
        let header = format!(
            "{{'descr': '<f4', 'fortran_order': False, 'shape': ({}, 5), }}",
            rows.len()
        );
        let mut out = Vec::new();
        out.extend_from_slice(b"\x93NUMPY");
        out.push(1);
        out.push(0);
        let header_len = header.len() as u16;
        out.extend_from_slice(&header_len.to_le_bytes());
        out.extend_from_slice(header.as_bytes());
        for row in rows {
            for v in row {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn parse_npy_splits_strokes_and_honours_char_end() {
        let rows = [
            [1.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 1.0, 0.0], // 第 1 笔结束
            [0.0, 1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0, 1.0], // 整字结束（本行不入轨迹）
            [5.0, 5.0, 0.0, 1.0, 1.0], // 结束后的数据忽略
        ];
        let strokes = parse_npy(&npy_bytes(&rows)).unwrap();
        assert_eq!(strokes.len(), 2);
        assert_eq!(strokes[0], vec![[1.0, 0.0], [2.0, 0.0]]);
        assert_eq!(strokes[1], vec![[2.0, 1.0]]);
    }

    #[test]
    fn rejects_non_float32_or_bad_layout() {
        assert!(parse_npy(b"not a npy file").is_err());
    }

    #[test]
    fn directory_store_loads_and_renders_strokes() {
        let dir = tempfile::tempdir().unwrap();
        // '一'：一条横线轨迹
        let rows = [
            [0.0, 0.0, 0.0, 0.0, 0.0],
            [50.0, 0.0, 0.0, 0.0, 0.0],
            [50.0, 0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 0.0, 1.0],
        ];
        std::fs::write(dir.path().join("4e00.npy"), npy_bytes(&rows)).unwrap();
        let store = SdtStore::open(dir.path()).unwrap();
        assert!(store.contains('一'));
        assert!(!store.contains('二'));
        let strokes = store.strokes('一').unwrap();
        assert_eq!(strokes.len(), 1);

        let (w, h) = (120usize, 80usize);
        let mut mask = vec![false; w * h];
        let rendered = store.rasterize_char('一', 10.0, 20.0, 80.0, 40.0, 80.0, &mut mask, w, h);
        assert!(rendered);
        assert!(mask.iter().any(|&b| b), "轨迹应画出墨迹像素");
        let min_y = mask
            .chunks(w)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|&b| b))
            .map(|(y, _)| y)
            .min()
            .unwrap();
        let max_y = mask
            .chunks(w)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|&b| b))
            .map(|(y, _)| y)
            .max()
            .unwrap();
        assert!(max_y - min_y < 15, "横线应集中在字形框中部：{min_y}..{max_y}");
    }

    #[test]
    fn rasterize_is_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            [0.0, 0.0, 0.0, 0.0, 0.0],
            [30.0, 10.0, 0.0, 0.0, 0.0],
            [10.0, 30.0, 0.0, 0.0, 0.0],
            [20.0, -10.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0, 1.0],
        ];
        std::fs::write(dir.path().join("4e8c.npy"), npy_bytes(&rows)).unwrap();
        let store = SdtStore::open(dir.path()).unwrap();
        let (w, h) = (100usize, 100usize);
        let render = || {
            let mut mask = vec![false; w * h];
            store.rasterize_char('二', 5.0, 5.0, 80.0, 80.0, 80.0, &mut mask, w, h);
            mask
        };
        let a = render();
        let b = render();
        assert_eq!(a, b, "同参数应确定");
        assert!(a.iter().any(|&b| b));
    }

    #[test]
    fn zip_store_reads_coords_prefixed_entries() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("pack.zip");
        let rows = [
            [0.0, 0.0, 0.0, 0.0, 0.0],
            [50.0, 0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 0.0, 1.0],
        ];
        let file = File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("coords/4e00.npy", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&npy_bytes(&rows)).unwrap();
        writer.finish().unwrap();

        let store = SdtStore::open(&zip_path).unwrap();
        assert!(store.contains('一'));
        let strokes = store.strokes('一').unwrap();
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].len(), 2);
    }

    #[test]
    fn bundled_pack_is_embedded_and_has_common_hanzi() {
        let store = SdtStore::open_bundled().expect("内置轨迹包应可读取");
        for ch in ['一', '永', '字'] {
            assert!(store.contains(ch), "内置轨迹包应包含「{ch}」");
            let strokes = store.strokes(ch).expect("应能解析轨迹");
            assert!(!strokes.is_empty(), "「{ch}」应有笔画");
        }
        assert!(!store.contains('A'), "拉丁字母不在内置汉字轨迹里");

        // 内置包与自定义包走同一套按需加载 / 渲染逻辑
        let (w, h) = (100usize, 100usize);
        let mut mask = vec![false; w * h];
        assert!(store.rasterize_char('一', 10.0, 20.0, 80.0, 60.0, 80.0, &mut mask, w, h));
        assert!(mask.iter().any(|&b| b));
    }
}

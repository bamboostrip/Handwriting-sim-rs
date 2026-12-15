//! 参数预设的 JSON 读写（兼容 Python 版 presets.py 格式）。
//!
//! - 格式：`{"version": 2, "params": {...}}`，params 不含 text/paragraphs，
//!   颜色以 `color: "#RRGGBB"` 保存。
//! - 便携模式：exe 目录为资产根，其内字体/背景路径保存为相对路径，
//!   载入时解析回绝对路径。
//! - 兼容载入：`color` 与 `red/green/blue` 两种颜色写法；未知字段忽略。

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::core::models::{HandwritingParams, HandwritingRole};

/// 单个角色序列化为 JSON 对象（font_path 转便携相对路径）。
fn role_to_preset_value(role: &HandwritingRole) -> Value {
    let mut v = serde_json::to_value(role).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        if let Some(p) = obj.get("font_path").and_then(Value::as_str) {
            obj.insert("font_path".into(), json!(to_portable_path(p)));
        }
    }
    v
}

/// 从 JSON 对象还原角色（font_path 解析回绝对路径；结构不合法时返回 None 跳过）。
fn role_from_preset_value(v: &Value) -> Option<HandwritingRole> {
    let mut v = v.clone();
    if let Some(obj) = v.as_object_mut() {
        if let Some(p) = obj.get("font_path").and_then(Value::as_str) {
            obj.insert("font_path".into(), json!(from_portable_path(p)));
        }
    }
    serde_json::from_value::<HandwritingRole>(v).ok()
}

/// 预设 JSON 错误。
#[derive(Debug, thiserror::Error)]
pub enum PresetError {
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("预设格式错误：{0}")]
    Format(String),
}

/// 资产根目录 = exe 所在目录（便携模式基准）。
pub fn assets_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 绝对路径位于资产根目录内时转为相对路径（跨盘符/非法路径原样保留）。
pub fn to_portable_path(path: &str) -> String {
    if path.is_empty() {
        return path.to_string();
    }
    let root = assets_root();
    let abs = Path::new(path);
    if let Ok(rel) = abs.strip_prefix(&root) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    path.to_string()
}

/// 预设中的相对路径按资产根目录解析为绝对路径；绝对路径原样返回。
pub fn from_portable_path(path: &str) -> String {
    if path.is_empty() || Path::new(path).is_absolute() {
        return path.to_string();
    }
    // 用 components() 归一化分隔符：join 的路径含 "fonts/msyh.ttc" 这类正斜杠，
    // to_string_lossy 会保留原始分隔符，导致 Windows 上出现混合分隔符；
    // 重新收集组件可统一为平台原生分隔符。
    assets_root()
        .join(path)
        .components()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

/// 把参数序列化为 Python 兼容预设 map（不含 text/paragraphs）。
fn to_preset_map(params: &HandwritingParams) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("font_path".into(), json!(to_portable_path(&params.font_path)));
    m.insert("background_path".into(), json!(to_portable_path(&params.background_path)));
    m.insert("font_size".into(), json!(params.font_size));
    m.insert("word_spacing".into(), json!(params.word_spacing));
    m.insert("line_spacing".into(), json!(params.line_spacing));
    m.insert("left_margin".into(), json!(params.left_margin));
    m.insert("right_margin".into(), json!(params.right_margin));
    m.insert("top_margin".into(), json!(params.top_margin));
    m.insert("bottom_margin".into(), json!(params.bottom_margin));
    m.insert("word_spacing_sigma".into(), json!(params.word_spacing_sigma));
    m.insert("line_spacing_sigma".into(), json!(params.line_spacing_sigma));
    m.insert("font_size_sigma".into(), json!(params.font_size_sigma));
    m.insert("perturb_x_sigma".into(), json!(params.perturb_x_sigma));
    m.insert("perturb_y_sigma".into(), json!(params.perturb_y_sigma));
    m.insert("perturb_theta_sigma".into(), json!(params.perturb_theta_sigma));
    m.insert("miswrite_rate".into(), json!(params.miswrite_rate));
    m.insert("miswrite_rewrite_mode".into(), json!(params.miswrite_rewrite_mode.as_str()));
    m.insert("miswrite_strikeout_style".into(), json!(params.miswrite_strikeout_style.as_str()));
    m.insert("end_chars".into(), json!(params.end_chars));
    m.insert("start_chars".into(), json!(params.start_chars));
    m.insert("color".into(), json!(format!("#{:02x}{:02x}{:02x}", params.fill[0], params.fill[1], params.fill[2])));
    // 多角色配置（本版新增）：老版本预设无该字段时载入侧保持默认空表
    m.insert(
        "roles".into(),
        Value::Array(params.roles.iter().map(role_to_preset_value).collect()),
    );
    // 稿纸格子对齐（可选）：None 时不写该键，老版本读到的预设行为不变
    if let Some(grid) = &params.grid {
        m.insert("grid".into(), serde_json::to_value(grid).unwrap_or(Value::Null));
    }
    // SDT 轨迹渲染（可选）：关闭且无路径时不写，保持老预设字节级兼容
    if params.sdt_enabled || !params.sdt_pack_path.trim().is_empty() {
        m.insert("sdt_enabled".into(), json!(params.sdt_enabled));
        m.insert(
            "sdt_pack_path".into(),
            json!(to_portable_path(params.sdt_pack_path.trim())),
        );
    }
    // 墨迹级后处理：默认关闭时不写，避免污染老预设
    if params.ink != crate::core::models::InkEffects::default() {
        m.insert("ink".into(), serde_json::to_value(&params.ink).unwrap_or(Value::Null));
    }
    m
}

/// 从 Python 兼容预设 map 载入参数（未知字段忽略，缺失字段用默认值）。
fn from_preset_map(data: &Map<String, Value>) -> Result<HandwritingParams, PresetError> {
    let mut p = HandwritingParams::default();
    let num = |key: &str| -> Option<f32> {
        data.get(key).and_then(|v| v.as_f64()).map(|f| f as f32)
    };
    let str_ = |key: &str| -> Option<String> {
        data.get(key).and_then(|v| v.as_str()).map(String::from)
    };
    if let Some(v) = num("font_size") { p.font_size = v; }
    if let Some(v) = num("word_spacing") { p.word_spacing = v; }
    if let Some(v) = num("line_spacing") { p.line_spacing = v; }
    if let Some(v) = num("left_margin") { p.left_margin = v; }
    if let Some(v) = num("right_margin") { p.right_margin = v; }
    if let Some(v) = num("top_margin") { p.top_margin = v; }
    if let Some(v) = num("bottom_margin") { p.bottom_margin = v; }
    if let Some(v) = num("word_spacing_sigma") { p.word_spacing_sigma = v; }
    if let Some(v) = num("line_spacing_sigma") { p.line_spacing_sigma = v; }
    if let Some(v) = num("font_size_sigma") { p.font_size_sigma = v; }
    if let Some(v) = num("perturb_x_sigma") { p.perturb_x_sigma = v; }
    if let Some(v) = num("perturb_y_sigma") { p.perturb_y_sigma = v; }
    if let Some(v) = num("perturb_theta_sigma") { p.perturb_theta_sigma = v; }
    if let Some(v) = str_("end_chars") { p.end_chars = v; }
    if let Some(v) = str_("start_chars") { p.start_chars = v; }
    if let Some(v) = num("miswrite_rate") { p.miswrite_rate = v; }
    if let Some(v) = str_("miswrite_rewrite_mode") {
        match crate::core::models::MiswriteMode::parse(&v) {
            Ok(m) => p.miswrite_rewrite_mode = m,
            Err(_) => return Err(PresetError::Format(format!("miswrite_rewrite_mode 未知：{v:?}"))),
        }
    }
    if let Some(v) = str_("miswrite_strikeout_style") {
        match crate::core::models::StrikeoutStyle::parse(&v) {
            Ok(s) => p.miswrite_strikeout_style = s,
            Err(_) => return Err(PresetError::Format(format!("miswrite_strikeout_style 未知：{v:?}"))),
        }
    }
    if let Some(v) = str_("font_path") { p.font_path = from_portable_path(&v); }
    if let Some(v) = str_("background_path") { p.background_path = from_portable_path(&v); }
    // 颜色：优先 #RRGGBB，其次 red/green/blue。
    // 用 Option 切片 + from_str_radix 安全解析：color 存在但无法解析时返回错误（对齐 Python 版 parse_color 失败抛错），
    // 避免对含多字节字符的字符串按字节切片落在字符内部导致 panic。
    if let Some(v) = str_("color") {
        let hex = v.trim_start_matches('#');
        let parse = |range: std::ops::Range<usize>| -> Result<u8, PresetError> {
            let s = hex
                .get(range)
                .ok_or_else(|| PresetError::Format(format!("color 应为 #RRGGBB，但得到 \"{v}\"")))?;
            u8::from_str_radix(s, 16)
                .map_err(|_| PresetError::Format(format!("color 应为 #RRGGBB，但得到 \"{v}\"")))
        };
        // 也要求恰好 6 个十六进制字符（含多字节字符时字节数≠字符数，避免误判）
        if hex.len() != 6 || hex.chars().count() != 6 {
            return Err(PresetError::Format(format!("color 应为 #RRGGBB，但得到 \"{v}\"")));
        }
        p.fill = [parse(0..2)?, parse(2..4)?, parse(4..6)?];
    } else {
        let rgb = |key: &str| data.get(key).and_then(|v| v.as_i64()).map(|i| i as u8).unwrap_or(0);
        p.fill = [rgb("red"), rgb("green"), rgb("blue")];
    }
    // 多角色配置：数组内结构不合法的条目跳过而非整体失败；缺失/非数组保持默认
    if let Some(Value::Array(arr)) = data.get("roles") {
        p.roles = arr.iter().filter_map(role_from_preset_value).collect();
    }
    // 格子对齐：结构不合法时忽略（宁可回到自由排版，也不要整份预设载入失败）
    if let Some(v) = data.get("grid") {
        if let Ok(grid) = serde_json::from_value::<crate::core::grid::GridLayout>(v.clone()) {
            if grid.is_valid() {
                p.grid = Some(grid);
            }
        }
    }
    if let Some(v) = data.get("sdt_enabled").and_then(|v| v.as_bool()) {
        p.sdt_enabled = v;
    }
    if let Some(v) = str_("sdt_pack_path") {
        p.sdt_pack_path = from_portable_path(&v);
    }
    if let Some(v) = data.get("ink") {
        if let Ok(ink) = serde_json::from_value::<crate::core::models::InkEffects>(v.clone()) {
            p.ink = ink;
        }
    }
    Ok(p)
}

/// 保存为 Python 兼容 JSON 预设。
pub fn save(params: &HandwritingParams, path: &Path) -> Result<(), PresetError> {
    let data = json!({ "version": 2, "params": to_preset_map(params) });
    let text = serde_json::to_string_pretty(&data)?;
    std::fs::write(path, text)?;
    Ok(())
}

/// 载入 JSON 预设（兼容 Python 格式）。
pub fn load(path: &Path) -> Result<HandwritingParams, PresetError> {
    let text = std::fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text)?;
    let map = value
        .get("params")
        .and_then(Value::as_object)
        .or_else(|| value.as_object())
        .ok_or_else(|| PresetError::Format("预设顶层应为对象".into()))?;
    from_preset_map(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::HandwritingParams;

    fn sample_params() -> HandwritingParams {
        // 用系统临时目录构造绝对路径：Windows 的 `C:\...` 在 Linux/macOS 上
        // 不是绝对路径，会被便携路径解析 join 到 exe 目录，导致 roundtrip 断言失败
        let tmp = std::env::temp_dir();
        HandwritingParams {
            font_path: tmp.join("fonts").join("msyh.ttc").to_string_lossy().into_owned(),
            background_path: tmp.join("bg.png").to_string_lossy().into_owned(),
            text: "不应被保存".into(),
            font_size: 40.0,
            fill: [12, 34, 56],
            ..HandwritingParams::default()
        }
    }

    #[test]
    fn save_load_roundtrip_excludes_text_and_paragraphs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preset.json");
        let p = sample_params();
        save(&p, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.font_size, 40.0);
        assert_eq!(loaded.fill, [12, 34, 56]);
        assert!(loaded.text.is_empty(), "预设不应包含文本");
        assert!(loaded.paragraphs.is_empty());
        assert_eq!(loaded.font_path, p.font_path);
        assert_eq!(loaded.background_path, p.background_path);
    }

    #[test]
    fn sdt_and_ink_settings_roundtrip_through_preset_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("features.json");
        let mut p = sample_params();
        p.sdt_enabled = true;
        p.sdt_pack_path = std::env::temp_dir()
            .join("sdt_trajectories.zip")
            .to_string_lossy()
            .into_owned();
        p.ink.enabled = true;
        p.ink.elasticity = 0.6;
        p.ink.density_jitter = 0.12;
        p.ink.dry_brush_probability = 0.2;
        p.ink.dry_brush_min_opacity = 0.65;
        save(&p, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.sdt_enabled);
        assert_eq!(loaded.sdt_pack_path, p.sdt_pack_path);
        assert_eq!(loaded.ink, p.ink);

        // 旧预设没有这两个字段：保持默认（关闭）
        let legacy = dir.path().join("legacy.json");
        std::fs::write(&legacy, r#"{"version":2,"params":{"font_size":40}}"#).unwrap();
        let legacy_loaded = load(&legacy).unwrap();
        assert!(!legacy_loaded.sdt_enabled);
        assert_eq!(legacy_loaded.ink, crate::core::models::InkEffects::default());
    }

    #[test]
    fn grid_layout_roundtrips_through_preset_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grid.json");
        let mut p = sample_params();
        p.grid = Some(crate::core::grid::GridLayout {
            x0: 332.2,
            y0: 99.3,
            cell_w: 178.3,
            row_step: 294.0,
            cell_h: 179.5,
            cols: 20,
            rows: 20,
            center: true,
        });
        save(&p, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.grid, p.grid, "格子对齐参数应完整往返");

        // 没有 grid 键的旧预设：载入后保持自由排版
        let legacy = dir.path().join("legacy.json");
        std::fs::write(&legacy, r#"{"version":2,"params":{"font_size":40}}"#).unwrap();
        assert!(load(&legacy).unwrap().grid.is_none());
    }

    #[test]
    fn shipped_essay_preset_carries_detected_grid() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../presets/楷书 红作文纸.json");
        if !path.is_file() {
            eprintln!("跳过：缺少 presets/楷书 红作文纸.json");
            return;
        }
        let p = load(&path).expect("作文纸预设应可载入");
        assert!(
            p.background_path.ends_with("红作文格子.webp"),
            "预设纸张应保持原来的红作文格子，不应换成另一张扫描件：{}",
            p.background_path
        );
        let g = p.grid.expect("作文纸预设应带格子参数");
        assert!((g.cell_w - 178.3).abs() < 1.0, "格宽 {}", g.cell_w);
        assert!((g.row_step - 292.7).abs() < 1.0, "行步进 {}", g.row_step);
        assert!((g.x0 - 334.5).abs() < 2.0, "格子左边界 {}", g.x0);
        assert!((g.y0 - 101.7).abs() < 2.0, "格子上边界 {}", g.y0);
        assert_eq!((g.cols, g.rows), (20, 20));
    }

    #[test]
    fn load_python_style_json_with_color() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("py.json");
        std::fs::write(
            &path,
            r##"{
              "version": 2,
              "params": {
                "font_path": "fonts/msyh.ttc",
                "background_path": "D:/bg.png",
                "font_size": 48,
                "word_spacing": 6,
                "line_spacing": 60,
                "left_margin": 40,
                "right_margin": 40,
                "top_margin": 40,
                "bottom_margin": 40,
                "word_spacing_sigma": 3,
                "line_spacing_sigma": 3,
                "font_size_sigma": 3,
                "perturb_x_sigma": 3,
                "perturb_y_sigma": 3,
                "perturb_theta_sigma": 0.1,
                "end_chars": "，。！？",
                "start_chars": "",
                "color": "#ff0000",
                "unknown_field": 123
              }
            }"##,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.font_size, 48.0);
        assert_eq!(loaded.fill, [255, 0, 0]);
        assert_eq!(loaded.end_chars, "，。！？");
        assert_eq!(loaded.perturb_theta_sigma, 0.1);
    }

    #[test]
    fn load_python_style_json_with_rgb_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("py2.json");
        std::fs::write(
            &path,
            r#"{"version": 2, "params": {"red": 1, "green": 2, "blue": 3, "font_size": 20}}"#,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.fill, [1, 2, 3]);
        assert_eq!(loaded.font_size, 20.0);
    }

    #[test]
    fn load_invalid_color_returns_format_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad_color.json");
        // "ab中c" 去掉 '#' 后四字符共 6 字节（多字节），旧实现按字节切片会 panic；
        // 新实现应安全返回 Err(PresetError::Format(_))。
        std::fs::write(
            &path,
            r##"{"version": 2, "params": {"color": "#ab中c"}}"##,
        )
        .unwrap();
        let result = load(&path);
        assert!(
            matches!(result, Err(PresetError::Format(_))),
            "color 含多字节字符应返回 Format 错误，实际：{result:?}"
        );
    }

    #[test]
    fn preset_roundtrips_miswrite_fields_and_old_json_defaults() {
        use crate::core::models::MiswriteMode;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preset.json");
        let mut p = sample_params();
        p.miswrite_rate = 0.12;
        p.miswrite_rewrite_mode = MiswriteMode::Rewrite;
        save(&p, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.miswrite_rate, 0.12);
        assert_eq!(loaded.miswrite_rewrite_mode, MiswriteMode::Rewrite);
        // 旧格式预设（无新字段）应回退默认值
        let old = dir.path().join("old.json");
        std::fs::write(&old, r#"{"version": 2, "params": {"font_size": 30}}"#).unwrap();
        let legacy = load(&old).unwrap();
        assert_eq!(legacy.miswrite_rate, 0.0);
        assert_eq!(legacy.miswrite_rewrite_mode, MiswriteMode::Above);
    }

    #[test]
    fn portable_path_relative_to_assets_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preset.json");
        let mut p = sample_params();
        // background 置空，避免绝对路径 C:\ 混入（本测试只关注资产根内字体路径）
        p.background_path = String::new();
        // 模拟 exe 目录（assets_root 返回目录）下的字体
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let font_in_assets = exe_dir.join("fonts").join("msyh.ttc");
        p.font_path = font_in_assets.to_string_lossy().into_owned();
        save(&p, &path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("fonts/msyh.ttc") && !raw.contains("C:\\"),
            "资产根内路径应存为相对路径：{raw}"
        );
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.font_path, font_in_assets.to_string_lossy());
    }

    #[test]
    fn test_presets_includes_strikeout_style() {
        use crate::core::models::StrikeoutStyle;
        let p = HandwritingParams {
            miswrite_strikeout_style: StrikeoutStyle::Cross,
            ..HandwritingParams::default()
        };
        let map = to_preset_map(&p);
        assert_eq!(map.get("miswrite_strikeout_style").unwrap().as_str().unwrap(), "cross");

        let loaded = from_preset_map(&map).unwrap();
        assert_eq!(loaded.miswrite_strikeout_style, StrikeoutStyle::Cross);
    }

    #[test]
    fn preset_roundtrips_roles_and_tolerates_legacy() {
        use crate::core::models::{HandwritingRole, StrikeoutStyle};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preset.json");
        let mut p = sample_params();
        p.roles = vec![
            HandwritingRole {
                id: 2,
                name: "红笔".into(),
                highlight: Some("pink".into()),
                font_path: dir.path().join("hong.ttf").to_string_lossy().into_owned(),
                printed: false,
                font_size: Some(36.0),
                fill: Some([200, 30, 30]),
                word_spacing: Some(4.0),
                miswrite_strikeout_style: Some(StrikeoutStyle::Cross),
                ..HandwritingRole::default()
            },
            HandwritingRole {
                id: 3,
                name: "打印体 B".into(),
                printed: true,
                font_path: String::new(),
                ..HandwritingRole::default()
            },
        ];
        save(&p, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.roles, p.roles, "预设应完整往返角色配置");

        // 旧版预设（无 roles 字段）→ 空角色表
        let old = dir.path().join("old.json");
        std::fs::write(&old, r#"{"version": 2, "params": {"font_size": 30}}"#).unwrap();
        let legacy = load(&old).unwrap();
        assert!(legacy.roles.is_empty());

        // roles 数组内混入非法条目：跳过而不整体失败
        let bad = dir.path().join("bad.json");
        std::fs::write(
            &bad,
            r#"{"version": 2, "params": {"roles": [123, {"id": 7, "name": "ok", "font_path": ""}]}}"#,
        )
        .unwrap();
        let mixed = load(&bad).unwrap();
        assert_eq!(mixed.roles.len(), 1);
        assert_eq!(mixed.roles[0].name, "ok");
    }
}

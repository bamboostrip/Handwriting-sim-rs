//! 手写模拟器的可复用接口层（无 GUI 依赖）。
//!
//! 桌面端（Tauri）、CLI 与 MCP/Agent 服务共用同一套 UI 参数模型、字体发现与
//! 校验逻辑，避免每个入口各写一套。

pub mod agent;
pub mod params;
pub mod system_fonts;

use handwrite_sim::core::models;

/// UI 参数 → 引擎参数，并做范围校验（桌面端 / CLI / MCP 共用）。
pub fn checked_params(p: &params::UiParams) -> Result<models::HandwritingParams, String> {
    let hp = p
        .to_handwriting_params()
        .map_err(|e| format!("参数错误：{e}"))?;
    hp.validate_with(false)
        .map_err(|e| format!("参数错误：{e}"))?;
    Ok(hp)
}

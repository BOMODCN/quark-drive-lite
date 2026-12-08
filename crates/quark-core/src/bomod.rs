//! BOMODCN 二次开发追加的设置项（与原作者设置项分离）。
//!
//! 原作者（xiaodianshiuwu）的设置键、默认值与校验规则仍写在 `session.rs` 的
//! `settings()` / `merge_settings()` 中；本模块只登记二次开发新增的键、默认值
//! 与校验规则，便于集中维护、审查与整体移除。

use serde_json::{json, Map, Value};

/// 下载引擎设置键。
pub const DOWNLOAD_ENGINE_KEY: &str = "downloadEngine";
/// 设置值：原作者专有高速引擎（仅 `proprietary-engine` 构建真正可用）。
pub const ENGINE_PROPRIETARY: &str = "proprietary";
/// 设置值：BOMODCN 内置 Rust 引擎。
pub const ENGINE_NATIVE: &str = "native";

/// 把追加设置项的默认值写入原作者默认设置。
pub(crate) fn defaults(base: &mut Value) {
    base[DOWNLOAD_ENGINE_KEY] = json!(ENGINE_PROPRIETARY);
}

/// 校验并写入追加设置项；非法值保持原值不变。
pub(crate) fn merge(base: &mut Value, patch: &Map<String, Value>) {
    if let Some(engine) = patch
        .get(DOWNLOAD_ENGINE_KEY)
        .and_then(Value::as_str)
        .filter(|value| [ENGINE_PROPRIETARY, ENGINE_NATIVE].contains(value))
    {
        base[DOWNLOAD_ENGINE_KEY] = json!(engine);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{merge_settings, settings};

    #[test]
    fn engine_setting_defaults_and_whitelist() {
        let defaults = settings(&json!({}));
        assert_eq!(defaults[DOWNLOAD_ENGINE_KEY], ENGINE_PROPRIETARY);
        let native = merge_settings(defaults, json!({"downloadEngine": ENGINE_NATIVE}));
        assert_eq!(native[DOWNLOAD_ENGINE_KEY], ENGINE_NATIVE);
        // 未知值不写入，保留上一次的合法值。
        let unknown = merge_settings(native, json!({"downloadEngine": "gopeed"}));
        assert_eq!(unknown[DOWNLOAD_ENGINE_KEY], ENGINE_NATIVE);
    }
}

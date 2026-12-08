//! Shell-independent transfer queue, persistence, and engine adapter boundary (AGPL-3.0-only).
//!
//! The transfer queue (`manager` / `protocol`) and the proprietary core engine
//! (`engine`, private source under `engine_private/`) belong to the original author
//! xiaodianshiuwu. Everything added by BOMODCN lives in `bomod/`.

// ===== 原作者代码（xiaodianshiuwu）：保持原样 =====
mod manager;
mod protocol;

#[cfg(feature = "proprietary-engine")]
#[path = "engine_private/mod.rs"]
mod engine;

// ===== BOMODCN 二次开发追加：内置 Rust 引擎 + 引擎调度 =====
mod bomod;

pub use manager::TransferManager;

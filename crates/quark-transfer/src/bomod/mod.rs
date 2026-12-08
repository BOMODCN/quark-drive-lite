//! BOMODCN 二次开发追加层（与原作者代码在目录上完全分离）。
//!
//! 原作者（xiaodianshiuwu）的 `manager` / `protocol` / `engine`（专有引擎）保持
//! 原文件名与原 API 不动；本目录只存放二次开发新增的内容：
//! - `native`：内置 Rust 原生多连接 Range 分片下载引擎（AGPL-3.0-only）；
//! - `select`：按设置项 `downloadEngine` 在两套引擎之间调度。
//!
//! 对应的设置项集中在 `quark_core::bomod`。若需回到原作者结构，删除本目录并把
//! `manager.rs` 中的 `crate::bomod::` 引用改回 `crate::engine::` 即可。

pub(crate) mod native;
pub(crate) mod select;

pub(crate) use select::{cleanup_download, engine_kind, run_download, run_upload, EngineState};

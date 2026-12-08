//! BOMODCN 二次开发追加：下载引擎调度层。
//!
//! 两套引擎共存，由设置项 `downloadEngine` 在下载/上传启动时决定用哪一套：
//! - `proprietary`（默认）：原作者 **xiaodianshiuwu** 的专有高速引擎，仅在启用
//!   Cargo feature `proprietary-engine` 且私有源码存在时参与编译（源码不进仓库）；
//! - `native`：本目录 `native.rs` 的内置 Rust 原生多连接分片引擎。
//!
//! 调度只做一件事：把 `manager` 转发给选中的引擎，因此两套引擎互不感知。

use super::native;
use crate::manager::{Result, RunTelemetry, Task, TransferManager};
use quark_core::{Core, DOWNLOAD_ENGINE_KEY, ENGINE_NATIVE, ENGINE_PROPRIETARY};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) struct EngineState {
    #[cfg(feature = "proprietary-engine")]
    proprietary: crate::engine::EngineState,
    native: native::EngineState,
}

impl EngineState {
    pub(crate) fn new(core: &Core) -> Result<Self> {
        Ok(Self {
            #[cfg(feature = "proprietary-engine")]
            proprietary: crate::engine::EngineState::new(core)?,
            native: native::EngineState::new(core)?,
        })
    }
}

/// 原作者引擎通过 `manager.inner.engine.<字段>` 访问自身的并发预算与下载客户端，
/// 这里用 Deref 转发，避免改动其源码。
#[cfg(feature = "proprietary-engine")]
impl std::ops::Deref for EngineState {
    type Target = crate::engine::EngineState;

    fn deref(&self) -> &Self::Target {
        &self.proprietary
    }
}

/// 当前是否使用原作者专有引擎。未编译专有引擎时永远返回 false，
/// 因此公开构建里 `proprietary` 设置值会自动落到内置引擎，无需提示用户。
fn use_proprietary(manager: &TransferManager) -> bool {
    #[cfg(feature = "proprietary-engine")]
    {
        manager.inner.core.settings()[DOWNLOAD_ENGINE_KEY].as_str() != Some(ENGINE_NATIVE)
    }
    #[cfg(not(feature = "proprietary-engine"))]
    {
        let _ = manager;
        false
    }
}

/// 构建产物对外报告的引擎标识，供界面显示当前实际可用的引擎。
pub(crate) fn engine_kind() -> &'static str {
    if cfg!(feature = "proprietary-engine") {
        ENGINE_PROPRIETARY
    } else {
        native::ENGINE_KIND
    }
}

pub(crate) async fn run_download(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
) -> Result<()> {
    #[cfg(feature = "proprietary-engine")]
    if use_proprietary(manager) {
        return crate::engine::run_download(manager, id, token, tel).await;
    }
    native::run_download(manager, id, token, tel).await
}

pub(crate) async fn run_upload(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
) -> Result<()> {
    #[cfg(feature = "proprietary-engine")]
    if use_proprietary(manager) {
        return crate::engine::run_upload(manager, id, token, tel).await;
    }
    native::run_upload(manager, id, token, tel).await
}

/// 清理两套引擎各自的临时文件。任一方清理成功即视为完成，
/// 只有全部失败才上报错误，避免一方遗留文件把整个任务标记为失败。
pub(crate) async fn cleanup_download(task: &Task) -> Result<()> {
    let native = native::cleanup_download(task).await;
    #[cfg(feature = "proprietary-engine")]
    {
        match (crate::engine::cleanup_download(task).await, native) {
            (Err(error), Err(_)) => Err(error),
            _ => Ok(()),
        }
    }
    #[cfg(not(feature = "proprietary-engine"))]
    {
        native
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_kind_matches_build() {
        if cfg!(feature = "proprietary-engine") {
            assert_eq!(engine_kind(), ENGINE_PROPRIETARY);
        } else {
            assert_eq!(engine_kind(), native::ENGINE_KIND);
        }
    }
}

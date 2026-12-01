//! NAS/axum 侧备份：数字孪生笔迹同步（不再是整库 SQLite 文件上传）。
//!
//! 本地 SQLite 导出/快照逻辑保留在 db::snapshot_to / db::backup_now，
//! 本模块只负责把「活页 + 无限画布笔迹」持续同步到 axum（PG 镜像表）。
//! 触发：
//! - 后台：viewer_sync::ensure_started() 每秒对比版本，变化即推；
//! - 手动：设置面板「立即备份」按钮 -> 本函数 -> 全量重推一次。
//!
//! 传输用「涂鸦身份」JWT；未配置涂鸦身份时不阻断涂鸦，只返回结构化失败。

/// 手动触发一次全量数字孪生同步，返回 typed 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NasBackupOutcome {
    pub ok: bool,
    pub error: String,
    pub hint: String,
    pub stats: Option<crate::viewer_sync::SyncStats>,
    pub elapsed_ms: u64,
}

pub fn backup_now() -> NasBackupOutcome {
    let t0 = std::time::Instant::now();
    match crate::viewer_sync::sync_full() {
        Ok(stats) => {
            tracing::info!(
                elapsed_ms = t0.elapsed().as_millis() as u64,
                "数字孪生同步完成: {:?}",
                stats
            );
            NasBackupOutcome {
                ok: true,
                stats: Some(stats),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                ..Default::default()
            }
        }
        Err(e) => {
            tracing::warn!("数字孪生同步失败: {e}");
            NasBackupOutcome {
                ok: false,
                error: e,
                hint: "检查 设置 -> 涂鸦身份 的服务地址/账号；同步不再上传 SQLite 文件"
                    .to_string(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unconfigured_returns_structured_failure() {
        let v = super::backup_now();
        assert!(!v.ok);
        assert!(!v.hint.is_empty());
    }
}

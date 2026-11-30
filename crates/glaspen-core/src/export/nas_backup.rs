//! NAS/axum 侧备份：数字孪生笔迹同步（不再是整库 SQLite 文件上传）。
//!
//! 本地 SQLite 导出/快照逻辑保留在 db::snapshot_to / db::backup_now，
//! 本模块只负责把「活页 + 无限画布笔迹」持续同步到 axum（PG 镜像表）。
//! 触发：
//! - 后台：viewer_sync::ensure_started() 每秒对比版本，变化即推；
//! - 手动：设置面板「立即备份」按钮 -> 本函数 -> 全量重推一次。
//!
//! 传输用「涂鸦身份」JWT；未配置涂鸦身份时不阻断涂鸦，只返回结构化失败。

use serde_json::json;

/// 手动触发一次全量数字孪生同步，返回给面板的结果 JSON。
pub fn backup_now() -> String {
    let t0 = std::time::Instant::now();
    match crate::viewer_sync::sync_full() {
        Ok(v) => {
            tracing::info!(
                elapsed_ms = t0.elapsed().as_millis() as u64,
                "数字孪生同步完成: {v}"
            );
            json!({
                "ok": true,
                "twin": v,
                "elapsed_ms": t0.elapsed().as_millis() as u64,
            })
            .to_string()
        }
        Err(e) => {
            tracing::warn!("数字孪生同步失败: {e}");
            json!({
                "ok": false,
                "error": e,
                "hint": "检查 设置 -> 涂鸦身份 的服务地址/账号；同步不再上传 SQLite 文件",
            })
            .to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unconfigured_returns_structured_failure() {
        let v: serde_json::Value = serde_json::from_str(&super::backup_now()).unwrap();
        assert_eq!(v["ok"], false);
        assert!(!v["hint"].as_str().unwrap().is_empty());
    }
}

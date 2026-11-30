//! glaspen2 数字孪生同步：把活页/无限画布笔迹持续推到 axum（PG 镜像）。
//!
//! - 不监听端口、不导出 SQLite 文件；本地库仍是唯一源。
//! - 身份复用「涂鸦身份」JWT：POST {chatApiBase}/api/glaspen/view/sync
//! - 启动后后台每秒对比页/画布版本，只推变化页；首次全量分批推。
//! - 本地 SQLite 备份（db::snapshot_to / 快照文件）完全不改。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const SYNC_PATH: &str = "/api/glaspen/view/sync";
const PAGE_BATCH: usize = 4;

#[derive(Clone, PartialEq, Eq)]
struct PageSig {
    count: i64,
    max_id: i64,
    edited: i64,
    order: i64,
}

#[derive(Default)]
struct SyncState {
    initialized: bool,
    catalog_sig: String,
    pages: BTreeMap<i64, PageSig>,
    canvas: (i64, i64),
}

static STATE: Mutex<Option<SyncState>> = Mutex::new(None);
static SERIAL: Mutex<()> = Mutex::new(());

pub fn ensure_started() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::spawn(|| {
        let mut last_err = Instant::now() - Duration::from_secs(60);
        let mut last_no_auth = Instant::now() - Duration::from_secs(60);
        loop {
            if !crate::db::is_ready() {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            match sync_once(false) {
                Ok(_) => {}
                Err(e) => {
                    let now = Instant::now();
                    if e.contains("未配置") || e.contains("no-auth") {
                        if now.duration_since(last_no_auth) >= Duration::from_secs(60) {
                            tracing::info!("[twin] 未配置涂鸦身份，暂停数字孪生同步: {e}");
                            last_no_auth = now;
                        }
                    } else if now.duration_since(last_err) >= Duration::from_secs(10) {
                        tracing::warn!("[twin] 同步失败: {e}");
                        last_err = now;
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// 手动全量同步（备份按钮/设置页调用）。成功返回统计；失败返回原因。
pub fn sync_full() -> Result<Value, String> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = SyncState::default();
    let result = sync_with(&mut state, true);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(state);
    result
}

fn sync_once(force_full: bool) -> Result<Value, String> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let result = sync_with(&mut state, force_full);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(state);
    result
}

fn api_base() -> Option<String> {
    if let Ok(v) = std::env::var("GLASPEN_VIEWER_API_BASE") {
        let v = v.trim().trim_end_matches('/').to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    // 设置面板「NAS 地址」也作为同步目标（历史备份地址复用）；
    // 空则回落到涂鸦身份的 chat_api_base。
    if let Some(v) = crate::runtime().block_on(crate::db::load_setting("nas_url")) {
        let v = v.trim().trim_end_matches('/').to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    glaspen_chat::auth::config()
        .api_base
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
}

fn sync_url(base: &str) -> String {
    if let Ok(v) = std::env::var("GLASPEN_VIEWER_SYNC_URL") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    format!("{base}{SYNC_PATH}")
}

fn token() -> Option<String> {
    crate::runtime().block_on(glaspen_chat::auth::token())
}

fn post_json(url: &str, token: &str, payload: &Value) -> Result<Value, String> {
    let bytes = serde_json::to_vec(payload).map_err(|e| format!("序列化失败: {e}"))?;
    let tls = ureq::tls::TlsConfig::builder()
        .disable_verification(true)
        .build();
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(30)))
            .build(),
    );
    let mut cur = std::io::Cursor::new(bytes);
    let mut resp = agent
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(ureq::SendBody::from_reader(&mut cur))
        .map_err(|e| {
            if let ureq::Error::StatusCode(401) | ureq::Error::StatusCode(403) = &e {
                // 涂鸦身份 token 过期/被登出：清缓存，下一轮重新登录
                glaspen_chat::auth::invalidate();
            }
            format!("POST {url} 失败: {e}")
        })?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取同步应答失败: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("同步应答非法 JSON: {e}"))?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("服务端未返回 ok")
            .to_string());
    }
    Ok(v)
}

fn stroke_json(s: &crate::db::StrokeData) -> Value {
    json!({
        "stroke_id": s.id,
        "color": [s.r, s.g, s.b],
        "width_scale": s.width_scale,
        "points": s.points.iter().map(|(x, y, w, t)| json!([x, y, w, t])).collect::<Vec<_>>(),
    })
}

fn page_payload(id: i64, count: i64) -> Value {
    let (page, strokes) = crate::runtime().block_on(async move {
        let page = crate::db::viewer_page(id).await;
        let strokes = if page.is_some() {
            crate::db::strokes_for_screen(id).await
        } else {
            Vec::new()
        };
        (page, strokes)
    });
    let page = page.unwrap_or((id, 0, 0, 0, 0.0, 0, count, 0));
    json!({
        "page_id": page.0,
        "w": page.1,
        "h": page.2,
        "order_index": page.3,
        "created_at": page.4,
        "edited": page.5 != 0,
        "stroke_count": page.6,
        "strokes": strokes.iter().map(stroke_json).collect::<Vec<_>>(),
    })
}

fn catalog_json(pages: &[(i64, i32, i32, i64, f64, i64, i64, i64)]) -> (Vec<Value>, String) {
    let mut out = Vec::with_capacity(pages.len());
    let mut sig = String::new();
    for (id, w, h, order, created, _edited, count, _max) in pages {
        out.push(json!({
            "page_id": id, "w": w, "h": h,
            "order_index": order, "created_at": created,
            "edited": *_edited != 0, "stroke_count": count,
        }));
        sig.push_str(&format!("{id}:{w}:{h}:{order}:{created};"));
    }
    (out, sig)
}

fn sync_with(state: &mut SyncState, force_full: bool) -> Result<Value, String> {
    let base = api_base()
        .ok_or_else(|| "未配置 chat_api_base / GLASPEN_API_BASE（no-auth）".to_string())?;
    let token = token().ok_or_else(|| "未配置涂鸦身份（no-auth）".to_string())?;
    let url = sync_url(&base);
    let device = crate::device::device_uuid();

    let pages = crate::runtime().block_on(crate::db::viewer_pages());
    let (catalog, catalog_sig) = catalog_json(&pages);
    let current: BTreeMap<i64, PageSig> = pages
        .iter()
        .map(|(id, _w, _h, order, _created, edited, count, max_id)| {
            (
                *id,
                PageSig {
                    count: *count,
                    max_id: *max_id,
                    edited: *edited,
                    order: *order,
                },
            )
        })
        .collect();
    let canvas = crate::runtime().block_on(crate::db::infinite_stroke_version());

    let initialized = state.initialized;
    let structural = force_full || !initialized || state.catalog_sig != catalog_sig;
    let changed_pages: Vec<i64> = if force_full || !initialized {
        current.keys().copied().collect()
    } else {
        current
            .iter()
            .filter(|(id, sig)| state.pages.get(id) != Some(*sig))
            .map(|(id, _)| *id)
            .collect()
    };
    let deleted_pages = state
        .pages
        .keys()
        .filter(|id| !current.contains_key(id))
        .count();
    let canvas_changed = force_full || !initialized || state.canvas != canvas;

    if !structural && changed_pages.is_empty() && !canvas_changed {
        return Ok(json!({ "ok": true, "noop": true }));
    }

    let mut pages_sent = 0usize;
    let mut strokes_sent = 0usize;
    let mut canvas_sent = 0usize;

    // 结构变化：先送完整 catalog（full_catalog=true 让服务端清理已删页）
    if structural {
        let payload = json!({
            "device_uuid": device,
            "full_catalog": true,
            "catalog": catalog,
            "pages": [],
        });
        let resp = post_json(&url, &token, &payload)?;
        let _ = resp;
    }

    // 变化页分批：每页整页全量笔迹
    let groups: Vec<&[i64]> = changed_pages.chunks(PAGE_BATCH).collect();
    for group in groups {
        let mut pages_payload = Vec::with_capacity(group.len());
        for id in group {
            let count = current.get(id).map(|s| s.count).unwrap_or(0);
            let p = page_payload(*id, count);
            strokes_sent += p
                .get("strokes")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            pages_payload.push(p);
        }
        let payload = json!({
            "device_uuid": device,
            "full_catalog": false,
            "catalog": [],
            "pages": pages_payload,
        });
        post_json(&url, &token, &payload)?;
        pages_sent += group.len();
    }

    if canvas_changed {
        let strokes = crate::runtime().block_on(crate::db::load_infinite_strokes());
        canvas_sent = strokes.len();
        let payload = json!({
            "device_uuid": device,
            "full_catalog": false,
            "catalog": [],
            "pages": [],
            "canvas": { "strokes": strokes.iter().map(stroke_json).collect::<Vec<_>>() },
        });
        post_json(&url, &token, &payload)?;
    }

    // 全部成功后才推进本地版本，失败下轮会重推
    *state = SyncState {
        initialized: true,
        catalog_sig,
        pages: current,
        canvas,
    };
    let _ = deleted_pages;
    Ok(json!({
        "ok": true,
        "pages": pages_sent,
        "strokes": strokes_sent,
        "canvas_strokes": canvas_sent,
        "deleted_pages": deleted_pages,
        "device_uuid": device,
        "url": url,
    }))
}

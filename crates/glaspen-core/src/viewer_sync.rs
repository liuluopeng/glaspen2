//! glaspen2 数字孪生同步：把活页/无限画布笔迹持续推到 axum（PG 镜像）。
//!
//! - 不监听端口、不导出 SQLite 文件；本地库仍是唯一源。
//! - 身份复用「涂鸦身份」JWT：POST {chatApiBase}/api/glaspen/view/sync
//! - 启动后后台每秒对比页/画布版本，只推变化页；首次全量分批推。
//! - 本地 SQLite 备份（db::snapshot_to / 快照文件）完全不改。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};


use glaspen_chat::sync_pb;
use glaspen_chat::sync_pb::SyncRequest;
use glaspen_chat::sync_pb::twin_sync_client::TwinSyncClient;

const PAGE_BATCH: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub pages: u64,
    pub strokes: u64,
    pub canvas_strokes: u64,
    pub deleted_pages: u64,
    pub page_count: u64,
    pub stroke_count: u64,
    pub canvas_stroke_count: u64,
    pub device_uuid: String,
    pub noop: bool,
}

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
pub fn sync_full() -> Result<SyncStats, String> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = SyncState::default();
    let result = sync_with(&mut state, true);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(state);
    result
}

fn sync_once(force_full: bool) -> Result<SyncStats, String> {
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

fn token() -> Option<String> {
    crate::runtime().block_on(glaspen_chat::auth::token())
}

fn grpc_endpoint() -> Option<String> {
    for key in ["GLASPEN_VIEWER_GRPC_ENDPOINT", "GLASPEN_CHAT_ENDPOINT"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    // 历史配置只有 HTTP 基址；dev 23001→gRPC 50053，prod 23000→50051。
    let base = api_base()?;
    let rest = base
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let hostport = rest.split('/').next()?.trim();
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (hostport, None),
    };
    let mapped = match port {
        Some("23001") => "50053",
        Some("23000") => "50051",
        Some(p) => p,
        None => "50051",
    };
    Some(format!("http://{host}:{mapped}"))
}

async fn grpc_sync(token: &str, req: SyncRequest) -> Result<SyncStats, String> {
    let endpoint = grpc_endpoint()
        .ok_or_else(|| "未配置数字孪生 gRPC 地址（GLASPEN_VIEWER_GRPC_ENDPOINT）".to_string())?;
    let mut client = TwinSyncClient::connect(endpoint.clone())
        .await
        .map_err(|e| format!("连接 {endpoint} 失败: {e}"))?;
    let mut r = tonic::Request::new(req);
    r.metadata_mut().insert(
        "authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "token 含非法字符".to_string())?,
    );
    let reply = match client.sync(r).await {
        Ok(resp) => resp.into_inner(),
        Err(status) => {
            if status.code() == tonic::Code::Unauthenticated {
                glaspen_chat::auth::invalidate();
            }
            return Err(format!("gRPC TwinSync 失败: {status}"));
        }
    };
    if !reply.ok {
        return Err(if reply.error.is_empty() {
            "服务端未返回 ok".to_string()
        } else {
            reply.error
        });
    }
    Ok(SyncStats {
        pages: reply.pages.max(0) as u64,
        strokes: reply.strokes.max(0) as u64,
        page_count: reply.page_count.max(0) as u64,
        stroke_count: reply.stroke_count.max(0) as u64,
        canvas_stroke_count: reply.canvas_stroke_count.max(0) as u64,
        ..Default::default()
    })
}

fn sync_request(token: &str, req: SyncRequest) -> Result<SyncStats, String> {
    crate::runtime().block_on(grpc_sync(token, req))
}

fn stroke_payload(s: &crate::db::StrokeData) -> sync_pb::StrokePayload {
    sync_pb::StrokePayload {
        stroke_id: s.id,
        color: vec![s.r, s.g, s.b],
        width_scale: s.width_scale,
        points: s
            .points
            .iter()
            .map(|(x, y, w, t)| sync_pb::StrokePoint {
                x: *x,
                y: *y,
                w: *w,
                t: *t,
            })
            .collect(),
    }
}

fn page_payload(id: i64, count: i64) -> sync_pb::PagePayload {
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
    sync_pb::PagePayload {
        page_id: page.0,
        w: page.1,
        h: page.2,
        order_index: page.3,
        created_at: page.4,
        edited: page.5 != 0,
        stroke_count: page.6,
        strokes: strokes.iter().map(stroke_payload).collect(),
    }
}

fn catalog_pages(
    pages: &[(i64, i32, i32, i64, f64, i64, i64, i64)],
) -> (Vec<sync_pb::CatalogPage>, String) {
    let mut out = Vec::with_capacity(pages.len());
    let mut sig = String::new();
    for (id, w, h, order, created, edited, count, _max) in pages {
        out.push(sync_pb::CatalogPage {
            page_id: *id,
            w: *w,
            h: *h,
            order_index: *order,
            created_at: *created,
            edited: *edited != 0,
            stroke_count: *count,
        });
        sig.push_str(&format!("{id}:{w}:{h}:{order}:{created};"));
    }
    (out, sig)
}

fn sync_with(state: &mut SyncState, force_full: bool) -> Result<SyncStats, String> {
    let token = token().ok_or_else(|| "未配置涂鸦身份（no-auth）".to_string())?;
    let device = crate::device::device_uuid();

    let pages = crate::runtime().block_on(crate::db::viewer_pages());
    let (catalog, catalog_sig) = catalog_pages(&pages);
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
        return Ok(SyncStats {
            noop: true,
            device_uuid: device.clone(),
            ..Default::default()
        });
    }

    let mut pages_sent = 0usize;
    let mut strokes_sent = 0usize;
    let mut canvas_sent = 0usize;

    // 结构变化：先送完整 catalog（full_catalog=true 让服务端清理已删页）
    if structural {
        let _ = sync_request(
            &token,
            SyncRequest {
                device_uuid: device.clone(),
                full_catalog: true,
                catalog: catalog.clone(),
                pages: Vec::new(),
                canvas: None,
            },
        )?;
    }

    // 变化页分批：每页整页全量笔迹
    let groups: Vec<&[i64]> = changed_pages.chunks(PAGE_BATCH).collect();
    for group in groups {
        let mut pages_payload = Vec::with_capacity(group.len());
        for id in group {
            let count = current.get(id).map(|s| s.count).unwrap_or(0);
            let p = page_payload(*id, count);
            strokes_sent += p.strokes.len();
            pages_payload.push(p);
        }
        sync_request(
            &token,
            SyncRequest {
                device_uuid: device.clone(),
                full_catalog: false,
                catalog: Vec::new(),
                pages: pages_payload,
                canvas: None,
            },
        )?;
        pages_sent += group.len();
    }

    if canvas_changed {
        let strokes = crate::runtime().block_on(crate::db::load_infinite_strokes());
        canvas_sent = strokes.len();
        sync_request(
            &token,
            SyncRequest {
                device_uuid: device.clone(),
                full_catalog: false,
                catalog: Vec::new(),
                pages: Vec::new(),
                canvas: Some(sync_pb::CanvasPayload {
                    strokes: strokes.iter().map(stroke_payload).collect(),
                }),
            },
        )?;
    }

    // 全部成功后才推进本地版本，失败下轮会重推
    *state = SyncState {
        initialized: true,
        catalog_sig,
        pages: current,
        canvas,
    };
    let _ = deleted_pages;
    Ok(SyncStats {
        pages: pages_sent as u64,
        strokes: strokes_sent as u64,
        canvas_strokes: canvas_sent as u64,
        deleted_pages: deleted_pages as u64,
        device_uuid: device,
        ..Default::default()
    })
}

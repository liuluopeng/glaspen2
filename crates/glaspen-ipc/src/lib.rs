// glaspen2 跨语言/跨进程 protobuf 契约与帧编解码。
//
// 所有跨 machine boundary 的消息都走这里生成的类型; 线上格式是
// u32 little-endian 长度 + Frame protobuf bytes, 不再传 JSON 文本。
//
// 同进程 Rust <-> Rust(实时绘制计划/录制状态机)仍直接使用 typed Rust API,
// 不经 protobuf —— 那不是机器通信, 序列化只会增加开销。

#![allow(clippy::doc_markdown)]

use prost::Message;

pub mod panel_wire;

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/glaspen.ipc.v1.rs"));
}

pub use proto::*;

/// 当前线协议版本; 客户端/服务端握手时拒绝不兼容版本。
pub const PROTOCOL_VERSION: u32 = 1;

/// 单帧上限(防止坏客户端发超长长度导致 OOM)。
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    TooShort,
    TooLarge { len: usize, max: usize },
    LengthMismatch { expected: usize, actual: usize },
    Decode(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort => write!(f, "protobuf 帧短于 4 字节长度头"),
            Self::TooLarge { len, max } => write!(f, "protobuf 帧过大: {len} > {max}"),
            Self::LengthMismatch { expected, actual } => {
                write!(f, "protobuf 帧长度不匹配: 头部 {expected}, 实际 {actual}")
            }
            Self::Decode(err) => write!(f, "protobuf 帧解码失败: {err}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// 编码为线格式: u32 LE 长度 + protobuf bytes。
pub fn encode_frame(frame: &Frame) -> Vec<u8> {
    let payload = frame.encode_to_vec();
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// 解码一个完整帧(缓冲区必须正好是一帧; 流式读取由调用方切帧)。
pub fn decode_frame(bytes: &[u8]) -> Result<Frame, FrameError> {
    if bytes.len() < 4 {
        return Err(FrameError::TooShort);
    }
    let expected = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")) as usize;
    if expected > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len: expected,
            max: MAX_FRAME_BYTES,
        });
    }
    let actual = bytes.len() - 4;
    if expected != actual {
        return Err(FrameError::LengthMismatch { expected, actual });
    }
    Frame::decode(&bytes[4..]).map_err(|err| FrameError::Decode(err.to_string()))
}

/// 从读缓冲区切出下一帧; 返回 (frame, consumed); 不足一帧返回 None。
pub fn take_frame(bytes: &[u8]) -> Result<Option<(Frame, usize)>, FrameError> {
    if bytes.len() < 4 {
        return Ok(None);
    }
    let expected = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")) as usize;
    if expected > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len: expected,
            max: MAX_FRAME_BYTES,
        });
    }
    let total = 4 + expected;
    if bytes.len() < total {
        return Ok(None);
    }
    let frame = decode_frame(&bytes[..total])?;
    Ok(Some((frame, total)))
}

/// 构造一个带当前协议版本的空帧。
pub fn frame(request_id: u64) -> Frame {
    Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: None,
    }
}

/// 检查版本是否兼容。
pub fn compatible_version(version: u32) -> bool {
    version == PROTOCOL_VERSION
}

/// 原 JSON 值 → protobuf Struct/Value(过渡 pipe 用; 线上不再出现 JSON 文本)。
/// protobuf Value → 原 JSON 值(过渡期 adapter 内部仍可复用现有 map 逻辑)。
/// JSON 对象 → protobuf Struct(非对象返回空 Struct)。
/// protobuf Struct → JSON 对象。
/// SettingValue ↔ JSON(FRB setSetting 的 protobuf 载荷)。
pub fn decode_setting_value(
    bytes: &[u8],
) -> Result<crate::proto::SettingValue, prost::DecodeError> {
    use prost::Message;
    crate::proto::SettingValue::decode(bytes)
}

pub fn encode_setting_value(value: &crate::proto::SettingValue) -> Vec<u8> {
    use prost::Message;
    value.encode_to_vec()
}

pub fn encode_string_list(values: &[String]) -> Vec<u8> {
    use prost::Message;
    crate::proto::StringList {
        values: values.to_vec(),
    }
    .encode_to_vec()
}

pub fn decode_string_list(bytes: &[u8]) -> Result<Vec<String>, prost::DecodeError> {
    use prost::Message;
    Ok(crate::proto::StringList::decode(bytes)?.values)
}

pub fn encode_string_map(values: &std::collections::BTreeMap<String, String>) -> Vec<u8> {
    use prost::Message;
    crate::proto::StringMap {
        values: values.clone().into_iter().collect(),
    }
    .encode_to_vec()
}

pub fn decode_string_map(
    bytes: &[u8],
) -> Result<std::collections::BTreeMap<String, String>, prost::DecodeError> {
    use prost::Message;
    let msg = crate::proto::StringMap::decode(bytes)?;
    Ok(msg.values.into_iter().collect())
}

pub fn encode_settings_patch_frame(
    values: &std::collections::HashMap<String, proto::SettingValue>,
) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id: 0,
        body: Some(proto::frame::Body::SettingsPatch(proto::SettingsPatch {
            values: values.clone(),
        })),
    };
    encode_frame(&frame)
}

pub fn encode_error_frame(request_id: u64, code: &str, message: &str) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::Error(proto::Error {
            code: code.to_string(),
            message: message.to_string(),
        })),
    };
    encode_frame(&frame)
}

pub fn encode_ui_config_typed_frame(request_id: u64, config: proto::UiConfig) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::UiConfigResponse(
            proto::UiConfigResponse {
                config: Some(config),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_settings_frame_from(request_id: u64, settings: proto::AppSettings) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::SettingsSnapshotResponse(
            proto::SettingsSnapshotResponse {
                snapshot: Some(proto::SettingsSnapshot {
                    settings: Some(settings),
                    metadata: Default::default(),
                }),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_settings_changed_frame_from(settings: proto::AppSettings) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id: 0,
        body: Some(proto::frame::Body::SettingsChanged(
            proto::SettingsChanged {
                snapshot: Some(proto::SettingsSnapshot {
                    settings: Some(settings),
                    metadata: Default::default(),
                }),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_page_list_frame(request_id: u64, pages: &[(i64, i32, i32)]) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::PageListResponse(
            proto::PageListResponse {
                pages: pages
                    .iter()
                    .map(|&(id, width, height)| proto::PageSummary {
                        id,
                        width,
                        height,
                        stroke_count: 0,
                    })
                    .collect(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_page_thumbnails_frame(request_id: u64, entries: &[(i64, Vec<u8>)]) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::PageThumbnailsResponse(
            proto::PageThumbnailsResponse {
                thumbnails: entries
                    .iter()
                    .map(|(id, png)| proto::PageThumbnail {
                        id: *id,
                        png: png.clone(),
                    })
                    .collect(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_bubble_messages_frame(request_id: u64, messages: proto::BubbleMessages) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::BubbleMessages(messages)),
    };
    encode_frame(&frame)
}

pub enum PageOpValue {
    Ok(bool),
    Ids(Vec<i64>),
    Payload(String),
    Count(i32),
}

pub fn encode_download_progress_frame(
    request_id: u64,
    received: u64,
    total: u64,
    done: bool,
    error: &str,
    path: &str,
) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::DownloadProgress(
            proto::DownloadProgress {
                received,
                total,
                done,
                error: error.to_string(),
                path: path.to_string(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_apply_update_frame(request_id: u64, ok: bool, message: &str) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::ApplyUpdateOutcome(
            proto::ApplyUpdateOutcome {
                ok,
                message: message.to_string(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_nas_backup_frame(
    request_id: u64,
    ok: bool,
    size_bytes: u64,
    stroke_count: u64,
    error: &str,
    hint: &str,
) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::NasBackupOutcome(
            proto::NasBackupOutcome {
                ok,
                size_bytes,
                stroke_count,
                error: error.to_string(),
                hint: hint.to_string(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_update_info_frame(
    request_id: u64,
    ok: bool,
    current: &str,
    latest: &str,
    has_update: bool,
    url: &str,
    notes: &str,
    error: &str,
) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::UpdateInfo(proto::UpdateInfo {
            ok,
            current: current.to_string(),
            latest: latest.to_string(),
            has_update,
            url: url.to_string(),
            notes: notes.to_string(),
            error: error.to_string(),
        })),
    };
    encode_frame(&frame)
}

pub fn encode_backup_outcome_frame(
    request_id: u64,
    kind: &str,
    ok: bool,
    message: &str,
) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::BackupOutcome(proto::BackupOutcome {
            ok,
            message: message.to_string(),
            kind: kind.to_string(),
        })),
    };
    encode_frame(&frame)
}

pub fn encode_chat_login_outcome_frame(request_id: u64, ok: bool, message: &str) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::ChatLoginOutcome(
            proto::ChatLoginOutcome {
                ok,
                message: message.to_string(),
                kind: "testChatLogin_response".to_string(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_canvas_overview_frame(request_id: u64, png: &[u8], rect: &[f64]) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::CanvasOverviewResponse(
            proto::CanvasOverviewResponse {
                png: png.to_vec(),
                rect: rect.to_vec(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn encode_app_version_frame(request_id: u64, version: &str) -> Vec<u8> {
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::AppVersionResponse(
            proto::AppVersionResponse {
                version: version.to_string(),
            },
        )),
    };
    encode_frame(&frame)
}

pub fn decode_page_op_frame(bytes: &[u8]) -> Result<(String, PageOpValue), FrameError> {
    let frame = decode_frame(bytes)?;
    let Some(proto::frame::Body::PageOpResponse(r)) = frame.body else {
        return Err(FrameError::Decode("期望 PageOpResponse".to_string()));
    };
    let value = match r.result {
        Some(proto::page_op_response::Result::Ok(ok)) => PageOpValue::Ok(ok),
        Some(proto::page_op_response::Result::Ids(ids)) => PageOpValue::Ids(ids.values),
        Some(proto::page_op_response::Result::Payload(p)) => PageOpValue::Payload(p),
        Some(proto::page_op_response::Result::Count(c)) => PageOpValue::Count(c),
        None => PageOpValue::Ok(false),
    };
    Ok((r.kind, value))
}

pub fn encode_page_op_frame(request_id: u64, kind: &str, value: PageOpValue) -> Vec<u8> {
    let result = match value {
        PageOpValue::Ok(ok) => proto::page_op_response::Result::Ok(ok),
        PageOpValue::Ids(ids) => {
            proto::page_op_response::Result::Ids(proto::Int64List { values: ids })
        }
        PageOpValue::Payload(payload) => proto::page_op_response::Result::Payload(payload),
        PageOpValue::Count(count) => proto::page_op_response::Result::Count(count),
    };
    let frame = Frame {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        body: Some(proto::frame::Body::PageOpResponse(proto::PageOpResponse {
            kind: kind.to_string(),
            result: Some(result),
        })),
    };
    encode_frame(&frame)
}

pub fn decode_bubble_messages_frame(bytes: &[u8]) -> Result<proto::BubbleMessages, FrameError> {
    let frame = decode_frame(bytes)?;
    let Some(proto::frame::Body::BubbleMessages(messages)) = frame.body else {
        return Err(FrameError::Decode("期望 BubbleMessages".to_string()));
    };
    Ok(messages)
}

pub fn decode_page_thumbnails_frame(bytes: &[u8]) -> Result<Vec<(i64, Vec<u8>)>, FrameError> {
    let frame = decode_frame(bytes)?;
    let Some(proto::frame::Body::PageThumbnailsResponse(resp)) = frame.body else {
        return Err(FrameError::Decode(
            "期望 PageThumbnailsResponse".to_string(),
        ));
    };
    Ok(resp.thumbnails.into_iter().map(|t| (t.id, t.png)).collect())
}

pub fn decode_page_list_frame(bytes: &[u8]) -> Result<Vec<(i64, i32, i32)>, FrameError> {
    let frame = decode_frame(bytes)?;
    let Some(proto::frame::Body::PageListResponse(resp)) = frame.body else {
        return Err(FrameError::Decode("期望 PageListResponse".to_string()));
    };
    Ok(resp
        .pages
        .into_iter()
        .map(|p| (p.id, p.width, p.height))
        .collect())
}

pub fn decode_settings_typed(bytes: &[u8]) -> Result<crate::proto::AppSettings, FrameError> {
    let frame = decode_frame(bytes)?;
    let snapshot = match frame.body {
        Some(proto::frame::Body::SettingsSnapshotResponse(resp)) => resp.snapshot,
        Some(proto::frame::Body::SettingsSnapshot(snapshot)) => Some(snapshot),
        _ => None,
    };
    let Some(snapshot) = snapshot else {
        return Err(FrameError::Decode(
            "期望 SettingsSnapshotResponse".to_string(),
        ));
    };
    snapshot
        .settings
        .ok_or_else(|| FrameError::Decode("SettingsSnapshot 缺少 settings".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Ack;

    fn sample() -> Frame {
        Frame {
            protocol_version: PROTOCOL_VERSION,
            request_id: 42,
            body: Some(proto::frame::Body::SettingsSnapshot(SettingsSnapshot {
                settings: Some(crate::proto::AppSettings::default()),
                metadata: Default::default(),
            })),
        }
    }

    #[test]
    fn roundtrip_frame() {
        let frame = sample();
        let bytes = encode_frame(&frame);
        let decoded = decode_frame(&bytes).expect("decode");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn take_frame_handles_partial_and_extra() {
        let bytes = encode_frame(&sample());
        assert!(take_frame(&bytes[..2]).unwrap().is_none());
        assert!(take_frame(&bytes[..bytes.len() - 1]).unwrap().is_none());
        let (frame, used) = take_frame(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(frame.request_id, 42);
    }

    #[test]
    fn rejects_bad_length_prefix() {
        let bytes = encode_frame(&sample());
        let short = &bytes[..bytes.len() - 1];
        assert!(matches!(
            decode_frame(short),
            Err(FrameError::LengthMismatch { .. })
        ));
        let mut huge = 0u32.to_le_bytes().to_vec();
        huge[..4].copy_from_slice(&(MAX_FRAME_BYTES as u32 + 1).to_le_bytes());
        assert!(matches!(
            decode_frame(&huge),
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[test]
    fn typed_page_op_roundtrip() {
        let bytes = encode_page_op_frame(1, "lassoSelect_response", PageOpValue::Ids(vec![3, 4]));
        let (kind, value) = decode_page_op_frame(&bytes).unwrap();
        assert_eq!(kind, "lassoSelect_response");
        assert!(matches!(value, PageOpValue::Ids(ids) if ids == vec![3, 4]));
    }

    #[test]
    fn typed_bubble_messages_roundtrip() {
        let messages = proto::BubbleMessages {
            device: "dev".to_string(),
            messages: vec![proto::BubbleMessage {
                id: 1,
                ts_ms: 2,
                device: "dev".to_string(),
                strokes: vec![proto::BubbleStroke {
                    rgb: 0xff0000,
                    width_scale: 2.0,
                    gap_ms: 0,
                    points: vec![proto::BubblePoint {
                        x: 1.0,
                        y: 2.0,
                        width: 3.0,
                    }],
                }],
            }],
        };
        let bytes = encode_bubble_messages_frame(5, messages.clone());
        assert_eq!(decode_bubble_messages_frame(&bytes).unwrap(), messages);
    }

    #[test]
    fn typed_page_thumbnails_roundtrip() {
        let entries = vec![(1i64, vec![1u8, 2, 3]), (2i64, vec![9u8])];
        let bytes = encode_page_thumbnails_frame(8, &entries);
        assert_eq!(decode_page_thumbnails_frame(&bytes).unwrap(), entries);
    }

    #[test]
    fn typed_page_list_roundtrip() {
        let bytes = encode_page_list_frame(7, &[(1, 1920, 1080), (2, 1280, 720)]);
        let pages = decode_page_list_frame(&bytes).unwrap();
        assert_eq!(pages, vec![(1, 1920, 1080), (2, 1280, 720)]);
    }

    #[test]
    fn typed_settings_frame_roundtrip() {
        let settings = crate::proto::AppSettings {
            grid: true,
            grid_size: 80.0,
            language: "zh".to_string(),
            ..Default::default()
        };
        let bytes = encode_settings_frame_from(7, settings.clone());
        assert_eq!(decode_settings_typed(&bytes).unwrap(), settings);
    }

    #[test]
    fn ack_roundtrip() {
        let frame = Frame {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            body: Some(proto::frame::Body::Ack(Ack { ok: true })),
        };
        let bytes = encode_frame(&frame);
        let decoded = decode_frame(&bytes).unwrap();
        assert!(matches!(
            decoded.body,
            Some(proto::frame::Body::Ack(Ack { ok: true }))
        ));
    }
}

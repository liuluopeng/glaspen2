// Windows 面板管道的 protobuf 分帧/转换层(纯逻辑, 可在任意平台单测)。
//
// 线格式: 连接开头必须发 PB_MAGIC, 之后每帧 = u32 LE 长度 + Frame protobuf。
// 不再支持 JSON 行协议。

use crate::{Frame, FrameError, PROTOCOL_VERSION, take_frame};

/// protobuf 客户端在连接开头发的魔数。
pub const PB_MAGIC: &[u8; 4] = b"GPB1";

pub struct PanelDecoder {
    buf: Vec<u8>,
    started: bool,
}

impl Default for PanelDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PanelDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            started: false,
        }
    }

    /// 喂入原始字节, 返回已切出的 typed/JSON 请求。
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<PanelInput>, FrameError> {
        self.buf.extend_from_slice(bytes);
        if !self.started {
            if self.buf.starts_with(PB_MAGIC) {
                self.buf.drain(..PB_MAGIC.len());
                self.started = true;
            } else if self.buf.len() < PB_MAGIC.len() && PB_MAGIC.starts_with(&self.buf[..]) {
                return Ok(Vec::new());
            } else {
                return Err(FrameError::Decode(
                    "面板管道首帧不是 GPB1 protobuf 魔数".to_string(),
                ));
            }
        }

        let mut out = Vec::new();
        while let Some((frame, used)) = take_frame(&self.buf)? {
            self.buf.drain(..used);
            out.push(panel_input_from_frame(frame)?);
        }
        Ok(out)
    }
}

pub enum PanelInput {
    GetSettings {
        request_id: u64,
    },
    SetSetting {
        request_id: u64,
        key: String,
        value: crate::proto::SettingValue,
    },
    ListPages {
        request_id: u64,
    },
    PageThumbnails {
        request_id: u64,
        ids: Vec<i64>,
        max_size: i32,
    },
    PageOp {
        request_id: u64,
        request: crate::proto::PageOpRequest,
    },
    GetBubbles {
        request_id: u64,
    },
    NavigateToPage {
        screen_id: i64,
    },
    Hotkey {
        key: String,
    },
    OpenUrl {
        url: String,
    },
    FlushBubbles {
        request_id: u64,
    },
    AppVersion {
        request_id: u64,
    },
    BackupCommand {
        request_id: u64,
        command: crate::proto::BackupCommand,
    },
    ChatLogin {
        request_id: u64,
    },
    ExportPdf {
        request_id: u64,
    },
    CheckUpdate {
        request_id: u64,
    },
    NasBackup {
        request_id: u64,
    },
    ApplyUpdate {
        request_id: u64,
    },
    DownloadUpdate {
        request_id: u64,
    },
    CancelDownload,
    GetUiConfig {
        request_id: u64,
    },
    CanvasOverview {
        request_id: u64,
        w: i32,
        h: i32,
        action: crate::proto::CanvasAction,
    },
}

/// proto 里的枚举字段是 i32; 转成 typed 枚举, 未知编号按解码错误处理。
fn proto_enum<T: TryFrom<i32>>(value: i32, name: &str) -> Result<T, FrameError> {
    T::try_from(value).map_err(|_| FrameError::Decode(format!("未知的 {name} 取值: {value}")))
}

fn panel_input_from_frame(frame: Frame) -> Result<PanelInput, FrameError> {
    if frame.protocol_version != 0 && frame.protocol_version != PROTOCOL_VERSION {
        return Err(FrameError::Decode(format!(
            "不兼容的协议版本 {}",
            frame.protocol_version
        )));
    }
    match frame.body {
        Some(crate::proto::frame::Body::GetSettingsRequest(_)) => Ok(PanelInput::GetSettings {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::SetSetting(req)) => Ok(PanelInput::SetSetting {
            request_id: frame.request_id,
            key: req.key,
            value: req.value.unwrap_or_default(),
        }),
        Some(crate::proto::frame::Body::ListPagesRequest(_)) => Ok(PanelInput::ListPages {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::PageThumbnailsRequest(req)) => {
            Ok(PanelInput::PageThumbnails {
                request_id: frame.request_id,
                ids: req.ids,
                max_size: req.max_size,
            })
        }
        Some(crate::proto::frame::Body::PageOpRequest(req)) => Ok(PanelInput::PageOp {
            request_id: frame.request_id,
            request: req,
        }),
        Some(crate::proto::frame::Body::GetBubblesRequest(_)) => Ok(PanelInput::GetBubbles {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::NavigateToPageRequest(req)) => {
            Ok(PanelInput::NavigateToPage {
                screen_id: req.screen_id,
            })
        }
        Some(crate::proto::frame::Body::HotkeyCommand(req)) => {
            Ok(PanelInput::Hotkey { key: req.key })
        }
        Some(crate::proto::frame::Body::OpenUrlCommand(req)) => {
            Ok(PanelInput::OpenUrl { url: req.url })
        }
        Some(crate::proto::frame::Body::FlushBubblesRequest(_)) => Ok(PanelInput::FlushBubbles {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::AppVersionRequest(_)) => Ok(PanelInput::AppVersion {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::CanvasOverviewRequest(req)) => {
            Ok(PanelInput::CanvasOverview {
                request_id: frame.request_id,
                w: req.w,
                h: req.h,
                action: proto_enum(req.action, "CanvasAction")?,
            })
        }
        Some(crate::proto::frame::Body::BackupCommandRequest(req)) => {
            Ok(PanelInput::BackupCommand {
                request_id: frame.request_id,
                command: proto_enum(req.command, "BackupCommand")?,
            })
        }
        Some(crate::proto::frame::Body::ChatLoginRequest(_)) => Ok(PanelInput::ChatLogin {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::ExportPdfRequest(_)) => Ok(PanelInput::ExportPdf {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::CheckUpdateRequest(_)) => Ok(PanelInput::CheckUpdate {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::NasBackupRequest(_)) => Ok(PanelInput::NasBackup {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::ApplyUpdateRequest(_)) => Ok(PanelInput::ApplyUpdate {
            request_id: frame.request_id,
        }),
        Some(crate::proto::frame::Body::DownloadUpdateRequest(_)) => {
            Ok(PanelInput::DownloadUpdate {
                request_id: frame.request_id,
            })
        }
        Some(crate::proto::frame::Body::CancelDownloadRequest(_)) => Ok(PanelInput::CancelDownload),
        Some(crate::proto::frame::Body::UiConfigRequest(_)) => Ok(PanelInput::GetUiConfig {
            request_id: frame.request_id,
        }),
        _ => Err(FrameError::Decode("面板管道不支持该 Frame".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pb_bytes(request_id: u64) -> Vec<u8> {
        let frame = Frame {
            protocol_version: PROTOCOL_VERSION,
            request_id,
            body: Some(crate::proto::frame::Body::GetSettingsRequest(
                crate::proto::GetSettingsRequest {},
            )),
        };
        let mut out = PB_MAGIC.to_vec();
        out.extend_from_slice(&crate::encode_frame(&frame));
        out
    }

    #[test]
    fn requires_magic() {
        let mut decoder = PanelDecoder::new();
        assert!(decoder.feed(b"{\"type\":\"getSettings\"}\n").is_err());
    }

    #[test]
    fn magic_and_partial_frame() {
        let bytes = pb_bytes(7);
        let split = PB_MAGIC.len() + 2;
        let mut decoder = PanelDecoder::new();
        assert!(decoder.feed(&bytes[..split]).unwrap().is_empty());
        let lines = decoder.feed(&bytes[split..]).unwrap();
        assert_eq!(lines.len(), 1);
        let PanelInput::GetSettings { request_id } = &lines[0] else {
            panic!("expected GetSettings");
        };
        assert_eq!(*request_id, 7);
    }

    #[test]
    fn typed_set_setting_decodes() {
        let mut frame = crate::frame(9);
        frame.body = Some(crate::proto::frame::Body::SetSetting(
            crate::proto::SetSetting {
                key: "grid".to_string(),
                value: Some(crate::proto::SettingValue {
                    value: Some(crate::proto::setting_value::Value::BoolValue(true)),
                }),
            },
        ));
        let mut bytes = PB_MAGIC.to_vec();
        bytes.extend_from_slice(&crate::encode_frame(&frame));
        let inputs = PanelDecoder::new().feed(&bytes).unwrap();
        let PanelInput::SetSetting {
            request_id,
            key,
            value,
        } = &inputs[0]
        else {
            panic!("expected SetSetting");
        };
        assert_eq!(*request_id, 9);
        assert_eq!(key, "grid");
        assert!(matches!(
            value.value,
            Some(crate::proto::setting_value::Value::BoolValue(true))
        ));
    }

    #[test]
    fn ui_config_request_decodes() {
        // Windows 面板连上管道后的第一帧就是 uiConfig(见 main.bridge.dart 的
        // onConnected); 之前解码器没接通这个分支, 面板表现为"未连接到主程序"。
        let mut frame = crate::frame(11);
        frame.body = Some(crate::proto::frame::Body::UiConfigRequest(
            crate::proto::UiConfigRequest {
                panel_protocol_version: PROTOCOL_VERSION,
            },
        ));
        let mut bytes = PB_MAGIC.to_vec();
        bytes.extend_from_slice(&crate::encode_frame(&frame));
        let inputs = PanelDecoder::new().feed(&bytes).unwrap();
        assert!(matches!(&inputs[0], PanelInput::GetUiConfig { request_id } if *request_id == 11));
    }

    #[test]
    fn every_request_body_maps_to_panel_input() {
        // 面板发来的每种 typed 请求都必须有解码分支; 漏一个就会让面板断连重试。
        use crate::proto;
        let bodies = vec![
            proto::frame::Body::GetSettingsRequest(Default::default()),
            proto::frame::Body::SetSetting(proto::SetSetting {
                key: "grid".into(),
                value: None,
            }),
            proto::frame::Body::ListPagesRequest(Default::default()),
            proto::frame::Body::PageThumbnailsRequest(proto::PageThumbnailsRequest {
                ids: vec![1],
                max_size: 64,
            }),
            proto::frame::Body::PageOpRequest(proto::PageOpRequest {
                kind: "delete".into(),
                ..Default::default()
            }),
            proto::frame::Body::GetBubblesRequest(Default::default()),
            proto::frame::Body::NavigateToPageRequest(proto::NavigateToPageRequest {
                screen_id: 3,
            }),
            proto::frame::Body::HotkeyCommand(proto::HotkeyCommand { key: "Z".into() }),
            proto::frame::Body::OpenUrlCommand(proto::OpenUrlCommand {
                url: "https://example.com".into(),
            }),
            proto::frame::Body::FlushBubblesRequest(Default::default()),
            proto::frame::Body::AppVersionRequest(Default::default()),
            proto::frame::Body::CanvasOverviewRequest(proto::CanvasOverviewRequest {
                w: 800,
                h: 600,
                action: proto::CanvasAction::CanvasCurrent as i32,
            }),
            proto::frame::Body::BackupCommandRequest(proto::BackupCommandRequest {
                command: proto::BackupCommand::BackupNow as i32,
            }),
            proto::frame::Body::ChatLoginRequest(Default::default()),
            proto::frame::Body::ExportPdfRequest(Default::default()),
            proto::frame::Body::CheckUpdateRequest(Default::default()),
            proto::frame::Body::NasBackupRequest(Default::default()),
            proto::frame::Body::ApplyUpdateRequest(Default::default()),
            proto::frame::Body::DownloadUpdateRequest(Default::default()),
            proto::frame::Body::CancelDownloadRequest(Default::default()),
            proto::frame::Body::UiConfigRequest(proto::UiConfigRequest {
                panel_protocol_version: PROTOCOL_VERSION,
            }),
        ];
        for body in bodies {
            let mut frame = crate::frame(1);
            frame.body = Some(body);
            assert!(
                panel_input_from_frame(frame).is_ok(),
                "面板请求缺少解码分支"
            );
        }
    }

    #[test]
    fn magic_only_primes_decoder() {
        // process_download_update 在下载中新建解码器"偷看"取消帧: 连接开头的
        // magic 已被主解码器吃掉, 新解码器必须先单独喂 magic 才能解后续帧。
        let mut decoder = PanelDecoder::new();
        assert!(decoder.feed(PB_MAGIC).unwrap().is_empty());

        let mut frame = crate::frame(5);
        frame.body = Some(crate::proto::frame::Body::CancelDownloadRequest(
            crate::proto::CancelDownloadRequest {},
        ));
        let inputs = decoder.feed(&crate::encode_frame(&frame)).unwrap();
        assert!(matches!(inputs.first(), Some(PanelInput::CancelDownload)));
    }

    #[test]
    fn bad_version_rejected() {
        let mut frame = Frame {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            body: Some(crate::proto::frame::Body::GetSettingsRequest(
                crate::proto::GetSettingsRequest {},
            )),
        };
        frame.protocol_version = 99;
        let mut bytes = PB_MAGIC.to_vec();
        bytes.extend_from_slice(&crate::encode_frame(&frame));
        let mut decoder = PanelDecoder::new();
        assert!(decoder.feed(&bytes).is_err());
    }
}

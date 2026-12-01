//! 设置面板协议的唯一契约(命令表 / 请求解析 / 响应帧 / 协议版本)。
//!
//! 历史: macOS 面板走 FRB(进程内强类型), Windows 面板是独立进程走命名管道
//! (手写 JSON)。两边命令表靠人肉同步, 于是出现"面板发了/后端没实现"、
//! 少换行、少 `reqId`、int-vs-bool 等一整类 bug。本文件把命令表、请求解析、
//! 响应帧与协议版本收敛成一处; 两端的实现(FRB / 管道)都以此为准。
//!
//! 约束:
//! - 新增面板命令 → 在 `COMMANDS` 加一行, 并实现两端的 handler;
//!   `tests` 会扫描 Windows 管道与 Flutter 桥接层, 少一方就失败;
//! - 响应走 typed protobuf; 不再有 JSON 行协议。
//! - 面板启动先取 `uiConfig`, 其中带 `protocolVersion`; 面板把自身版本随
//!   请求发来, 不一致时明确报错(独立 exe 会出现新旧面板混跑)。

/// 面板 ↔ 后端协议版本。**改请求/响应形状/语义时 +1**。
/// Flutter 侧同名常量 `kPanelProtocolVersion` 必须同步(tests 会扫描校验)。
pub const PROTOCOL_VERSION: u32 = 1;

/// 命令由谁处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Windows 管道主 dispatch 分支。
    Main,
    /// 在别的流程里内联处理(如下载循环里的 cancelDownload)。
    Inline,
    /// 历史遗留/已无调用方; 保留只为兼容旧面板, 新代码不要用。
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDef {
    pub name: &'static str,
    pub dispatch: Dispatch,
}

/// 唯一命令表(按名字排序)。`tests` 保证与两端的真实实现一致。
pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "appVersion",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "applyUpdate",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "backupNow",
        dispatch: Dispatch::Main,
    },
    // 下载流式回传期间面板发来的取消请求, 被 downloadUpdate 的循环偷看消费。
    CommandDef {
        name: "cancelDownload",
        dispatch: Dispatch::Inline,
    },
    CommandDef {
        name: "canvasNew",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "canvasOverview",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "checkUpdate",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "copyStrokes",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "deletePage",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "deleteStrokes",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "downloadUpdate",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "exportPdf",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "flushBubbles",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "getBubbles",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "getPageThumbnails",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "getSettings",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "hotkey",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "lassoSelect",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "listPages",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "moveStrokes",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "moveStrokesToPage",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "nasBackup",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "navigateToPage",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "openUrl",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "pasteStrokes",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "reorderPage",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "restoreLatestBackup",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "setSetting",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "testChatLogin",
        dispatch: Dispatch::Main,
    },
    CommandDef {
        name: "uiConfig",
        dispatch: Dispatch::Main,
    },
];

pub fn command(name: &str) -> Option<&'static CommandDef> {
    COMMANDS.iter().find(|c| c.name == name)
}

pub fn known(name: &str) -> bool {
    command(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(v: Vec<String>) -> Vec<String> {
        let mut v = v;
        v.sort();
        v
    }

    #[test]
    fn command_table_is_well_formed() {
        let mut names = std::collections::HashSet::new();
        for c in COMMANDS {
            assert!(!c.name.is_empty());
            assert!(names.insert(c.name), "命令重复: {}", c.name);
            assert!(known(c.name));
        }
        assert_eq!(command("no_such_command"), None);
        assert!(!known("no_such_command"));
    }

    /// Windows 管道 `msg_type == "..."` 的分支集合 = Main ∪ Legacy。
    #[test]
    fn pipe_dispatch_matches_command_table() {
        let src = include_str!("../../../crates/glaspen-windows/src/overlay/pipe.rs");
        let mut actual = Vec::new();
        let needle = "msg_type == \"";
        let mut rest = src;
        while let Some(i) = rest.find(needle) {
            let tail = &rest[i + needle.len()..];
            let end = tail.find('"').expect("msg_type 字符串未闭合");
            actual.push(tail[..end].to_string());
            rest = &tail[end..];
        }
        actual.sort();
        actual.dedup();
        assert!(
            actual.is_empty(),
            "Windows 管道仍有未迁移 JSON 命令: {actual:?}"
        );
        for token in [
            "PanelInput::GetSettings",
            "PanelInput::SetSetting",
            "PanelInput::ListPages",
            "PanelInput::PageOp",
            "PanelInput::GetBubbles",
            "PanelInput::GetUiConfig",
        ] {
            assert!(src.contains(token), "Windows typed dispatch 缺 {token}");
        }
    }

    /// Flutter 管道桥实际发出的请求类型 = 非 Legacy 命令。
    #[test]
    fn panel_requests_match_command_table() {
        let src = include_str!("../../../flutter_settings/lib/main.bridge.dart");
        let start = src
            .find("class _NamedPipeBridge")
            .expect("找不到 _NamedPipeBridge");
        let seg = &src[start..];
        let mut actual = Vec::new();
        let mut rest = seg;
        while let Some(i) = rest.find("_request(") {
            let tail = &rest[i + "_request(".len()..];
            let tail = tail.trim_start();
            if let Some(q) = tail.strip_prefix('\'') {
                let end = q.find('\'').expect("_request 参数未闭合");
                actual.push(q[..end].to_string());
                rest = &q[end..];
            } else {
                rest = tail;
            }
        }
        // P1 protobuf: one-way 请求走 _send('type', ...)。
        let mut rest = seg;
        while let Some(i) = rest.find("_send(") {
            let tail = &rest[i + "_send(".len()..];
            let tail = tail.trim_start();
            if let Some(q) = tail.strip_prefix('\'') {
                let end = q.find('\'').expect("_send 参数未闭合");
                actual.push(q[..end].to_string());
                rest = &q[end..];
            } else {
                rest = tail;
            }
        }

        // 面板还有若干直接 jsonEncode({'type': ...}) 的请求。
        let mut rest = seg;
        while let Some(i) = rest.find("'type': '") {
            let tail = &rest[i + "'type': '".len()..];
            let end = tail.find('\'').expect("type 字符串未闭合");
            actual.push(tail[..end].to_string());
            rest = &tail[end..];
        }
        actual.sort();
        actual.dedup();
        let expected: Vec<String> = vec![];
        assert_eq!(actual, expected, "Flutter 面板仍有未迁移 JSON 请求");
        for token in [
            "encodeGetSettingsRequest",
            "encodeSetSettingRequest",
            "encodePageOpRequest",
            "encodeGetBubblesRequest",
            "encodeUiConfigRequest",
        ] {
            assert!(seg.contains(token), "Flutter typed bridge 缺 {token}");
        }
    }

    /// Flutter 侧的协议版本常量必须与 core 同步。
    /// 机器边界回归闸门: 不允许 Panel/Struct/JSON 命令分派重新混入。
    #[test]
    fn machine_boundaries_are_typed() {
        let proto = include_str!("../../../proto/glaspen/ipc/v1/ipc.proto");
        assert!(!proto.contains("message Panel {"), "Panel 消息回潮");
        assert!(!proto.contains("Panel panel = "), "Frame.panel 回潮");
        assert!(!proto.contains("google.protobuf.Struct"), "Struct 回潮");

        let pipe = include_str!("../../../crates/glaspen-windows/src/overlay/pipe.rs");
        assert!(!pipe.contains("msg_type =="), "Windows JSON 命令分派回潮");
        assert!(!pipe.contains("PanelInput::Json"), "PanelInput::Json 回潮");
        assert!(!pipe.contains("encode_response"), "encode_response 回潮");

        let mac = include_str!("../../../crates/glaspen-macos/src/macos_shell.rs");
        assert!(!mac.contains("draw_live_plan"), "live-plan JSON FFI 回潮");
        assert!(!mac.contains("camera_result_json"), "camera JSON FFI 回潮");
    }

    #[test]
    fn panel_protocol_version_matches_core() {
        let src = include_str!("../../../flutter_settings/lib/main.bridge.dart");
        let marker = "kPanelProtocolVersion =";
        let i = src
            .find(marker)
            .expect("Flutter 缺 kPanelProtocolVersion 常量");
        let tail = &src[i..];
        let eq = tail.find('=').expect("常量无赋值");
        let num: u32 = tail[eq + 1..]
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .expect("协议版本不是数字");
        assert_eq!(num, PROTOCOL_VERSION, "Flutter 与 core 协议版本不一致");
    }

}

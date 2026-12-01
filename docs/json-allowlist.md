# JSON 例外清单

glaspen2 自有运行时边界使用 typed Rust/protobuf，不再用 JSON 传数据。
本文件列出唯一允许的 JSON 例外；CI 门 `scripts/check-json-allowlist.sh`
会扫描并阻止新增。

## 允许

### 1. 第三方 API（无法单方面修改）

- `crates/glaspen-core/src/update.rs`：GitHub Releases API
- `chat/src/auth.rs`：聊天后端登录 HTTP 契约
- `crates/glaspen-core/src/ocr.rs`：OCR 服务 HTTP 契约

这些端点保持 JSON；若服务端后续提供 protobuf/gRPC，可再迁移。

### 2. 一次性旧数据迁移（只读）

- `crates/glaspen-core/src/db.rs`：v5 把 `user_settings.shortcuts` JSON 拆成
  `shortcuts` 表；迁移后删除旧行。
- `crates/glaspen-core/src/export/bubbles.rs`：v4 把旧
  `bubble_messages.strokes_json` 转成 protobuf BLOB；迁移后删除旧表。

新写入/读取路径都不再使用 JSON。

### 3. Rust 单元测试

以下文件的 `serde_json` 仅位于 `#[cfg(test)]` 中（golden/形状测试）：

- `crates/glaspen-core/src/settings.rs`
- `crates/glaspen-core/src/settings_form.rs`
- `crates/glaspen-core/src/settings_apply.rs`
- `crates/glaspen-core/src/settings_snapshot.rs`
- `crates/glaspen-core/src/ui.rs`

### 4. Flutter 框架产物

- `flutter_settings/lib/l10n/*.arb`：Flutter gen-l10n 的输入格式
- `flutter_settings/macos/Runner/Assets.xcassets/*/Contents.json`：Xcode 资源清单
- `flutter_settings/lib/src/proto/glaspen/ipc/v1/ipc.pbjson.dart`：protobuf 生成的描述符
- `flutter_settings/lib/src/rust/frb_generated*.dart`：FRB 生成的序列化代码
- `flutter_settings/lib/main.dart` 的 `dart:convert` 仅用于 base64 图片解码

### 5. 测试夹具

- `flutter_settings/test/fixtures/*.json`：面板 schema 固定样例

## 禁止

- 自有 IPC/FFI/面板协议中的 JSON
- 自有 DB 新字段中的 JSON 文本
- 面板业务代码中的 `jsonEncode` / `jsonDecode`
- 新增 tracked `.json` 文件（除上面列出的分类）

运行：

```bash
bash scripts/check-json-allowlist.sh
```

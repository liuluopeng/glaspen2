# NAS / 数字孪生 protobuf 对接文档

> 2026-12-02 · glaspen2 0.8.x
>
> NAS 同步只使用 gRPC + protobuf，不再使用 JSON 请求/响应，也不再上传 SQLite 文件。
> 本文是 NAS（axum/tonic 服务端）实现 TwinSync 的对接说明。
> 旧 HTTP 文件上传 + JSON 应答只保留历史兼容，glaspen2 不再调用。

## 1. 客户端行为

- 入口：设置 → 数据 → NAS 备份 → 立即备份（或后台每秒版本检测）。
- 客户端 API：`glaspen_core::viewer_sync::sync_full()`，返回 typed `SyncStats`，不再返回 JSON 文本。
- 传输：gRPC unary `glaspen.view.v1.TwinSync/Sync`。
- 鉴权：复用「涂鸦身份」JWT，放在 gRPC metadata：

```text
authorization: Bearer <token>
```

- 收到 `UNAUTHENTICATED` 时客户端清空本地 token，下一轮重新登录。
- 地址解析顺序：
  1. `GLASPEN_VIEWER_GRPC_ENDPOINT`
  2. `GLASPEN_CHAT_ENDPOINT`
  3. 由 NAS/chat HTTP 地址推导：23001 -> 50053，23000 -> 50051，其余端口直传，默认 50051。
- 未配置 gRPC 时返回结构化失败，不阻断涂鸦。

## 2. 唯一协议文件

`proto/glaspen/view/v1/sync.proto`：

```proto
syntax = "proto3";
package glaspen.view.v1;

service TwinSync {
  rpc Sync(SyncRequest) returns (SyncReply);
}

message SyncRequest {
  string device_uuid = 1;
  bool full_catalog = 2;
  repeated CatalogPage catalog = 3;
  repeated PagePayload pages = 4;
  optional CanvasPayload canvas = 5;
}

message CatalogPage {
  int64 page_id = 1;
  int32 w = 2;
  int32 h = 3;
  int64 order_index = 4;
  double created_at = 5;
  bool edited = 6;
  int64 stroke_count = 7;
}

message PagePayload {
  int64 page_id = 1;
  int32 w = 2;
  int32 h = 3;
  int64 order_index = 4;
  double created_at = 5;
  bool edited = 6;
  int64 stroke_count = 7;
  repeated StrokePayload strokes = 8;
}

message CanvasPayload { repeated StrokePayload strokes = 1; }

message StrokePayload {
  int64 stroke_id = 1;
  repeated double color = 2;
  double width_scale = 3;
  repeated StrokePoint points = 4;
}

message StrokePoint {
  double x = 1;
  double y = 2;
  double w = 3;
  double t = 4;
}

message SyncReply {
  bool ok = 1;
  string error = 2;
  int64 pages = 3;
  int64 strokes = 4;
  int64 page_count = 5;
  int64 stroke_count = 6;
  int64 canvas_stroke_count = 7;
}
```

字段号永不复用；新增字段只追加。

## 3. 同步语义

1. catalog：`full_catalog = true` + 全部页元数据。服务端用它处理新增、重排、删除页（以 `device_uuid` 为命名空间）。
2. 页：每批最多 4 页，`PagePayload.strokes` 是该页全量笔迹；服务端按 `page_id` 整体替换该页镜像。
3. 无限画布：`canvas.strokes` 是无限画布全量笔迹；整体替换。
4. 全部 RPC 成功后才推进客户端版本；失败下一轮重推（服务端必须幂等）。
5. 本地 SQLite 仍是唯一源，NAS 只是镜像；NAS 不可用不影响涂鸦。

## 4. 服务端实现清单（axum + tonic）

1. 在 NAS workspace 加入 `sync.proto`，用 `tonic-build` 生成 `TwinSyncServer`。
2. 把 service 挂到 gRPC 端口 50051/50053（可单独 `tonic::transport::Server`，也可 merge 到 axum）。
3. 实现 `Sync`：
   - 从 metadata 取 `authorization: Bearer ...` 并校验 JWT；
   - 校验 `device_uuid` 非空且 token subject 允许该设备；
   - 在一个 Postgres 事务里写镜像表；
   - 返回 typed `SyncReply`；失败返回 gRPC status：UNAUTHENTICATED / INVALID_ARGUMENT / INTERNAL；
   - 不返回 JSON body。

建议镜像表：

```sql
CREATE TABLE IF NOT EXISTS glaspen_twin_devices (
  device_uuid TEXT PRIMARY KEY,
  label TEXT,
  first_seen_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS glaspen_twin_pages (
  device_uuid TEXT NOT NULL REFERENCES glaspen_twin_devices(device_uuid),
  page_id BIGINT NOT NULL,
  w INT NOT NULL, h INT NOT NULL,
  order_index BIGINT NOT NULL,
  created_at DOUBLE PRECISION NOT NULL,
  edited BOOLEAN NOT NULL,
  stroke_count BIGINT NOT NULL,
  PRIMARY KEY (device_uuid, page_id)
);

CREATE TABLE IF NOT EXISTS glaspen_twin_strokes (
  device_uuid TEXT NOT NULL,
  page_id BIGINT,             -- NULL = 无限画布
  stroke_id BIGINT NOT NULL,
  color DOUBLE PRECISION[] NOT NULL,
  width_scale DOUBLE PRECISION NOT NULL,
  PRIMARY KEY (device_uuid, page_id, stroke_id)
);

CREATE TABLE IF NOT EXISTS glaspen_twin_points (
  device_uuid TEXT NOT NULL,
  page_id BIGINT,             -- NULL = 无限画布
  stroke_id BIGINT NOT NULL,
  seq INT NOT NULL,
  x DOUBLE PRECISION NOT NULL, y DOUBLE PRECISION NOT NULL,
  w DOUBLE PRECISION NOT NULL, t DOUBLE PRECISION NOT NULL,
  PRIMARY KEY (device_uuid, page_id, stroke_id, seq)
);
```

`full_catalog = true` 时删除该设备不在 catalog 中的旧页/旧笔迹；`canvas` 出现时整体替换无限画布笔迹。

## 5. 旧接口处理

- `POST /api/glaspen/backups`（SQLite 文件上传 + JSON 应答）已不再被 glaspen2 调用；可保留只读兼容或下线。
- 不再新增 JSON 请求/响应；若必须保留 HTTP，请使用 `Content-Type: application/x-protobuf` + 同一 `SyncRequest/SyncReply` protobuf body。

## 6. 联调验收

1. 启动 NAS gRPC（示例 50053），设置 `GLASPEN_VIEWER_GRPC_ENDPOINT=http://<nas>:50053`。
2. 客户端配置涂鸦身份后点「立即备份」。
3. 检查：
   - NAS 收到一次 `TwinSync.Sync`，catalog 页数 = 客户端页数；
   - 修改一页笔迹，下一次同步只推变化页；
   - 删除一页，catalog 同步后 NAS 镜像页消失；
   - 无限画布新增一笔，`canvas_stroke_count` 增加；
   - 断网/无 token 时只返回错误，不影响本地涂鸦。
4. 服务端日志只记录 device_uuid 哈希/页数/笔数，不记录 JWT 原文。

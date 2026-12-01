# NAS 备份契约（历史）

> **已迁移**：2026-12-02 起 glaspen2 的 NAS/数字孪生同步使用 gRPC + protobuf，
> 不再使用 JSON 请求/响应，也不再上传 SQLite 文件。
>
> 当前对接文档见 [nas-protobuf-contract.md](./nas-protobuf-contract.md)。

本文件仅保留历史入口；旧 `POST /api/glaspen/backups` 文件上传 + JSON 应答
不再被客户端调用。

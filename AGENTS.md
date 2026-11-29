# AGENTS.md — glaspen2 仓库规则(任何 AI 助手均应遵守)

## Git 纪律:每次修改都提交到本地

- **每完成一处修改(功能点/修复/重构/微调),立即提交到本地 git**,不要攒着不提交
- 提交前先 `git status --short` 检查改动范围,**只提交与本次修改相关的文件**
- 提交粒度:一个功能点或一次修复 = 一个 commit;连续的小调整(调参数、改文案)可合并为一次
- commit message 用中文,格式:
  - `feat: 描述`(新功能)/ `fix: 描述`(修复)/ `refactor: 描述`(重构)
  - `perf: 描述`(性能)/ `chore: 描述`(构建/配置)/ `docs: 描述`(文档)
- message 简洁但说清做了什么,例如 `fix: 菜单颜色项在浅色模式下不可见`、
  `perf: 落笔时的 edited 标记改后台写`
- **未经用户明确指令,绝不 push 到 GitHub**(包括任何分支、哪怕"顺手"):
  commit 只进本地库;用户说"推送/ push"时,推完必须用 `git ls-remote`
  验证远端确实到位(退出码会被管道吞掉,别信 `| tail` 的判断)
- 大改动(重命名、跨文件重构)前先提交当前基线,便于回滚

## 构建与调试命令(FVM)

- **日常命令用 justfile**(`just` / `just --list`):`just build` / `run` /
  `run-debug`(Debug JIT)/ `test` / `test-chat` / `analyze` / `codegen`
  (FRB 生成+自动 build)/ `codegen-rescue`(frb_generated 编不过的自救)/
  `lint`(全量自检)/ `dmg`。下文的裸命令是 justfile 背后的细节。
- **Flutter 一律用 `fvm flutter ...`**(本机 Flutter 由 fvm 管理,裸 `flutter` 版本可能不对):
  - `fvm flutter analyze`(在 `flutter_settings/` 下跑,查 Dart 错误)
  - `fvm flutter run -d macos` 不用于主程序;调试 Dart 侧用
    `GLASPEN2_FLUTTER_CONFIG=Debug cargo run`(Debug 的 App.framework 走 JIT,
    可被 flutter attach;默认 Release 是 AOT)
- **Rust/整体构建**:`cargo build`(build.rs 会自动:swiftc 编译 macOS Swift 原生层 →
  fvm 构建 Flutter macos-framework → 链接);运行:`cargo run`
- **protoc(prost/tonic 生成代码的依赖)**:`chat/build.rs` 与
  `crates/glaspen-ipc/build.rs` 需要它;缺了会报 `Could not find protoc`。
  macOS 用 `brew install protobuf`;Windows 本机没有全局安装时,把 protoc 解压到
  `.tools/protoc/`(gitignore 已忽略),再在不入库的 `.cargo/config.toml` 写
  `[env] PROTOC = { value = ".tools/protoc/bin/protoc.exe", relative = true }`。
- **测试**:`cargo test`(根壳 + core + windows)、
  `cargo test --workspace --exclude glaspen2_installer`(全可移植仓)、
  `cargo test -p glaspen-chat`(聊天协议层)
- **FRB 改了 Rust API 后**:`cd flutter_settings && flutter_rust_bridge_codegen generate`,
  然后**必须 `cargo build`**(build.rs 监视生成的 Dart,会重建 framework;
  不重建就会运行时报 "Content hash … different from Rust side",面板全挂)
- **frb_generated.rs 编不过时直接删掉它再 codegen**(改 api.rs 加/改参数后
  旧生成文件引用旧签名, cargo check 必挂——这是鸡生蛋, 不要手补生成文件:
  `rm src/frb_generated.rs && cd flutter_settings && flutter_rust_bridge_codegen generate`,
  codegen 从 api.rs 现算一份全新无错的, 省掉手工对齐 SSE 编解码的功夫)
- **lint**:`sh scripts/lint.sh`;打包:`sh scripts/build-dmg.sh`

## 日志(tracing, 全仓统一)

- **Rust 侧一律 `tracing::info!/warn!/error!/debug!`**,别再写 eprintln/println
  (原生层 NSLog 保留,不桥接)。输出走 stderr + **按天滚动文件层**
  `~/Library/Logs/glaspen2/glaspen2.log.<日期>`(Windows 在
  `%LOCALAPPDATA%/glaspen2/logs/`;Finder 启动看不到 stderr,文件是唯一现场,
  见 src/logging.rs),格式 = 时间 级别 目标 消息
  (target = 模块路径,消息里不用再带 `[db]` `[pdf]` 这类前缀)
- panic 崩溃自动写 `glaspen2-crash-*.log` 到同一目录(保留最近 10 份);
  只覆盖 Rust panic,原生 NSException/段错误走系统崩溃报告
- 过滤优先级:`RUST_LOG`(标准 EnvFilter 语法,如 `RUST_LOG=glaspen_core=debug`)>
  `GLASPEN2_DB_LOG=1`(兼容旧开关,映射到 debug)>
  默认 `info` —— **db 的 CRUD 日志是 debug 级,默认静默**(反色模式下
  日志滚进可见终端会自激送帧,见 dblog! 宏注释);目录可用
  `GLASPEN2_LOG_DIR` 覆盖(测试/排障)
- subscriber 初始化在 `src/main.rs`(updater 子进程之前)

## 架构总览(当前状态)

Cargo workspace 多 crate 结构(`crates/` 下为核心、Windows、macOS 三个 crate):

```
┌─ macOS 主程序 glaspen2(根 crate = 壳)───────────────────────────────┐
│                                                                      │
│  原生层  crates/glaspen-macos/swift/*.swift(Swift; 应用层 ObjC 已清零)          │
│   build.rs: swiftc 编译/归档; Bridging.h+rust_ffi.h = C ABI 边界      │
│   迁移状态见 docs/swift-migration-plan.md(应用层 ObjC 清零)        │
│   ├ CGEventTap(挂主 runloop):笔/鼠标/键盘/滚轮事件统一入口           │
│   │   ├ 笔: modeler_begin/move/end → cairo 实时画 → 抬笔 commit      │
│   │   ├ 热键: ⌘⌃` / ⌘⌃1、⌥⌘↑/↓ 整页翻页(setIsVisible 系统动效)      │
│   │   │       ⌘⌃R GIF、⌘⌃2 草稿、⌘⌃3 直发、⌘⌃X 飘渺、⌘⌃V 直通        │
│   │   └ 飘渺模式: 隐藏/重现笔迹 = setIsVisible(窗口级系统动效)        │
│   ├ 覆盖层窗口(笔迹 layer + 网格 + 磨砂玻璃)+ 菜单栏(NSStatusItem)  │
│   │   └ 菜单图标: attributedTitle + NSTextAttachment(image 不渲染)   │
│   ├ C ABI: glaspen2_macos_*(settings_json / set_setting / 导出…)    │
│   └ main.rs(壳) / crates/glaspen-macos/src/entry.rs(入口分发)         │
│                                                                      │
│  crates/glaspen-core(共享核心, 平台无关)──────────────────────────── │
│   ├ lib.rs      Stroke / STROKES / TEST_LOCK + tokio runtime()       │
│   ├ modeler.rs  ink-stroke-modeler(平滑/预测/橡皮)                   │
│   ├ cairo_dl.rs 动态加载 libcairo(无链接依赖)                        │
│   ├ db.rs       SQLite: screens/strokes/points(软删)/缩略图缓存/     │
│   │              user_settings(键值设置);无限画布独立存储             │
│   ├ export/     FFI 大本营(拆分子模块):                              │
│   │   ├ mod.rs     绘图与模型器 FFI/描边/镜头/设置持久化/开机自启      │
│   │   ├ pages.rs   活页本:页管理/新建守卫/导航/列表/画布模式           │
│   │   ├ chat_glue.rs ⌘⌃2 草稿、⌘⌃3 直发、ShareInk 共享上行、涂鸦身份   │
│   │   ├ media.rs   文件导出:XOJ/PNG/SVG/GIF/PDF                      │
│   │   └ thumbs.rs  缩略图渲染缓存与画布总览载荷                        │
│   ├ api.rs? 不在这里 —— FRB 面板 API(api.rs)留在根 crate:           │
│   │   yaml/生成代码/链接参数零改动; 通过根的再导出用 crate::db 等旧路径│
│   └ update.rs / updater.rs  GitHub 检查更新 / 自更新帮手              │
│                                                                      │
│  crates/glaspen-windows  Windows 覆盖层(Win32 窗口/笔输入/托盘/管道服务)│
│   └ 非 Windows 平台编译为空壳; 菜单项与 macOS 共用 core platform_menu │
└──────────┬──────────────────────────────┬────────────────────────────┘
           │ FRB(DynamicLibrary.process,  │ │ tonic gRPC(客户端)
           │  同进程直调, api.rs 在根)     │ │ 127.0.0.1:50051
           ▼                              ▼ │(GLASPEN_CHAT_ENDPOINT)
┌─ flutter_settings 设置面板 ─┐   ┌─ axum(kongde 生态, 独立工程)─────┐
│ 默认 2 tabs: 设置 / 活页本   │   │ ChatStore: AppendMessages(⌘⌃3)  │
│ + 自由涂鸦 tab(开关,默认关) │   │            DraftInk(⌘⌃2 草稿)   │
│ + 共享画布开关(活页本内,    │   │            ShareInk(共享画布上行)│
│   仅集成开时可见)            │   │ /api/user/login、/api/chat/ink-route│
└─────────────────────────────┘   └───────────────────────────────────┘

┌─ chat/ = glaspen-chat crate(gRPC 客户端,glaspen2 的全部"后端交互")─┐
│  pb/           proto 生成(build.rs 监视 proto 文件)                  │
│  auth.rs       登录换 token(ureq, 自签放行)+ 内存缓存 + 失效        │
│  draft.rs      ⌘⌃2 草稿通道(DraftInk 客户端流)                      │
│  canvas.rs     共享画布上行(ShareInk 客户端流, tab 生命周期)          │
│  lib.rs        Sink(⌘⌃3 直发 AppendMessages)+ mock 模式              │
└──────────────────────────────────────────────────────────────────────┘
proto/glaspen/chat/v1/chat.proto = 与 axum 的唯一协议契约(演进规则见
docs/axum-chat-store.md §4: 字段号永不复用, axum 侧为源头, 整文件复制回来)
```

### 数据流速记

- **一笔的旅程**:pen 事件(event tap)→ `glaspen2_modeler_begin/move/end`
  (Rust, 写 DB)→ 抬笔 `glaspen2_modeler_commit_to_strokes`(平滑点列进
  STROKES)→ **钩子扇出**:`ink_draft_on_stroke_committed`(⌘⌃2 草稿流)+
  `ink_share_on_stroke_committed`(共享上行)
- **设置项**:Dart `setSetting(key, json)` → FRB → Swift(SettingsDispatcher)
  `glaspen2_macos_set_setting` → 按 key 分派到 `gl_settings_set_*` + 落
  `user_settings` 表 → 启动时按同序恢复。**新增设置键三处同步**:Swift
  handler、`api.rs Settings`(from_json)、Dart(`_settingsToMap` + 界面)
- **翻页**:整页翻转,动效 = `[g_window setIsVisible:]` 系统动效
  (`page_flip_swap`,参数不可调,勿改成手写 alpha 动画)

## 铁律:聊天/共享是增强功能,不登录不影响涂鸦

- **glaspen2 的核心是涂鸦工具**:笔迹本地绘制、本地保存,永不依赖 axum
  / kongde 存在。任何聊天/共享/身份功能出问题(未连接、登录失败、被拒)
  一律**静默降级 + stderr**,绝不阻断涂鸦、不弹错误打断书写
- **总开关 `g_chat_integration` / 面板「启用手写消息与共享」默认关**:
  关 = ⌘⌃2/⌘⌃3 热键直通(不劫持)、登录与共享 tab 收起。新加集成功能
  必须挂在这个开关下面;用户可见文案不得出现 kongde/NAS 等内部名
- gRPC 调用不允许在主线程阻塞(key-down 路径只做非阻塞 push;
  阻塞等待一律 dispatch 到后台队列)

## 踩坑记录(都是真踩过的,别再踩)

- **显示器重开会先报默认分辨率再协商**(2026-10: monitors 上电瞬间
  NSScreen 报 1920x1080,协商完才回 3440x1440):重配置通知成串到达,
  **必须防抖**(2.5s,稳定后才处理),否则每个瞬态分辨率都凭空建一页
  ——库里曾积累 71 页 1920x1080。**防抖到期必须重读真实几何,不能照搬
  pending**(2026-10-22: 协商回原值的事件触发早退、pending 留着瞬态值,
  到期把正常屏幕强改 1920, 锁屏唤醒即中招);早退前也要刷新 pending。
  同时,**core 建页/切页只切
  current_screen_id,STROKES 内存是 shell 的责任**:切页后必须
  `load_strokes_for_screen(当前页)` 再 rebuild,否则旧页内容被画到
  新页上(表现为"相邻两页内容重复/翻页像只翻了一部分")。
- **(历史)build.rs 必须监视 parts/*.m**:拆分时代子文件是 #include 文本包含,
  cargo 只认 rerun-if-changed——漏监视时改子文件不会重编,ObjC 改动
  静默失效。现已无 parts/,build.rs 监视 `crates/glaspen-macos/swift/`。
- **FRB content hash 不一致**(面板初始化全挂):Dart 与 Rust 两侧生成
  代码不同步。codegen 后必须 `cargo build`;build.rs 已监视
  `flutter_settings/lib/src/rust/`,别删那几行 rerun-if-changed
- **chat/build.rs 必须监视 proto**(`rerun-if-changed=../proto/...`):
  否则 proto 变了绑定不重生,运行时才炸
- **`NSMenuItem.image` 在新版系统菜单不渲染**:菜单图标一律用
  `attributedTitle` + `NSTextAttachment` 内嵌图(照
  `gl_color_item_text` / `gl_width_item_text` 的模式)
- **窗口动效只能用 setIsVisible**(`[g_window setIsVisible:NO/YES]`,
  系统内置不可调参);别用 NSAnimationContext 手写 alpha——用户已明确
  否掉过一次。渐隐到渐显的间隔保持最小(dispatch_async 一个 tick)
- **最高层全屏窗口必须 setIgnoresMouseEvents:YES**(晾衣架 v0 血泪:
  hitTest:nil 做局部穿透实测劫持整只鼠标, 点击全面失灵)——这类窗口
  当纯像素用, 点击/悬停交互一律走 event tap(全局可见, 返回 NULL 消费、
  返回 event 放行), 不依赖 WindowServer 的点击路由
- **位图上下文**:设过 `rep.size` 后 CTM 已自带点→像素缩放,再手动
  `CGContextScaleCTM` 会双重放大画出界(全透明);小形状先描 halo 再
  fill 会被 halo 洗白——顺序:halo → fill → 细描边
- **`glaspen2_macos_set_setting` 的 JSON 标量解析**必须带
  `NSJSONReadingFragmentsAllowed`,否则每个设置都静默变成 false/0
- **主线程锁序**:STROKES/INK_DRAFT/CANVAS 等全局锁不做嵌套获取;
  提交钩子在放掉 STROKES 锁之后才调扇出钩子
- **(历史)ObjC 函数定义顺序**:C99 隐式声明是错误——被后文引用的 static 函数
  需要前向声明(文件头有 decl 区;迁移期经验,Swift 无此问题)
- **测试零副作用**(2026-10: 桌面 62 份诡异 PDF):无断言的冒烟测试直调
  真实导出函数, 每次 cargo test 都把开发库整本导出到桌面(Dart wire
  测试经 FRB 同样泄漏过, 两路齐发)。手动冒烟一律 `#[ignore]` +
  `-- --ignored`;取证靠 mtime × git commit 秒级对齐。复盘见
  `docs/pdf-mystery.md`

## 开发一个新功能的流程

### 0. 起手
- `git status --short` 应只有预期改动;大功能开分支 `git switch -c feat/xxx`
- 先判断改哪一层:

| 层 | 位置 | 说明 |
|---|---|---|
| Swift 交互层 | `crates/glaspen-macos/swift/` | 事件/窗口/菜单/系统动效 |
| Rust 核心 | `crates/glaspen-core/src/`(lib/db/modeler/state) | 数据模型/SQLite/平滑 |
| FFI 面 | `crates/glaspen-core/src/export/` | Swift ↔ Rust 的一切入口(mod.rs+pages/chat_glue/media/thumbs) |
| 面板桥 | `src/api.rs`(+ FRB codegen) | 设置面板 ↔ Rust |
| 聊天协议 | `chat/` + `proto/glaspen/chat/v1/chat.proto` | 与 axum 的一切交互 |
| 面板 UI | `flutter_settings/lib/main.dart` | 4 个 tab |

### 1. 改 Rust / Swift
- Swift 或 Rust 改完 `cargo build`——build.rs 会先编 Swift,**Swift 报错时
  整个 build 挂**,从 stderr 里找 `swift/<file>.swift:N` 行号
- 改了 FRB 面(api.rs 的 `#[frb]` 函数或 Settings 结构)→ codegen → build

### 2. 改 proto(与 axum 的协议)
- 只追加:新 RPC/新消息/新 oneof 分支,字段号永不复用
- `chat/build.rs` 会自动重生成;`cargo test -p glaspen-chat` 有往返测试
- 更新对应 docs 文档 + proto 头部变更记录

### 3. 改设置面板(Dart)
- 新设置项 = Swift 设置分派分支 + `api.rs Settings` 字段 + Dart UI 三处
  同步;`cd flutter_settings && fvm flutter analyze` 过了再提交
- 改了 `#[frb]` API 记得 codegen(`flutter_rust_bridge_codegen generate`,
  在 `flutter_settings/` 下跑)

### 4. 提交前自检
- `cargo build`(必须过,含 Swift 编译)
- `cargo test`(全仓)+ `cargo test -p glaspen-chat`
- `cd flutter_settings && fvm flutter analyze`(0 error/warning)
- 手测主路径:涂鸦、翻页(淡入淡出)、⌘⌃2/⌘⌃3(集成开时)、设置面板 4 tab

### 5. 提交
- `git status --short` → 只 add 相关文件 → 中文 message → 不 push
- mock 说明:`GLASPEN_CHAT_MOCK` 未配置时,聊天/共享走模拟(stderr 打印
  帧摘要);真连用 `GLASPEN_CHAT_MOCK=0 GLASPEN_CHAT_ENDPOINT=...`;
  测试依赖默认 mock,别在环境里永久 export

## 目录速查

| 路径 | 内容 |
|---|---|
| `crates/glaspen-macos/swift/` | macOS 全部原生层(Swift;应用层 ObjC 已清零);按 App/Menu/Input/Surface/Settings/Features/Diagnostics 分目录, 规则见目录内 README |
| `src/*.rs` | 壳:FRB 面(api.rs)/入口/C ABI 链接 |
| `crates/glaspen-core/` | 共享核心(存储/模型/导出/更新) |
| `crates/glaspen-windows/` | Windows 覆盖层(Win32/笔输入/管道) |
| `chat/` | glaspen-chat:gRPC 客户端 + proto 生成 + mock |
| `proto/glaspen/chat/v1/chat.proto` | 与 axum 的协议契约(唯一) |
| `flutter_settings/` | 设置面板(Flutter;macOS 走 FRB,Windows 走命名管道) |
| `docs/` | axum-chat-store / ink-draft-grpc / canvas-share-grpc / grpc-auth 等;`duplication-backlog.md` = 跨平台重复实现清单(带 ID/状态/进度,改动前先看);`swift-migration-plan.md` = ObjC→Swift 渐进迁移台账(开始前先看) |
| `installer/` `scripts/` | 打包(DMG/安装器)与构建辅助(lipo-shim 等) |

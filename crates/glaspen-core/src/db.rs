// ---------------------------------------------------------------------------
// Shared across both platforms
// ---------------------------------------------------------------------------

pub struct StrokeData {
    pub id: i64,
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub width_scale: f64,
    pub points: Vec<(f64, f64, f64, f64)>, // (x, y, width, relative_time)
}

pub fn db_path() -> std::path::PathBuf {
    // 调试/测试用:GLASPEN2_DB_PATH=/tmp/x.db 指定库文件,
    // 虚拟笔性能剖析、迁移试验等场景就不会写进真实数据。
    if let Some(p) = std::env::var_os("GLASPEN2_DB_PATH") {
        return std::path::PathBuf::from(p);
    }

    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let exe_dir = exe.parent().unwrap_or_else(|| std::path::Path::new("."));

    // Windows: cargo 构建产物(target/debug、target/release)里的数据库会被
    // cargo clean 连锅端掉。dev/本地构建改用固定的 %LOCALAPPDATA%\glaspen2\
    // glaspen2-dev.db(与 macOS dev 的隔离原则一致),首次运行把 target 里的
    // 旧库整体搬过去。安装版 exe 不在 target 下,维持 exe 同目录不变。
    #[cfg(target_os = "windows")]
    if exe_dir
        .ancestors()
        .any(|a| a.file_name() == Some(std::ffi::OsStr::new("target")))
        && let Some(app_data) = windows_app_data_dir()
    {
        let new_path = app_data.join("glaspen2-dev.db");
        let legacy = exe_dir.join("glaspen2.db");
        migrate_legacy_db(&legacy, &new_path);
        return new_path;
    }

    let is_bundled = exe_dir
        .ancestors()
        .any(|a| a.join("Contents").join("Info.plist").exists());

    // 非 bundled(dev cargo run)也用稳定的库路径: 曾经放在 exe 同目录
    // (target/debug/), 一次 cargo clean 就把整个开发库连备份清掉了。
    // dev 库与安装版隔离(glaspen2-dev.db), 但路径不再随构建产物消失。
    if !is_bundled && let Some(app_support) = app_support_dir() {
        std::fs::create_dir_all(&app_support).ok();
        return app_support.join("glaspen2-dev.db");
    }

    if is_bundled && let Some(app_support) = app_support_dir() {
        std::fs::create_dir_all(&app_support).ok();
        return app_support.join("glaspen2.db");
    }

    exe_dir.join("glaspen2.db")
}

fn app_support_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").ok()?;
        Some(
            std::path::PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("glaspen2"),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn windows_app_data_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| {
        let dir = std::path::PathBuf::from(base).join("glaspen2");
        std::fs::create_dir_all(&dir).ok();
        dir
    })
}

/// target 里的旧库首次遇到持久位置时整体搬过去(.db + -wal + -shm)。
/// 持久位置已存在则一律以它为准,不用 target 里的旧数据覆盖。
#[cfg(target_os = "windows")]
fn migrate_legacy_db(legacy: &std::path::Path, new_path: &std::path::Path) {
    if !legacy.exists() || new_path.exists() {
        return;
    }
    if std::fs::copy(legacy, new_path).is_ok() {
        for suffix in ["-wal", "-shm"] {
            let mut src_name = legacy.as_os_str().to_os_string();
            src_name.push(suffix);
            let src = std::path::PathBuf::from(src_name);
            if src.exists() {
                let mut dst_name = new_path.as_os_str().to_os_string();
                dst_name.push(suffix);
                let _ = std::fs::copy(&src, std::path::PathBuf::from(dst_name));
            }
        }
        tracing::info!(
            "已迁移开发库 {} -> {}",
            legacy.display(),
            new_path.display()
        );
    }
}

fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// 诊断日志:全部 CRUD 一行一条,走 stderr(与 NSLog 的 [pen]/[ethereal]
/// 同一流,cargo run 终端里按时间顺序交错可见)。只加在公开包装函数上,
/// 测试用的 `_with` 变体不打,免得 cargo test 输出刷屏。
macro_rules! dblog {
    ($($arg:tt)*) => {
        // debug 级: 默认静默(反色模式下 DB 日志滚进可见终端会自激送帧)。
        // 排查时 GLASPEN2_DB_LOG=1(subscriber 映射到 debug)或 RUST_LOG=debug。
        // 无分号: 宏常用于 match 臂的表达位置。
        tracing::debug!($($arg)*)
    };
}

// ---------------------------------------------------------------------------
// async sqlx (all platforms — the module itself is platform-agnostic;
// gating it to macOS/Windows broke Linux CI compilation of `pub use platform::*`)
// ---------------------------------------------------------------------------
mod platform {
    use crate::state;
    use sqlx::{Acquire, Connection, Row, SqliteConnection, SqlitePool};
    use std::collections::HashMap;
    use std::sync::OnceLock;

    use super::{StrokeData, db_path, now_f64};

    static DB: OnceLock<SqlitePool> = OnceLock::new();

    /// 当前 schema 版本。**任何改变表结构的改动都要 +1**, 并在 `migrate_with`
    /// 里补一段迁移。
    ///
    /// 两个作用: 旧版程序打开新版写过的库时直接拒绝(而不是按旧 schema 读写出
    /// 错、把数据写坏); 迁移失败时定位到底停在哪一版。
    pub(crate) const SCHEMA_VERSION: i32 = 5;

    /// 全局库是否已初始化(测试:FFI 层测试需要一次性初始化全局 DB)
    #[cfg(test)]
    pub(crate) fn is_init() -> bool {
        DB.get().is_some()
    }

    pub async fn init() {
        let path = db_path();
        dblog!("库文件: {}", path.display());
        let pool = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                // WAL + synchronous=NORMAL: commits don't fsync on every
                // write, so the per-stroke begin INSERT (running on the main
                // thread via block_on) no longer hitches pen-down.
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                // 缩略图/OCR/备份与落笔共用一把 SQLite 写锁: 没有 busy_timeout
                // 时并发写会立刻 SQLITE_BUSY, 于是整笔点被静默丢掉。
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await
        .expect("Failed to open glaspen2.db");

        // 迁移前先留一份完整备份(VACUUM INTO 生成一致的独立库文件)。
        // 迁移本身是加列/建表, 但一旦中途遇到磁盘/权限问题, 有备份才能
        // 让用户回去; 旧版程序打开新库会被拒, 备份同时也是降级通道。
        if let Err(e) = backup_before_migration(&pool, &path).await {
            panic!("[glaspen2] 数据库迁移前备份失败, 已中止启动:\n{e}");
        }

        if let Err(e) = migrate_with(&pool).await {
            // 迁移失败绝不能带着半个 schema 继续跑: 报清楚原因并中止启动,
            // 用户至少知道该从哪个备份恢复, 而不是用着用着丢数据。
            panic!("[glaspen2] 数据库迁移失败, 已中止启动:\n{e}");
        }

        apply_defaults(&pool).await;
        // 旧 Windows 库里的 camelCase 设置键并到规范键(跨平台备份可互换的前提)。
        migrate_setting_keys(&pool).await;

        // 规模日志: 页数/笔迹数一眼可见, "全新的数据库"一类问题当场暴露
        let (screens, strokes): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM screens WHERE deleted_at IS NULL), \
                    (SELECT COUNT(*) FROM strokes WHERE deleted_at IS NULL)",
        )
        .fetch_one(&pool)
        .await
        .unwrap_or((0, 0));
        dblog!("现有 {screens} 页 / {strokes} 笔");

        DB.set(pool).ok();
        tracing::info!("DB initialized at {}", path.display());
    }

    /// 在给定连接(通常是迁移事务)上执行一条语句。
    ///
    /// 迁移统一走事务(见 `migrate_with`), 所以这里接 `&mut SqliteConnection`
    /// 而不是池 —— 事务内的 DDL、`PRAGMA table_info` 与版本号写入必须落在
    /// **同一条连接**上, 否则彼此看不到、也回滚不到一起。
    async fn exec(conn: &mut SqliteConnection, sql: &str) -> Result<(), String> {
        sqlx::query(sql)
            .execute(&mut *conn)
            .await
            .map(|_| ())
            .map_err(|e| {
                format!(
                    "{e}\n  SQL: {}",
                    sql.split_whitespace().collect::<Vec<_>>().join(" ")
                )
            })
    }

    /// Windows 上刚被 SQLite 写过(或刚打开校验过)的文件, rename 可能撞上
    /// 短暂的共享冲突(os error 32/33): 句柄释放与磁盘刷写不在同一时刻,
    /// 杀毒/索引器也可能正在扫描新落盘的备份。POSIX 语义下 rename 不受
    /// 打开句柄影响, macOS 从不报错, 所以在非 Windows 上只试一次。
    /// 重试耗尽仍失败就返回最后一次错误, 调用方照旧中止启动(安全网优先)。
    async fn rename_with_retry(
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> std::io::Result<()> {
        #[cfg(windows)]
        const ATTEMPTS: usize = 40; // 40 × 50ms = 最多等 2s
        #[cfg(not(windows))]
        const ATTEMPTS: usize = 1;

        let mut last = None;
        for attempt in 0..ATTEMPTS {
            match std::fs::rename(from, to) {
                Ok(()) => {
                    if attempt > 0 {
                        tracing::debug!(
                            "备份 rename 第 {} 次尝试才成功(Windows 短暂共享冲突)",
                            attempt + 1
                        );
                    }
                    return Ok(());
                }
                Err(e) => {
                    last = Some(e);
                    if attempt + 1 < ATTEMPTS {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        Err(last.expect("rename 至少尝试过一次"))
    }

    /// 迁移前备份: 仅当库里确实有表(有数据可保护)且 schema 版本落后于本程序时执行。
    ///
    /// 写入顺序 = 临时文件 → `VACUUM INTO` → `quick_check` + 版本号校验 →
    /// 原子 rename。**不能**直接写最终文件名: 中途失败(磁盘满/被中断)会留下
    /// 一个截断的 `before-vN`, 而只看"文件是否存在"的旧逻辑下次启动会以为
    /// 备份还在、跳过重做 —— 安全网就永久缺了一角。已存在的备份同样先校验:
    /// 坏了就挪到 `.corrupt-<时间戳>` 后重新生成一份。
    pub(crate) async fn backup_before_migration(
        pool: &SqlitePool,
        path: &std::path::Path,
    ) -> Result<(), String> {
        let version: i32 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(pool)
            .await
            .map_err(|e| format!("读取 schema 版本失败: {e}"))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        // 只有"真正含表"的库才值得备份。不能只看文件大小: 新建库在
        // `journal_mode=WAL` 时就会写出非空头部, 但没有任何表 —— 这时
        // 既没有可备份的数据, 更不该因为"校验不过"而中止启动。
        let tables: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'")
                .fetch_one(pool)
                .await
                .map_err(|e| format!("读取库结构失败(无法确认是否需要迁移前备份): {e}"))?;
        if tables == 0 {
            dblog!("空库无需迁移前备份: {}", path.display());
            return Ok(());
        }
        let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let bak = path.with_file_name(format!("glaspen2.db.before-v{version}"));

        if bak.exists() {
            match validate_backup_file(&bak, version).await {
                Ok(()) => {
                    dblog!("迁移前备份已存在且校验通过: {}", bak.display());
                    prune_old_backups(dir, BACKUP_KEEP);
                    return Ok(());
                }
                Err(e) => {
                    // 坏备份不能挡住新备份: 挪走留证(挪不动就直接删, 但一定重做)
                    let quarantine = path.with_file_name(format!(
                        "glaspen2.db.before-v{version}.corrupt-{}",
                        now_f64() as i64
                    ));
                    match rename_with_retry(&bak, &quarantine).await {
                        Ok(()) => tracing::warn!(
                            "旧迁移备份校验失败({e}), 已移到 {} 并重新生成",
                            quarantine.display()
                        ),
                        Err(re) => {
                            let _ = std::fs::remove_file(&bak);
                            tracing::warn!(
                                "旧迁移备份校验失败({e}), 移走也失败({re}), 已直接删除并重新生成"
                            );
                        }
                    }
                }
            }
        }

        // 临时文件与最终文件同目录 ⇒ 同一文件系统 ⇒ rename 是原子的
        let tmp = path.with_file_name(format!(
            "glaspen2.db.before-v{version}.tmp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        let escaped = tmp.to_string_lossy().replace('\'', "''");
        if let Err(e) = sqlx::query(&format!("VACUUM INTO '{escaped}'"))
            .execute(pool)
            .await
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("VACUUM INTO {} 失败: {e}", tmp.display()));
        }
        if let Err(e) = validate_backup_file(&tmp, version).await {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "迁移前备份校验失败({e}), 已删除临时文件 —— 未对库做任何迁移"
            ));
        }
        if let Err(e) = rename_with_retry(&tmp, &bak).await {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("备份落盘失败({e}): {}", bak.display()));
        }
        let bytes = std::fs::metadata(&bak).map(|m| m.len()).unwrap_or(0);
        tracing::info!(
            "迁移前备份: {} (schema v{version}, {bytes} 字节)",
            bak.display()
        );
        prune_old_backups(dir, BACKUP_KEEP);
        Ok(())
    }

    /// 迁移前备份保留份数(只留最近几份, 防止每个 schema 版本都永久多占一份库大小)。
    const BACKUP_KEEP: usize = 3;

    /// 校验一个 `.db` 是不是可用的迁移前备份: 能打开、结构完整、版本号对得上。
    /// 只读打开, 绝不改动备份文件本身。
    async fn validate_backup_file(
        path: &std::path::Path,
        expected_version: i32,
    ) -> Result<(), String> {
        // 用单条连接 + 显式 `close().await`, 而不是 SqlitePool:pool 的收尾是
        // 异步的, Windows 上句柄没真正释放时紧接着的 rename/remove 会报共享
        // 冲突(os error 32), 迁移前备份因此失败、启动中止。单连接 close 返回
        // 即代表句柄已关。
        let mut conn = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .read_only(true),
        )
        .await
        .map_err(|e| format!("打开备份失败: {e}"))?;
        let result = async {
            let check: String = sqlx::query_scalar("PRAGMA quick_check")
                .fetch_one(&mut conn)
                .await
                .map_err(|e| format!("quick_check 失败: {e}"))?;
            if check != "ok" {
                return Err(format!("quick_check 未通过: {check}"));
            }
            let found: i32 = sqlx::query_scalar("PRAGMA user_version")
                .fetch_one(&mut conn)
                .await
                .map_err(|e| format!("读取备份版本失败: {e}"))?;
            if found != expected_version {
                return Err(format!("备份版本 v{found} ≠ 期望 v{expected_version}"));
            }
            let tables: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|e| format!("读取备份表数失败: {e}"))?;
            if tables == 0 {
                return Err("备份里没有任何表".to_string());
            }
            Ok(())
        }
        .await;
        let _ = conn.close().await;
        result
    }

    /// 迁移前备份保留策略: 只保留最近 `keep` 份 `glaspen2.db.before-vN`。
    /// 严格按文件名匹配(不碰 `.tmp-`/`.corrupt-`/用户其它文件), 失败只记日志。
    pub(crate) fn prune_old_backups(dir: &std::path::Path, keep: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut backups: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix("glaspen2.db.before-v") else {
                continue;
            };
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            backups.push((
                meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                entry.path(),
            ));
        }
        if backups.len() <= keep {
            return;
        }
        backups.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        for (_, old) in backups.into_iter().skip(keep) {
            match std::fs::remove_file(&old) {
                Ok(()) => tracing::info!("清理旧迁移备份: {}", old.display()),
                Err(e) => tracing::warn!("清理旧迁移备份失败 {}: {e}", old.display()),
            }
        }
    }

    /// 退出前把 WAL 合并回主库: 更新器的数据库快照只拷 `.db`, 不 checkpoint
    /// 会漏掉最近落笔(WAL 里的页)。
    pub async fn checkpoint() {
        if let Some(pool) = DB.get() {
            match sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
                .execute(pool)
                .await
            {
                Ok(_) => dblog!("WAL checkpoint(TRUNCATE) 完成"),
                Err(e) => tracing::warn!("WAL checkpoint 失败: {e}"),
            }
        }
    }

    /// v5 迁移: 把 `user_settings.shortcuts` 的 JSON 对象拆成 shortcuts 表。
    /// 只在一次性迁移里读取旧 JSON; 迁移后删除该 user_settings 行。
    async fn migrate_shortcuts_table(conn: &mut SqliteConnection) -> Result<(), String> {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT value FROM user_settings WHERE key = 'shortcuts'")
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| format!("读取旧快捷键失败: {e}"))?;
        let Some(raw) = raw else {
            return Ok(());
        };
        let map: std::collections::BTreeMap<String, String> = match serde_json::from_str(&raw) {
            Ok(serde_json::Value::Object(obj)) => obj
                .into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect(),
            _ => std::collections::BTreeMap::new(),
        };
        for (action, chord) in map {
            sqlx::query(
                "INSERT INTO shortcuts (action, chord) VALUES (?1, ?2)
                 ON CONFLICT(action) DO UPDATE SET chord = excluded.chord",
            )
            .bind(action)
            .bind(chord)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("迁移快捷键失败: {e}"))?;
        }
        sqlx::query("DELETE FROM user_settings WHERE key = 'shortcuts'")
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("删除旧快捷键 JSON 失败: {e}"))?;
        Ok(())
    }

    /// v4 迁移: 把旧 `bubble_messages.strokes_json` 原地转成 `strokes_pb` BLOB。
    /// 只在这里读取旧 JSON; 完成后旧表被删除, 新写入/读取都不再经过 JSON。
    async fn migrate_bubble_messages_to_pb(conn: &mut SqliteConnection) -> Result<(), String> {
        let cols = sqlx::query("PRAGMA table_info(bubble_messages)")
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| format!("读取 bubble_messages 表结构失败: {e}"))?;
        let names: Vec<String> = cols
            .iter()
            .filter_map(|r| r.try_get::<String, _>("name").ok())
            .collect();
        if !names.iter().any(|n| n == "strokes_json") {
            return Ok(());
        }
        if names.iter().any(|n| n == "strokes_pb") {
            return exec(conn, "ALTER TABLE bubble_messages DROP COLUMN strokes_json").await;
        }
        exec(
            conn,
            "ALTER TABLE bubble_messages RENAME TO bubble_messages_json_v3",
        )
        .await?;
        exec(
            conn,
            "CREATE TABLE bubble_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                device TEXT NOT NULL,
                ts_ms INTEGER NOT NULL,
                strokes_pb BLOB NOT NULL
            )",
        )
        .await?;
        let rows = sqlx::query_as::<_, (i64, String, i64, String)>(
            "SELECT id, device, ts_ms, strokes_json FROM bubble_messages_json_v3 ORDER BY id",
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| format!("读取旧气泡消息失败: {e}"))?;
        for (id, device, ts_ms, json) in rows {
            let pb = crate::export::bubbles::legacy_strokes_json_to_pb(&json).unwrap_or_default();
            sqlx::query(
                "INSERT INTO bubble_messages (id, device, ts_ms, strokes_pb) VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(id)
            .bind(device)
            .bind(ts_ms)
            .bind(pb)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("迁移气泡消息 {id} 失败: {e}"))?;
        }
        exec(conn, "DROP TABLE bubble_messages_json_v3").await?;
        Ok(())
    }

    /// 加列迁移:先查 PRAGMA 再决定要不要 ALTER。
    ///
    /// 原来这些语句是 `ALTER TABLE ... .ok()`, 列已存在时确实要忽略, 但
    /// **真正的失败也被一起吞掉了** —— 结果是一个缺列的库继续跑, 直到某次
    /// 查询报错。现在只有"列已存在"会静默跳过, 别的错误一律上报。
    async fn add_column_if_missing(
        conn: &mut SqliteConnection,
        table: &str,
        column: &str,
        decl: &str,
    ) -> Result<(), String> {
        let rows = sqlx::query(&format!("PRAGMA table_info({table})"))
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| format!("读取 {table} 表结构失败: {e}"))?;
        let exists = rows.iter().any(|r| {
            r.try_get::<String, _>("name")
                .map(|n| n == column)
                .unwrap_or(false)
        });
        if exists {
            return Ok(());
        }
        exec(
            conn,
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
        )
        .await
    }

    /// 建表 + 迁移。拆出来是为了能在测试里对指定 pool 跑, 而不是只能走全局单例。
    ///
    /// 全部语句都是幂等的(`CREATE ... IF NOT EXISTS` / 加列前先查), 且**整体
    /// 在一个事务里**(`BEGIN IMMEDIATE`): SQLite 的 DDL 与 `PRAGMA user_version`
    /// 都参与事务, 中途任何一步失败都整体回滚 —— 不会留下"加了半套列、版本号
    /// 还是旧的"这种半迁移状态; 失败后下次启动从头重跑(幂等)。
    pub(crate) async fn migrate_with(pool: &SqlitePool) -> Result<(), String> {
        migrate_with_hook(pool, None).await
    }

    /// [`migrate_with`] 的可注入版本: `fail_at` 仅供测试制造中途失败以验证回滚。
    pub(crate) async fn migrate_with_hook(
        pool: &SqlitePool,
        fail_at: Option<usize>,
    ) -> Result<(), String> {
        let version: i32 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(pool)
            .await
            .map_err(|e| format!("读取 schema 版本失败: {e}"))?;
        if version > SCHEMA_VERSION {
            return Err(format!(
                "数据库 schema 版本为 {version}, 高于本程序支持的 {SCHEMA_VERSION} —— \
                 这份数据由更新版本的 glaspen2 写入, 请升级程序后再打开。\n  库文件: {}",
                db_path().display()
            ));
        }

        // BEGIN IMMEDIATE: 一开始就拿写锁, 避免"先读后写"到中途才因锁升级失败。
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| format!("开启迁移事务失败: {e}"))?;
        // 显式 rollback(而不是靠 Drop 的异步回滚), 让"回滚已完成"对调用方与测试都是确定的。
        match migrate_steps(&mut tx, version, fail_at).await {
            Ok(()) => tx
                .commit()
                .await
                .map_err(|e| format!("迁移事务提交失败: {e}")),
            Err(e) => {
                if let Err(re) = tx.rollback().await {
                    tracing::warn!("迁移回滚失败: {re}");
                }
                Err(e)
            }
        }
    }

    /// 迁移的全部步骤, 在 [`migrate_with_hook`] 开启的事务内执行。
    ///
    /// 只放幂等语句: 事务保证"全做或全不做", 幂等保证极端情况(提交前进程被杀,
    /// 重启后 WAL 恢复)下再跑一遍也不会出错。
    async fn migrate_steps(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        version: i32,
        fail_at: Option<usize>,
    ) -> Result<(), String> {
        for sql in [
            "CREATE TABLE IF NOT EXISTS screens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at REAL NOT NULL,
                screen_w INTEGER NOT NULL,
                screen_h INTEGER NOT NULL,
                edited INTEGER NOT NULL DEFAULT 0,
                order_index INTEGER NOT NULL DEFAULT 0
            )",
            "CREATE TABLE IF NOT EXISTS strokes (
                id INTEGER PRIMARY KEY,
                screen_id INTEGER NOT NULL REFERENCES screens(id),
                color_r REAL NOT NULL,
                color_g REAL NOT NULL,
                color_b REAL NOT NULL,
                width_scale REAL NOT NULL DEFAULT 1.0,
                created_at REAL NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS points (
                stroke_id INTEGER NOT NULL REFERENCES strokes(id),
                seq INTEGER NOT NULL,
                x REAL NOT NULL,
                y REAL NOT NULL,
                width REAL NOT NULL,
                t REAL NOT NULL DEFAULT 0.0,
                PRIMARY KEY (stroke_id, seq)
            )",
            "CREATE INDEX IF NOT EXISTS idx_strokes_screen ON strokes(screen_id)",
            // 无限画布模式:独立存储,与翻页模式完全分开。
            // 目前全局只有一个无限画布,故这两张表不再按页(screen_id)分组。
            "CREATE TABLE IF NOT EXISTS infinite_strokes (
                id INTEGER PRIMARY KEY,
                color_r REAL NOT NULL,
                color_g REAL NOT NULL,
                color_b REAL NOT NULL,
                width_scale REAL NOT NULL DEFAULT 1.0,
                created_at REAL NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS infinite_points (
                stroke_id INTEGER NOT NULL REFERENCES infinite_strokes(id),
                seq INTEGER NOT NULL,
                x REAL NOT NULL,
                y REAL NOT NULL,
                width REAL NOT NULL,
                t REAL NOT NULL DEFAULT 0.0,
                PRIMARY KEY (stroke_id, seq)
            )",
            "CREATE TABLE IF NOT EXISTS user_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
            // 快捷键绑定: 一行一个 action, 不再是 user_settings 里的 JSON 文本。
            "CREATE TABLE IF NOT EXISTS shortcuts (
                action TEXT PRIMARY KEY,
                chord TEXT NOT NULL
            )",
            // OCR 识别结果(axum PP-OCRv6 服务, docs/ocr-api.md):
            // 每页一条最新结果, 历史结果软删保留; boxes 表为将来
            // 带坐标的文本层预留(当前 HTTP API 只返回整页文本)。
            "CREATE TABLE IF NOT EXISTS ocr_results (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                screen_id INTEGER NOT NULL REFERENCES screens(id),
                full_text TEXT NOT NULL,
                created_at REAL NOT NULL,
                deleted_at REAL
            )",
            "CREATE TABLE IF NOT EXISTS ocr_boxes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                result_id INTEGER NOT NULL REFERENCES ocr_results(id),
                box_index INTEGER NOT NULL,
                text TEXT NOT NULL,
                x REAL NOT NULL, y REAL NOT NULL,
                w REAL NOT NULL, h REAL NOT NULL,
                confidence REAL NOT NULL DEFAULT 0.0
            )",
            "CREATE INDEX IF NOT EXISTS idx_ocr_results_screen ON ocr_results(screen_id)",
            // 缩略图缓存:渲染结果(PNG)按页存库,内容未变时直接复用,
            // 避免每次打开活页本都全量拉笔迹+渲染。新鲜度由
            // (stroke_count, max_stroke_id, outline, max_size) 四元组判定。
            "CREATE TABLE IF NOT EXISTS screen_thumbnails (
                screen_id INTEGER NOT NULL REFERENCES screens(id),
                max_size INTEGER NOT NULL,
                stroke_count INTEGER NOT NULL,
                max_stroke_id INTEGER NOT NULL,
                outline INTEGER NOT NULL DEFAULT 0,
                png BLOB NOT NULL,
                generated_at REAL NOT NULL,
                PRIMARY KEY (screen_id, max_size)
            )",
            // 气泡消息: 手写消息回顾的会话历史。strokes_json 与面板消费的
            // messages[].strokes 同构(rgb/w/g/pts 平铺), 整条消息一行, 不拆点表
            // —— 气泡是"回顾"载荷, 不需要按页/按笔查询。
            "CREATE TABLE IF NOT EXISTS bubble_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                device TEXT NOT NULL,
                ts_ms INTEGER NOT NULL,
                strokes_pb BLOB NOT NULL
            )",
        ] {
            exec(tx, sql).await?;
        }
        injected_failure(fail_at, 1)?;

        // v4: bubble_messages.strokes_json(文本) → strokes_pb(protobuf BLOB)。
        // 旧库一次性迁移后删除旧表; 新库建表时已经是 BLOB 列。
        migrate_bubble_messages_to_pb(tx).await?;
        migrate_shortcuts_table(tx).await?;

        // 历史迁移(老库缺这些列)。软删除:deleted_at 非 NULL 表示已删除
        // (不参与查询,可恢复);三张实体表各自记录,points/infinite_points
        // 跟随父级笔迹即可。
        add_column_if_missing(tx, "screens", "edited", "INTEGER NOT NULL DEFAULT 0").await?;
        add_column_if_missing(tx, "points", "t", "REAL NOT NULL DEFAULT 0.0").await?;
        add_column_if_missing(tx, "screens", "deleted_at", "REAL").await?;
        add_column_if_missing(tx, "strokes", "deleted_at", "REAL").await?;
        add_column_if_missing(tx, "infinite_strokes", "deleted_at", "REAL").await?;
        injected_failure(fail_at, 2)?;

        // 页序 v2: 活页本可重排/插页。回填 = id 序(与迁移前完全一致,
        // 老库行为零变化); 之后新页追加到全局序列末尾, 面板可调序。
        // 只有 **v2 之前** 的老库需要回填 —— 不再每次启动无条件 UPDATE:
        // 一旦将来 0 成为合法 order_index, 无条件 UPDATE 会在每次启动时
        // 把用户页序悄悄改回 id 序。
        add_column_if_missing(tx, "screens", "order_index", "INTEGER NOT NULL DEFAULT 0").await?;
        if version < 2 {
            sqlx::query("UPDATE screens SET order_index = id WHERE order_index = 0")
                .execute(&mut **tx)
                .await
                .map_err(|e| format!("回填 order_index 失败: {e}"))?;
        }
        injected_failure(fail_at, 3)?;

        // 注:旧版本曾在 screens 上存 per-page 镜头(pan_x/pan_y/zoom)。
        // 现在无限画布独立存储且全局只有一个画布,镜头改存 user_settings,
        // 这几列不再读写(旧库中残留的列保持不动,无副作用)。

        // 缩略图形态 v2:内容包围盒裁剪 → 整页等比(与统一卡片尺寸冲突,
        // 已放弃裁剪)。一次性清掉旧裁剪缓存, 标记防重跑(每次启动都走
        // 本函数, 不能无条件 DELETE 白费缓存)。
        let purged: Option<String> =
            sqlx::query_scalar("SELECT value FROM user_settings WHERE key = 'thumbs_purged_v2'")
                .fetch_optional(&mut **tx)
                .await
                .ok()
                .flatten();
        if purged.is_none() {
            sqlx::query("DELETE FROM screen_thumbnails")
                .execute(&mut **tx)
                .await
                .map_err(|e| format!("清理旧缩略图失败: {e}"))?;
            sqlx::query(
                "INSERT OR REPLACE INTO user_settings (key, value) VALUES ('thumbs_purged_v2', '1')",
            )
            .execute(&mut **tx)
            .await
            .map_err(|e| format!("写缩略图清理标记失败: {e}"))?;
            dblog!("缩略图缓存已一次性清理(裁剪 → 整页形态)");
        }
        injected_failure(fail_at, 4)?;

        // 版本号与建表/加列在同一个事务里提交: 要么全生效, 要么全回滚。
        sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .execute(&mut **tx)
            .await
            .map_err(|e| format!("写入 schema 版本失败: {e}"))?;
        Ok(())
    }

    /// 测试注入点: 让迁移在指定步骤后返回错误, 用于验证整体回滚。
    /// 生产路径传 `None`, 永远不触发。
    fn injected_failure(fail_at: Option<usize>, step: usize) -> Result<(), String> {
        match fail_at {
            Some(n) if n == step => Err(format!("测试注入失败: 迁移第 {step} 步")),
            _ => Ok(()),
        }
    }

    async fn apply_defaults(pool: &SqlitePool) {
        let defaults = [
            ("pen_r", "1.0"),
            ("pen_g", "0.0"),
            ("pen_b", "0.0"),
            ("width_scale", "1.0"),
            ("glass_alpha", "0"),
            ("glass_enabled", "0"),
        ];
        for &(key, val) in &defaults {
            sqlx::query("INSERT OR IGNORE INTO user_settings (key, value) VALUES (?1, ?2)")
                .bind(key)
                .bind(val)
                .execute(pool)
                .await
                .ok();
        }
    }

    pub async fn new_screen(screen_w: i32, screen_h: i32) {
        let pool = DB.get().expect("DB not initialized");
        let now = now_f64();
        match sqlx::query_scalar::<_, i64>(
            "INSERT INTO screens (created_at, screen_w, screen_h, order_index)              VALUES (?1, ?2, ?3,              COALESCE((SELECT MAX(order_index) FROM screens WHERE deleted_at IS NULL), 0) + 1)              RETURNING id",
        )
        .bind(now)
        .bind(screen_w)
        .bind(screen_h)
        .fetch_one(pool)
        .await
        {
            Ok(sid) => {
                state::set_current_screen_id(sid);
                dblog!("页+ id={sid} ({screen_w}x{screen_h})");
            }
            Err(e) => dblog!("ERR 新建页失败: {e}"),
        }
    }

    /// Begin a stroke in the DB. Returns the new stroke id (0 on failure).
    /// Routed by the current canvas kind: page mode writes to strokes (+ marks
    /// the page edited); infinite mode writes to the single infinite canvas.
    pub async fn begin_stroke(r: f64, g: f64, b: f64, width_scale: f64) -> i64 {
        use crate::state;
        let pool = DB.get().expect("DB not initialized");
        let now = now_f64();
        if state::canvas_kind() == state::CanvasKind::Infinite {
            let stroke_id = sqlx::query_scalar::<_, i64>(
                "INSERT INTO infinite_strokes (color_r, color_g, color_b, width_scale, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            )
            .bind(r)
            .bind(g)
            .bind(b)
            .bind(width_scale)
            .bind(now)
            .fetch_optional(pool)
            .await;
            return match stroke_id {
                Ok(Some(id)) => {
                    state::begin_pending(id, state::CanvasKind::Infinite);
                    dblog!("笔迹+ id={id} 画布=无限");
                    id
                }
                Ok(None) => {
                    dblog!("ERR 落笔 INSERT 无返回行 (无限)");
                    0
                }
                Err(e) => {
                    dblog!("ERR 落笔 INSERT 失败 (无限): {e}");
                    0
                }
            };
        }

        let screen_id = state::current_screen_id();
        let stroke_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO strokes (screen_id, color_r, color_g, color_b, width_scale, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id"
        ).bind(screen_id).bind(r).bind(g).bind(b).bind(width_scale).bind(now)
            .fetch_optional(pool).await;
        match stroke_id {
            Ok(Some(id)) => {
                state::begin_pending(id, state::CanvasKind::Page);
                dblog!("笔迹+ id={id} screen={screen_id}");
                // 标记"这页被编辑过"与笔画行无关, 没人需要它立刻可见 →
                // 后台写掉。原来紧跟 INSERT 同步跑, 落笔多付一整次 SQL 往返
                // (实测 pen_down 969µs, 其中约一半是这条 UPDATE)。
                crate::runtime().spawn(async move {
                    if let Some(pool) = DB.get() {
                        sqlx::query("UPDATE screens SET edited = 1 WHERE id = ?1")
                            .bind(screen_id)
                            .execute(pool)
                            .await
                            .ok();
                    }
                });
                id
            }
            Ok(None) => {
                dblog!("ERR 落笔 INSERT 无返回行 screen={screen_id}");
                0
            }
            Err(e) => {
                dblog!("ERR 落笔 INSERT 失败 screen={screen_id}: {e}");
                0
            }
        }
    }

    pub async fn end_stroke() {
        flush_pending().await;
    }

    async fn flush_pending() {
        // 先把上次写失败的笔迹补上(如果此时 DB 已恢复可用)。
        flush_retry_queue().await;

        use crate::state;
        let (stroke_id, kind, points) = match state::take_pending_bundle() {
            Some(b) => b,
            None => return,
        };
        if points.is_empty() {
            // 空笔迹:表行已建但一个点都没有 —— "幽灵落笔"(漏 UP、驱动
            // 抖动)的签名,诊断时必须可见。
            dblog!("点+ stroke={stroke_id} n=0 (空笔迹,仅表行)");
            return;
        }
        if DB.get().is_none() {
            tracing::error!(
                "flush stroke={stroke_id}: DB 未初始化, {} 个点转入重试队列",
                points.len()
            );
            state::push_retry(stroke_id, kind, points);
            return;
        }
        if let Err(e) = write_points(stroke_id, kind, &points).await {
            // 关键: 绝不带着半笔数据 commit, 也绝不只打 debug 日志后丢弃。
            tracing::error!(
                "flush stroke={stroke_id} 失败({e}), {} 个点转入重试队列",
                points.len()
            );
            state::push_retry(stroke_id, kind, points);
        }
    }

    /// 尝试补写重试队列。一次 flush 只重试到第一处失败为止,
    /// 避免磁盘持续故障时在抬笔路径上反复空转。
    async fn flush_retry_queue() {
        use crate::state;
        while let Some((stroke_id, kind, points)) = state::pop_retry() {
            if let Err(e) = write_points(stroke_id, kind, &points).await {
                tracing::error!("重试写 stroke={stroke_id} 仍失败: {e}");
                state::push_retry(stroke_id, kind, points);
                break;
            }
            tracing::info!("重试写 stroke={stroke_id} 成功 ({} 点)", points.len());
        }
    }

    /// 单笔点列写入: 分批多行 INSERT, 整笔一个事务。
    /// 任一批失败 → 回滚 → 返回 Err, 由调用方放入重试队列。
    async fn write_points(
        stroke_id: i64,
        kind: crate::state::CanvasKind,
        points: &[(f64, f64, f64, f64)],
    ) -> Result<(), String> {
        let pool = DB.get().ok_or_else(|| "DB 未初始化".to_string())?;
        let mut tx = pool.begin().await.map_err(|e| format!("开事务失败: {e}"))?;
        // Route by the kind recorded at stroke begin (NOT the current kind) so
        // an async pen-up flush can't land in a mode the user just switched to.
        let table = match kind {
            crate::state::CanvasKind::Infinite => "infinite_points",
            crate::state::CanvasKind::Page => "points",
        };
        const CHUNK: usize = 100; // 100 行 × 6 参数,远低于 SQLITE_MAX_VARIABLE_NUMBER
        let mut done = 0usize;
        while done < points.len() {
            let end = (done + CHUNK).min(points.len());
            let n = end - done;
            let mut sql = String::with_capacity(n * 48);
            sql.push_str("INSERT INTO ");
            sql.push_str(table);
            sql.push_str(" (stroke_id, seq, x, y, width, t) VALUES ");
            for k in 0..n {
                if k > 0 {
                    sql.push(',');
                }
                let b = k * 6;
                sql.push_str(&format!(
                    " (?{}, ?{}, ?{}, ?{}, ?{}, ?{})",
                    b + 1,
                    b + 2,
                    b + 3,
                    b + 4,
                    b + 5,
                    b + 6
                ));
            }
            let mut q = sqlx::query(&sql);
            for (j, &(x, y, w, t)) in points[done..end].iter().enumerate() {
                q = q
                    .bind(stroke_id)
                    .bind((done + j) as i64)
                    .bind(x)
                    .bind(y)
                    .bind(w)
                    .bind(t);
            }
            if let Err(e) = q.execute(&mut *tx).await {
                let _ = tx.rollback().await;
                return Err(format!("批量插入 行={done}: {e}"));
            }
            done = end;
        }
        tx.commit().await.map_err(|e| format!("提交失败: {e}"))?;
        dblog!("点+ stroke={stroke_id} n={} ({table})", points.len());
        Ok(())
    }

    pub fn end_stroke_spawned() {
        let rt = crate::runtime();
        // 后台任务由 tokio runtime 立即执行; JoinHandle 丢弃即分离,
        // 不是"绑定但从不运行"的 future, 故豁免该 lint。
        #[allow(clippy::let_underscore_future)]
        let _ = rt.spawn(async {
            flush_pending().await;
        });
    }

    /// 活页本末页 = 未删除页中 id 最大者(含空白页)。空库返回 None。
    /// "末页空白就不能再建空白页"的守卫与启动沿用末页都用它。
    pub async fn last_screen_id() -> Option<i64> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return None,
        };
        let r: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT MAX(id) FROM screens WHERE deleted_at IS NULL",
        )
        .fetch_one(pool)
        .await
        .ok()
        .flatten();
        dblog!("末页 id → {:?}", r);
        r
    }

    /// 软删活页本的所有空白页(没有任何未删除笔迹的页)。返回清理的页数。
    /// 启动时调用一次:配合"末页空白不能再建空白页"守卫,空白页只在
    /// 当前会话内瞬时存在,不会跨启动积累。
    pub async fn purge_blank_screens() -> u64 {
        let pool = match DB.get() {
            Some(p) => p,
            None => return 0,
        };
        match sqlx::query(
            "UPDATE screens SET deleted_at = ?1 \
             WHERE deleted_at IS NULL \
             AND NOT EXISTS (SELECT 1 FROM strokes \
                             WHERE strokes.screen_id = screens.id AND strokes.deleted_at IS NULL)",
        )
        .bind(now_f64())
        .execute(pool)
        .await
        {
            Ok(r) => {
                if r.rows_affected() > 0 {
                    dblog!("清理空白页 {} 页", r.rows_affected());
                }
                r.rows_affected()
            }
            Err(e) => {
                dblog!("ERR 清理空白页: {e}");
                0
            }
        }
    }

    /// 保存某页的 OCR 识别结果:软删该页旧结果后插入新结果(axum OCR 服务)。
    pub async fn save_ocr_result(screen_id: i64, full_text: &str) {
        let pool = match DB.get() {
            Some(p) => p,
            None => return,
        };
        let now = now_f64();
        if let Err(e) = sqlx::query(
            "UPDATE ocr_results SET deleted_at = ?2 WHERE screen_id = ?1 AND deleted_at IS NULL",
        )
        .bind(screen_id)
        .bind(now)
        .execute(pool)
        .await
        {
            dblog!("ERR OCR 旧结果软删 screen={screen_id}: {e}");
            return;
        }
        match sqlx::query(
            "INSERT INTO ocr_results (screen_id, full_text, created_at) VALUES (?1, ?2, ?3)",
        )
        .bind(screen_id)
        .bind(full_text)
        .bind(now)
        .execute(pool)
        .await
        {
            Ok(_) => dblog!("OCR存 screen={screen_id} 字数={}", full_text.len()),
            Err(e) => dblog!("ERR OCR 存结果 screen={screen_id}: {e}"),
        }
    }

    /// OCR 全文搜索: 返回匹配页 id(升序)。查询按子串匹配(LIKE)。
    pub async fn ocr_search_ids(query: &str) -> Vec<i64> {
        let Some(pool) = DB.get() else {
            return Vec::new();
        };
        if query.trim().is_empty() {
            return Vec::new();
        }
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT DISTINCT screen_id FROM ocr_results \
             WHERE deleted_at IS NULL AND full_text LIKE '%' || ?1 || '%' \
             ORDER BY screen_id",
        )
        .bind(query.trim())
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        dblog!("OCR搜索 {:?} → {} 页", query, r.len());
        r
    }

    /// 某页最新的 OCR 全文(未删除的最新一条);无则 None。
    pub async fn latest_ocr_text(screen_id: i64) -> Option<String> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return None,
        };
        let r = sqlx::query_scalar::<_, String>(
            "SELECT full_text FROM ocr_results              WHERE screen_id = ?1 AND deleted_at IS NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(screen_id)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);
        dblog!(
            "OCR读 screen={screen_id} → {}",
            r.as_ref()
                .map(|t| t.len())
                .map_or("无".into(), |n| format!("{n}字"))
        );
        r
    }

    /// 还没有 OCR 结果的页(未删除、有笔迹、无未删除 OCR 行),按 id 升序。
    /// 供 PDF 导出前的批量补全与启动 backfill 使用。
    pub async fn pages_missing_ocr() -> Vec<(i64, i32, i32)> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return Vec::new(),
        };
        let r = sqlx::query_as(
            "SELECT s.id, s.screen_w, s.screen_h FROM screens s              WHERE s.deleted_at IS NULL              AND EXISTS (SELECT 1 FROM strokes WHERE screen_id = s.id)              AND NOT EXISTS (SELECT 1 FROM ocr_results WHERE screen_id = s.id AND deleted_at IS NULL)              ORDER BY s.id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        dblog!("OCR缺页 → {} 页", r.len());
        r
    }

    /// 某页的尺寸(补占位页沿用当前页尺寸; OCR 渲染整页用)。
    pub async fn screen_dims(screen_id: i64) -> Option<(i32, i32)> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return None,
        };
        let r = sqlx::query_as("SELECT screen_w, screen_h FROM screens WHERE id = ?1")
            .bind(screen_id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        dblog!("页尺寸 {screen_id} → {:?}", r);
        r
    }

    pub async fn screen_has_strokes(screen_id: i64) -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM strokes WHERE screen_id = ?1 AND deleted_at IS NULL)",
        )
        .bind(screen_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
            != 0;
        dblog!("页有无笔迹 {screen_id} → {r}");
        r
    }

    /// Whether the canvas was ever edited (a stroke was started on it).
    /// True even if every stroke was later cleared/undone. Strokes in the
    /// table also imply edited (covers pre-migration databases).
    pub async fn screen_edited(screen_id: i64) -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        if screen_id <= 0 {
            return false;
        }
        sqlx::query_scalar::<_, i64>(
            "SELECT CASE WHEN edited = 1 OR EXISTS \
             (SELECT 1 FROM strokes WHERE screen_id = screens.id AND deleted_at IS NULL) \
             THEN 1 ELSE 0 END FROM screens WHERE id = ?1",
        )
        .bind(screen_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .map(|v| v != 0)
        .inspect(|r| dblog!("页曾编辑 {screen_id} → {r}"))
        .unwrap_or_else(|| {
            dblog!("页曾编辑 {screen_id} → 无此页");
            false
        })
    }

    /// Delete a stroke by id. Returns true if the stroke existed.
    pub async fn delete_stroke_by_id(stroke_id: i64) -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        // 软删除:标记而非物理删除(数据可恢复)
        let now = now_f64();
        match sqlx::query("UPDATE strokes SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL")
            .bind(stroke_id)
            .bind(now)
            .execute(pool)
            .await
        {
            Ok(r) => {
                dblog!("笔迹- id={stroke_id} ({})", r.rows_affected());
                r.rows_affected() > 0
            }
            Err(e) => {
                dblog!("ERR 删笔迹 id={stroke_id}: {e}");
                false
            }
        }
    }

    pub async fn delete_last_stroke() -> bool {
        use crate::state;
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        let screen_id = state::current_screen_id();
        let stroke_id = match sqlx::query_scalar::<_, i64>(
            "SELECT id FROM strokes WHERE screen_id = ?1 AND deleted_at IS NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(screen_id)
        .fetch_optional(pool)
        .await
        {
            Ok(Some(id)) => id,
            _ => {
                dblog!("撤销末笔 screen={screen_id} → 无笔迹");
                return false;
            }
        };
        delete_stroke_by_id(stroke_id).await
    }

    pub async fn delete_screen(target_id: i64) -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        // 软删除:标记 screens + strokes + ocr_results 而非物理删除
        let now = now_f64();
        let ocr_del = sqlx::query(
            "UPDATE ocr_results SET deleted_at = ?2 WHERE screen_id = ?1 AND deleted_at IS NULL",
        )
        .bind(target_id)
        .bind(now)
        .execute(pool)
        .await;
        let screen_del =
            sqlx::query("UPDATE screens SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL")
                .bind(target_id)
                .bind(now)
                .execute(pool)
                .await;
        let stroke_del = sqlx::query(
            "UPDATE strokes SET deleted_at = ?2 WHERE screen_id = ?1 AND deleted_at IS NULL",
        )
        .bind(target_id)
        .bind(now)
        .execute(pool)
        .await;
        thumbnails_purge_screen(target_id).await;
        match (&screen_del, &stroke_del) {
            (Ok(s), Ok(k)) => dblog!(
                "页- id={target_id} (页{}, 笔迹{}, OCR {})",
                s.rows_affected(),
                k.rows_affected(),
                ocr_del.as_ref().map(|r| r.rows_affected()).unwrap_or(0)
            ),
            (Err(e), _) | (_, Err(e)) => dblog!("ERR 删页 id={target_id}: {e}"),
        }
        screen_del.is_ok() || stroke_del.is_ok()
    }

    /// 上一页/下一页: **只在同几何组内翻**(页 = 某块玻璃的快照, 不同
    /// 分辨率是不同的本子; 翻页不跨玻璃)。组 = 当前页的 screen_w×screen_h。
    pub async fn prev_screen(current: i64) -> Option<i64> {
        match DB.get() {
            Some(p) => prev_screen_with(p, current).await,
            None => None,
        }
    }

    pub(crate) async fn prev_screen_with(pool: &SqlitePool, current: i64) -> Option<i64> {
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM screens WHERE deleted_at IS NULL \
             AND screen_w = (SELECT screen_w FROM screens WHERE id = ?1) \
             AND screen_h = (SELECT screen_h FROM screens WHERE id = ?1) \
             AND order_index < (SELECT order_index FROM screens WHERE id = ?1) \
             ORDER BY order_index DESC LIMIT 1",
        )
        .bind(current)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        dblog!("上一页 cur={current} → {:?}", r);
        r
    }

    pub async fn next_screen(current: i64) -> Option<i64> {
        match DB.get() {
            Some(p) => next_screen_with(p, current).await,
            None => None,
        }
    }

    pub(crate) async fn next_screen_with(pool: &SqlitePool, current: i64) -> Option<i64> {
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM screens WHERE deleted_at IS NULL \
             AND screen_w = (SELECT screen_w FROM screens WHERE id = ?1) \
             AND screen_h = (SELECT screen_h FROM screens WHERE id = ?1) \
             AND order_index > (SELECT order_index FROM screens WHERE id = ?1) \
             ORDER BY order_index ASC LIMIT 1",
        )
        .bind(current)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        dblog!("下一页 cur={current} → {:?}", r);
        r
    }

    /// 指定几何组的末页(没有则 None)。分辨率切换"进入对应本子"用。
    pub async fn last_screen_with_geometry(w: i32, h: i32) -> Option<i64> {
        match DB.get() {
            Some(p) => last_screen_with_geometry_with(p, w, h).await,
            None => None,
        }
    }

    pub(crate) async fn last_screen_with_geometry_with(
        pool: &SqlitePool,
        w: i32,
        h: i32,
    ) -> Option<i64> {
        let r = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT id FROM screens WHERE deleted_at IS NULL AND screen_w = ?1 AND screen_h = ?2 \
             ORDER BY order_index DESC LIMIT 1",
        )
        .bind(w)
        .bind(h)
        .fetch_one(pool)
        .await
        .ok()
        .flatten();
        dblog!("组末页 {w}x{h} → {:?}", r);
        r
    }

    /// Group point rows (stroke_id, seq, x, y, width, t) into stroke records.
    /// Strokes and points are both ordered by id/stroke_id ascending, so the
    /// grouping advances monotonically; orphan point rows are ignored.
    pub(super) fn attach_points(
        mut strokes: Vec<StrokeData>,
        pts: Vec<(i64, i64, f64, f64, f64, f64)>,
    ) -> Vec<StrokeData> {
        let mut idx: usize = 0;
        for (stroke_id, _seq, x, y, w, t) in pts {
            while idx < strokes.len() && strokes[idx].id != stroke_id {
                idx += 1;
            }
            if idx < strokes.len() {
                strokes[idx].points.push((x, y, w, t));
            }
        }
        strokes
    }

    pub async fn strokes_for_screen(screen_id: i64) -> Vec<StrokeData> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return Vec::new(),
        };
        let rows: Vec<(i64, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT id, color_r, color_g, color_b, width_scale FROM strokes WHERE screen_id = ?1 AND deleted_at IS NULL ORDER BY id"
        ).bind(screen_id).fetch_all(pool).await.unwrap_or_default();
        if rows.is_empty() {
            dblog!("载入页 {screen_id} → 0 笔/0 点");
            return Vec::new();
        }

        // Single query for all points of the screen (avoids N+1 per stroke).
        let pts: Vec<(i64, i64, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT p.stroke_id, p.seq, p.x, p.y, p.width, p.t \
             FROM points p JOIN strokes s ON s.id = p.stroke_id \
             WHERE s.screen_id = ?1 AND s.deleted_at IS NULL \
             ORDER BY p.stroke_id, p.seq",
        )
        .bind(screen_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();

        let strokes: Vec<StrokeData> = rows
            .into_iter()
            .map(|(id, r, g, b, ws)| StrokeData {
                id,
                r,
                g,
                b,
                width_scale: ws,
                points: Vec::new(),
            })
            .collect();
        let total_pts = pts.len();
        dblog!("载入页 {screen_id} → {} 笔/{} 点", strokes.len(), total_pts);
        attach_points(strokes, pts)
    }

    // ── 全量备份 / 回导 ──────────────────────────────────────────
    // 备份用 SQLite 的 VACUUM INTO: 产出一个内容一致、已整理的独立库文件
    // (不受 WAL 影响), 换机时直接替换 glaspen2.db 即可。
    // 回导是**合并**(INSERT OR REPLACE): 不会删掉备份之后新画的内容。
    // user_settings 与 screen_thumbnails 不参与(前者是偏好, 后者是派生缓存)。

    const BACKUP_PREFIX: &str = "glaspen2_backup_";
    const BACKUP_SUFFIX: &str = ".db";

    /// 参与回导的表与列。显式列出而不是 SELECT *: 老库可能多出历史遗留列
    /// (例如 screens.pan_x/pan_y/zoom), 列数不一致会让合并失败。
    const RESTORE_TABLES: [(&str, &str); 5] = [
        (
            "screens",
            "id, created_at, screen_w, screen_h, edited, deleted_at, order_index",
        ),
        (
            "strokes",
            "id, screen_id, color_r, color_g, color_b, width_scale, created_at, deleted_at",
        ),
        ("points", "stroke_id, seq, x, y, width, t"),
        (
            "infinite_strokes",
            "id, color_r, color_g, color_b, width_scale, created_at, deleted_at",
        ),
        ("infinite_points", "stroke_id, seq, x, y, width, t"),
    ];

    fn backup_file_name() -> String {
        format!(
            "{BACKUP_PREFIX}{}{BACKUP_SUFFIX}",
            chrono::Local::now().format("%Y%m%d_%H%M%S")
        )
    }

    /// 备份到指定路径(目录自动创建; 目标已存在先删除, VACUUM INTO 要求目标不存在)。
    pub(crate) async fn backup_to_with(
        pool: &SqlitePool,
        path: &std::path::Path,
    ) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| format!("覆盖旧备份失败: {e}"))?;
        }
        sqlx::query("VACUUM INTO ?1")
            .bind(path.to_string_lossy().to_string())
            .execute(pool)
            .await
            .map_err(|e| format!("备份失败: {e}"))?;
        Ok(())
    }

    /// 备份到桌面, 返回文件路径。
    pub async fn backup_now() -> Result<String, String> {
        let pool = DB.get().ok_or("数据库未初始化")?;
        let path = crate::desktop_path().join(backup_file_name());
        backup_to_with(pool, &path).await?;
        dblog!("备份 → {}", path.display());
        Ok(path.to_string_lossy().into_owned())
    }

    /// 整库一致性快照到指定路径(NAS 备份用): VACUUM INTO 对活跃库安全,
    /// 产出紧凑且含全部表(笔迹/无限画布/设置/缩略图)。
    pub async fn snapshot_to(path: &std::path::Path) -> Result<(), String> {
        let pool = DB.get().ok_or("数据库未初始化")?;
        backup_to_with(pool, path).await
    }

    /// 笔迹总数(活页本 + 无限画布, 不含软删)—— NAS 备份登记用。
    pub async fn stroke_count() -> i64 {
        let Some(pool) = DB.get() else {
            return 0;
        };
        let paged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM strokes WHERE deleted_at IS NULL")
                .fetch_one(pool)
                .await
                .unwrap_or(0);
        let infinite: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM infinite_strokes WHERE deleted_at IS NULL")
                .fetch_one(pool)
                .await
                .unwrap_or(0);
        paged + infinite
    }

    /// 桌面上最新的备份文件(没有则 None)。
    pub fn newest_backup() -> Option<std::path::PathBuf> {
        let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        for entry in std::fs::read_dir(crate::desktop_path()).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(BACKUP_PREFIX) || !name.ends_with(BACKUP_SUFFIX) {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, entry.path()));
            }
        }
        best.map(|(_, path)| path)
    }

    /// 从备份合并恢复, 返回库里恢复后的页数。
    ///
    /// 备份文件先复制一份再迁移到当前 schema —— **绝不改动用户手上的备份**;
    /// 这一步同时验证它确实是个 glaspen2 库(表结构能被迁移)。
    pub(crate) async fn restore_merge_from_with(
        pool: &SqlitePool,
        path: &std::path::Path,
    ) -> Result<usize, String> {
        let tmp = std::env::temp_dir().join(format!(
            "glaspen2_restore_{}_{}.db",
            std::process::id(),
            chrono::Local::now().timestamp_millis().unsigned_abs() % 1_000_000
        ));
        let _ = std::fs::remove_file(&tmp);
        std::fs::copy(path, &tmp).map_err(|e| format!("读取备份失败: {e}"))?;

        let upgrade = async {
            let tmp_pool =
                SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&tmp))
                    .await
                    .map_err(|e| format!("打开备份失败: {e}"))?;
            let result = migrate_with(&tmp_pool).await;
            tmp_pool.close().await;
            result
        }
        .await;
        if let Err(e) = upgrade {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("备份文件不可用: {e}"));
        }

        // 必须全程用同一条连接: ATTACH 是"连接级"的, 池里换一条连接就看不到
        // backup.* 了(测试里就是这么抓到 no such table: backup.screens 的)。
        let mut conn = match pool.acquire().await {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("获取连接失败: {e}"));
            }
        };

        if let Err(e) = sqlx::query("ATTACH DATABASE ?1 AS backup")
            .bind(tmp.to_string_lossy().to_string())
            .execute(&mut *conn)
            .await
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("挂载备份失败: {e}"));
        }

        let merged = async {
            let mut tx = conn
                .begin()
                .await
                .map_err(|e| format!("开启事务失败: {e}"))?;
            for (table, cols) in RESTORE_TABLES {
                sqlx::query(&format!(
                    "INSERT OR REPLACE INTO {table} ({cols}) SELECT {cols} FROM backup.{table}"
                ))
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("合并 {table} 失败: {e}"))?;
            }
            tx.commit().await.map_err(|e| format!("提交失败: {e}"))
        }
        .await;

        let _ = sqlx::query("DETACH DATABASE backup")
            .execute(&mut *conn)
            .await;
        let _ = std::fs::remove_file(&tmp);
        merged?;

        let pages: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM screens WHERE deleted_at IS NULL")
                .fetch_one(pool)
                .await
                .unwrap_or(0);
        Ok(pages as usize)
    }

    /// 从桌面上最新的备份合并恢复, 返回 (备份路径, 页数)。
    pub async fn restore_latest_backup() -> Result<(String, usize), String> {
        let pool = DB.get().ok_or("数据库未初始化")?;
        let path = newest_backup().ok_or("桌面上没有 glaspen2_backup_*.db 备份文件")?;
        match restore_merge_from_with(pool, &path).await {
            Ok(pages) => {
                dblog!("回导 ← {} ({pages} 页)", path.display());
                Ok((path.to_string_lossy().into_owned(), pages))
            }
            Err(e) => {
                dblog!("ERR 回导 ← {}: {e}", path.display());
                Err(e)
            }
        }
    }

    // ── 缩略图缓存 ────────────────────────────────────────────────
    // 内容版本 = (非删除笔迹数, 最大笔迹 id)。笔迹只追加/软删,
    // 该二元组足以识别内容变化;配合 outline/max_size 一起判定缓存新鲜度。

    /// Per-screen content version for thumbnail freshness checks.
    pub async fn screen_stroke_version(screen_id: i64) -> (i64, i64) {
        let r = match DB.get() {
            Some(p) => screen_stroke_version_with(p, screen_id).await,
            None => (0, 0),
        };
        dblog!("内容版本 {screen_id} → ({}笔, max={})", r.0, r.1);
        r
    }

    pub(crate) async fn screen_stroke_version_with(
        pool: &SqlitePool,
        screen_id: i64,
    ) -> (i64, i64) {
        let r: (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(id) FROM strokes WHERE screen_id = ?1 AND deleted_at IS NULL",
        )
        .bind(screen_id)
        .fetch_one(pool)
        .await
        .unwrap_or((0, None));
        (r.0, r.1.unwrap_or(0))
    }

    pub async fn thumbnail_lookup(
        screen_id: i64,
        max_size: i32,
        stroke_count: i64,
        max_stroke_id: i64,
        outline: bool,
    ) -> Option<Vec<u8>> {
        let r = thumbnail_lookup_with(
            DB.get()?,
            screen_id,
            max_size,
            stroke_count,
            max_stroke_id,
            outline,
        )
        .await;
        dblog!(
            "缩略图查 {screen_id} ({max_size}px{}) → {}",
            if outline { ",描边" } else { "" },
            r.as_ref().map_or("未命中", |_| "命中")
        );
        r
    }

    pub(crate) async fn thumbnail_lookup_with(
        pool: &SqlitePool,
        screen_id: i64,
        max_size: i32,
        stroke_count: i64,
        max_stroke_id: i64,
        outline: bool,
    ) -> Option<Vec<u8>> {
        let png: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT png FROM screen_thumbnails \
             WHERE screen_id = ?1 AND max_size = ?2 \
             AND stroke_count = ?3 AND max_stroke_id = ?4 AND outline = ?5",
        )
        .bind(screen_id)
        .bind(max_size)
        .bind(stroke_count)
        .bind(max_stroke_id)
        .bind(outline as i64)
        .fetch_optional(pool)
        .await
        .ok()?;
        png.map(|(p,)| p)
    }

    pub async fn thumbnail_store(
        screen_id: i64,
        max_size: i32,
        stroke_count: i64,
        max_stroke_id: i64,
        outline: bool,
        png: &[u8],
    ) {
        if let Some(pool) = DB.get() {
            thumbnail_store_with(
                pool,
                screen_id,
                max_size,
                stroke_count,
                max_stroke_id,
                outline,
                png,
            )
            .await;
            dblog!("缩略图存 {screen_id} ({max_size}px) {} 字节", png.len());
        }
    }

    pub(crate) async fn thumbnail_store_with(
        pool: &SqlitePool,
        screen_id: i64,
        max_size: i32,
        stroke_count: i64,
        max_stroke_id: i64,
        outline: bool,
        png: &[u8],
    ) {
        sqlx::query(
            "INSERT INTO screen_thumbnails \
             (screen_id, max_size, stroke_count, max_stroke_id, outline, png, generated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(screen_id, max_size) DO UPDATE SET \
             stroke_count = ?3, max_stroke_id = ?4, outline = ?5, png = ?6, generated_at = ?7",
        )
        .bind(screen_id)
        .bind(max_size)
        .bind(stroke_count)
        .bind(max_stroke_id)
        .bind(outline as i64)
        .bind(png)
        .bind(now_f64())
        .execute(pool)
        .await
        .ok();
    }

    /// Batched content versions for many screens in one query.
    /// Screens with no live strokes are absent from the map.
    pub async fn stroke_versions_many(ids: &[i64]) -> HashMap<i64, (i64, i64)> {
        let r = match DB.get() {
            Some(pool) => stroke_versions_many_with(pool, ids).await,
            None => HashMap::new(),
        };
        dblog!("版本批量 {} 页 → {} 条", ids.len(), r.len());
        r
    }

    pub(crate) async fn stroke_versions_many_with(
        pool: &SqlitePool,
        ids: &[i64],
    ) -> HashMap<i64, (i64, i64)> {
        if ids.is_empty() {
            return HashMap::new();
        }
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT screen_id, COUNT(*), MAX(id) FROM strokes \
             WHERE deleted_at IS NULL AND screen_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(") GROUP BY screen_id");
        let rows: Vec<(i64, i64, Option<i64>)> = qb
            .build_query_as()
            .fetch_all(pool)
            .await
            .unwrap_or_default();
        rows.into_iter()
            .map(|(id, count, max_id)| (id, (count, max_id.unwrap_or(0))))
            .collect()
    }

    /// Batched cached-thumbnail lookup: one row per screen that has a cache
    /// entry for this size/outline, as (stroke_count, max_stroke_id, png).
    /// The caller compares the stored version with the live one.
    pub async fn thumbnails_many(
        ids: &[i64],
        max_size: i32,
        outline: bool,
    ) -> HashMap<i64, (i64, i64, Vec<u8>)> {
        let r = match DB.get() {
            Some(pool) => thumbnails_many_with(pool, ids, max_size, outline).await,
            None => HashMap::new(),
        };
        dblog!(
            "缩略图批量 {} 页 ({}px) → {} 条缓存",
            ids.len(),
            max_size,
            r.len()
        );
        r
    }

    pub(crate) async fn thumbnails_many_with(
        pool: &SqlitePool,
        ids: &[i64],
        max_size: i32,
        outline: bool,
    ) -> HashMap<i64, (i64, i64, Vec<u8>)> {
        if ids.is_empty() {
            return HashMap::new();
        }
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT screen_id, stroke_count, max_stroke_id, png FROM screen_thumbnails \
             WHERE max_size = ",
        );
        qb.push_bind(max_size);
        qb.push(" AND outline = ");
        qb.push_bind(outline as i64);
        qb.push(" AND screen_id IN (");
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let rows: Vec<(i64, i64, i64, Vec<u8>)> = qb
            .build_query_as()
            .fetch_all(pool)
            .await
            .unwrap_or_default();
        rows.into_iter()
            .map(|(id, count, max_id, png)| (id, (count, max_id, png)))
            .collect()
    }

    /// Drop cached thumbnails for one screen (page deleted).
    pub async fn thumbnails_purge_screen(screen_id: i64) {
        if let Some(pool) = DB.get() {
            let n = thumbnails_purge_screen_with(pool, screen_id).await;
            dblog!("缩略图清 {screen_id} → {n} 条");
        }
    }

    pub(crate) async fn thumbnails_purge_screen_with(pool: &SqlitePool, screen_id: i64) -> u64 {
        match sqlx::query("DELETE FROM screen_thumbnails WHERE screen_id = ?1")
            .bind(screen_id)
            .execute(pool)
            .await
        {
            Ok(r) => r.rows_affected(),
            Err(e) => {
                dblog!("ERR 清缩略图 {screen_id}: {e}");
                0
            }
        }
    }

    /// 数字孪生 viewer：库是否已初始化
    pub fn is_ready() -> bool {
        DB.get().is_some()
    }

    /// 数字孪生 viewer：所有活页（含空页/软删过滤）。
    /// 返回 (id, screen_w, screen_h, order_index, created_at, edited, stroke_count)。
    pub async fn viewer_pages() -> Vec<(i64, i32, i32, i64, f64, i64, i64, i64)> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return Vec::new(),
        };
        sqlx::query_as(
            "SELECT s.id, s.screen_w, s.screen_h, s.order_index, s.created_at, s.edited, \
                    (SELECT count(*) FROM strokes st \
                      WHERE st.screen_id = s.id AND st.deleted_at IS NULL) AS stroke_count, \
                    (SELECT COALESCE(max(st.id), 0) FROM strokes st \
                      WHERE st.screen_id = s.id AND st.deleted_at IS NULL) AS max_stroke_id \
             FROM screens s WHERE s.deleted_at IS NULL ORDER BY s.order_index, s.id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    }

    /// 数字孪生 viewer：单页元数据。
    pub async fn viewer_page(screen_id: i64) -> Option<(i64, i32, i32, i64, f64, i64, i64, i64)> {
        let pool = DB.get()?;
        sqlx::query_as(
            "SELECT s.id, s.screen_w, s.screen_h, s.order_index, s.created_at, s.edited, \
                    (SELECT count(*) FROM strokes st \
                      WHERE st.screen_id = s.id AND st.deleted_at IS NULL) AS stroke_count, \
                    (SELECT COALESCE(max(st.id), 0) FROM strokes st \
                      WHERE st.screen_id = s.id AND st.deleted_at IS NULL) AS max_stroke_id \
             FROM screens s WHERE s.id = ?1 AND s.deleted_at IS NULL",
        )
        .bind(screen_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    }

    /// 无限画布版本：用于数字孪生判断是否有新增/删除笔迹。
    pub async fn infinite_stroke_version() -> (i64, i64) {
        let pool = match DB.get() {
            Some(p) => p,
            None => return (0, 0),
        };
        sqlx::query_as(
            "SELECT count(*), COALESCE(max(id), 0) FROM infinite_strokes WHERE deleted_at IS NULL",
        )
        .fetch_one(pool)
        .await
        .unwrap_or((0, 0))
    }

    pub async fn list_screens() -> Vec<(i64, i32, i32)> {
        let pool = match DB.get() {
            Some(p) => p,
            None => return Vec::new(),
        };
        let r = list_screens_with(pool).await;
        dblog!("页列表 → {} 页", r.len());
        r
    }

    /// Same query as [list_screens] but on an explicit pool (tests / callers that
    /// already hold one): live screens that have at least one stroke row, in
    /// notebook order (`order_index, id`).
    ///
    /// 语义提醒: EXISTS 不看 strokes.deleted_at —— 页的软删以 screens.deleted_at
    /// 为准(缩略图条页窗 D7 与两端旧实现同款)。
    pub(crate) async fn list_screens_with(pool: &SqlitePool) -> Vec<(i64, i32, i32)> {
        sqlx::query_as(
            "SELECT s.id, s.screen_w, s.screen_h FROM screens s \
             WHERE deleted_at IS NULL \
             AND EXISTS (SELECT 1 FROM strokes WHERE screen_id = s.id) \
             ORDER BY s.order_index, s.id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    }

    /// 活页本重排: 把某页移到锚点页前/后(面板内前后移)。全库活页序列
    /// 重编号为 1..N。锚点不存在时报错(跨笔记本误传的调用拦在这里)。
    pub async fn reorder_screen(
        screen_id: i64,
        anchor_id: i64,
        before: bool,
    ) -> Result<(), String> {
        match DB.get() {
            Some(p) => reorder_screen_with(p, screen_id, anchor_id, before).await,
            None => Err("DB not initialized".into()),
        }
    }

    pub(crate) async fn reorder_screen_with(
        pool: &SqlitePool,
        screen_id: i64,
        anchor_id: i64,
        before: bool,
    ) -> Result<(), String> {
        if screen_id == anchor_id {
            return Ok(());
        }
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| format!("开启事务失败: {e}"))?;
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM screens WHERE deleted_at IS NULL ORDER BY order_index, id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| format!("读取页序失败: {e}"))?;
        let Some(from) = ids.iter().position(|&id| id == screen_id) else {
            return Err(format!("页 {screen_id} 不存在或已删除"));
        };
        let mut ordered = ids;
        ordered.remove(from);
        match ordered.iter().position(|&id| id == anchor_id) {
            Some(pos) => {
                ordered.insert(if before { pos } else { pos + 1 }, screen_id);
            }
            None => return Err(format!("锚点页 {anchor_id} 不存在或已删除")),
        }
        for (i, &id) in ordered.iter().enumerate() {
            sqlx::query("UPDATE screens SET order_index = ?1 WHERE id = ?2")
                .bind(i as i64 + 1)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("写入页序失败: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("提交事务失败: {e}"))?;
        dblog!(
            "页重排 {screen_id} → 锚点 {anchor_id} {}",
            if before { "前" } else { "后" }
        );
        Ok(())
    }

    /// 同页平移所选笔迹(面板圈选移动)。points 行内 x/y 直接加偏移。
    pub async fn move_strokes_translate(screen_id: i64, ids: &[i64], dx: f64, dy: f64) -> u64 {
        let Some(pool) = DB.get() else { return 0 };
        let n = ids.len();
        if n == 0 {
            return 0;
        }
        // 动态占位符: ids 是面板圈选结果, 数量小且受信
        let in_clause = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE points SET x = x + ?1, y = y + ?2 \
             WHERE stroke_id IN ({in_clause}) AND EXISTS (SELECT 1 FROM strokes \
             WHERE strokes.id = points.stroke_id AND strokes.screen_id = ?3 AND strokes.deleted_at IS NULL)"
        );
        match sqlx::query(&sql)
            .bind(dx)
            .bind(dy)
            .bind(screen_id)
            .execute(pool)
            .await
        {
            Ok(r) => {
                dblog!("笔迹平移 {} 笔 (页 {screen_id}, dx={dx:.1} dy={dy:.1})", n);
                r.rows_affected()
            }
            Err(e) => {
                dblog!("ERR 笔迹平移: {e}");
                0
            }
        }
    }

    /// 跨页搬移所选笔迹: 改 screen_id + 平移。保 id 保时间(移动 = 保实体)。
    pub async fn move_strokes_to_screen(
        screen_id: i64,
        ids: &[i64],
        target_screen_id: i64,
        dx: f64,
        dy: f64,
    ) -> u64 {
        let Some(pool) = DB.get() else { return 0 };
        if ids.is_empty() || screen_id == target_screen_id {
            return 0;
        }
        let in_clause = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE strokes SET screen_id = ?1 WHERE id IN ({in_clause}) \
             AND screen_id = ?2 AND deleted_at IS NULL"
        );
        let Ok(r) = sqlx::query(&sql)
            .bind(target_screen_id)
            .bind(screen_id)
            .execute(pool)
            .await
        else {
            dblog!("ERR 笔迹搬页失败");
            return 0;
        };
        let moved = r.rows_affected();
        if moved > 0 {
            // 平移只作用于真正搬过去的笔迹
            let sql2 = format!(
                "UPDATE points SET x = x + ?1, y = y + ?2 WHERE stroke_id IN ({in_clause})"
            );
            if let Err(e) = sqlx::query(&sql2).bind(dx).bind(dy).execute(pool).await {
                dblog!("ERR 笔迹搬页平移: {e}");
            }
            dblog!(
                "笔迹搬页 {} 笔 ({} → {})",
                moved,
                screen_id,
                target_screen_id
            );
        }
        moved
    }

    /// 软删所选笔迹(面板圈选删除)。返回软删笔数。
    pub async fn delete_strokes(screen_id: i64, ids: &[i64]) -> u64 {
        let Some(pool) = DB.get() else { return 0 };
        if ids.is_empty() {
            return 0;
        }
        let in_clause = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE strokes SET deleted_at = ?1 \
             WHERE id IN ({in_clause}) AND screen_id = ?2 AND deleted_at IS NULL"
        );
        match sqlx::query(&sql)
            .bind(now_f64())
            .bind(screen_id)
            .execute(pool)
            .await
        {
            Ok(r) => {
                dblog!("笔迹软删 {} 笔 (页 {screen_id})", r.rows_affected());
                r.rows_affected()
            }
            Err(e) => {
                dblog!("ERR 笔迹软删: {e}");
                0
            }
        }
    }

    /// 粘贴笔迹(新 id 新时间 = 新实体; 点内相对 t 重算起点为 0)。
    /// strokes = (颜色 r,g,b, 点列)。颜色随载荷保留 —— 复制红块粘出来
    /// 还是红色; 呈现宽度逐点随载荷(width_scale 档位存 1.0)。
    pub async fn paste_strokes(
        screen_id: i64,
        strokes: &[(f64, f64, f64, Vec<(f64, f64, f64)>)],
    ) -> usize {
        let Some(pool) = DB.get() else { return 0 };
        let now = now_f64();
        let mut created = 0usize;
        for &(r, g, b, ref pts) in strokes {
            let Ok(id) = sqlx::query_scalar::<_, i64>(
                "INSERT INTO strokes (screen_id, color_r, color_g, color_b, width_scale, created_at) \
                 VALUES (?1, ?2, ?3, ?4, 1.0, ?5) RETURNING id",
            )
            .bind(screen_id)
            .bind(r)
            .bind(g)
            .bind(b)
            .bind(now)
            .fetch_one(pool)
            .await
            else {
                dblog!("ERR 粘贴 INSERT 失败");
                continue;
            };
            for (i, &(x, y, w)) in pts.iter().enumerate() {
                let seq = i as i64;
                if sqlx::query(
                    "INSERT INTO points (stroke_id, seq, x, y, width, t) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(id)
                .bind(seq)
                .bind(x)
                .bind(y)
                .bind(w)
                .bind(0.0)
                .execute(pool)
                .await
                .is_err()
                {
                    dblog!("ERR 粘贴点写入失败 stroke={id}");
                }
            }
            created += 1;
            dblog!("笔迹+ id={id} screen={screen_id} (粘贴, {} 点)", pts.len());
        }
        created
    }

    /// Page info for the 新建画布/翻页 notification:
    /// (nth-of-date, date_total, position, total, created_at).
    /// Date grouping uses local time (same calendar date = 今天/昨天/…).
    pub async fn page_info(screen_id: i64) -> Option<(i64, i64, i64, i64, f64)> {
        let pool = DB.get()?;
        let r = page_info_with(pool, screen_id).await;
        dblog!("页信息 {screen_id} → {:?}", r.as_ref().map(|i| (i.2, i.3)));
        r
    }

    pub(super) async fn page_info_with(
        pool: &SqlitePool,
        screen_id: i64,
    ) -> Option<(i64, i64, i64, i64, f64)> {
        if screen_id <= 0 {
            return None;
        }
        // The outer WHERE id = ?1 guarantees an unknown id yields no row
        // (otherwise the subqueries would still produce a NULL-created row).
        sqlx::query_as(
            "SELECT \
               (SELECT COUNT(*) FROM screens s WHERE \
                   date(datetime(s.created_at,'unixepoch','localtime')) = \
                   (SELECT date(datetime(created_at,'unixepoch','localtime')) FROM screens WHERE id = ?1) \
                   AND s.order_index <= (SELECT order_index FROM screens WHERE id = ?1)) AS nth, \
               (SELECT COUNT(*) FROM screens s WHERE \
                   date(datetime(s.created_at,'unixepoch','localtime')) = \
                   (SELECT date(datetime(created_at,'unixepoch','localtime')) FROM screens WHERE id = ?1)) AS date_total, \
               (SELECT COUNT(*) FROM screens WHERE order_index <= \
                   (SELECT order_index FROM screens WHERE id = ?1) AND deleted_at IS NULL) AS pos, \
               (SELECT COUNT(*) FROM screens WHERE deleted_at IS NULL) AS total, \
               (SELECT created_at FROM screens WHERE id = ?1) AS created \
             FROM screens WHERE id = ?1"
        ).bind(screen_id).fetch_optional(pool).await.ok()?
    }

    // ── 气泡消息(手写消息回顾历史) ──

    /// 一条已完结的气泡消息。strokes_pb = `BubbleMessage` protobuf 的 strokes 段。
    pub struct BubbleMessageRow {
        pub id: i64,
        pub device: String,
        pub ts_ms: i64,
        pub strokes_pb: Vec<u8>,
    }

    /// 最近 limit 条气泡消息, 按 id 升序返回(面板按时间从上到下)。
    pub async fn load_bubble_messages(limit: i64) -> Vec<BubbleMessageRow> {
        match DB.get() {
            Some(pool) => load_bubble_messages_with(pool, limit).await,
            None => Vec::new(),
        }
    }

    pub(crate) async fn load_bubble_messages_with(
        pool: &SqlitePool,
        limit: i64,
    ) -> Vec<BubbleMessageRow> {
        if limit <= 0 {
            return Vec::new();
        }
        let rows = sqlx::query_as::<_, (i64, String, i64, Vec<u8>)>(
            "SELECT id, device, ts_ms, strokes_pb FROM bubble_messages              ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
        .unwrap_or_else(|e| {
            dblog!("ERR 气泡消息读取失败: {e}");
            Vec::new()
        });
        rows.into_iter()
            .rev()
            .map(|(id, device, ts_ms, strokes_pb)| BubbleMessageRow {
                id,
                device,
                ts_ms,
                strokes_pb,
            })
            .collect()
    }

    /// 追加一条气泡消息, 返回 DB 行 id。DB 未初始化/写入失败返回 None
    /// (调用方仍保留内存副本, 重启后丢这一条但不影响书写)。
    pub async fn insert_bubble_message(device: &str, ts_ms: u64, strokes_pb: &[u8]) -> Option<i64> {
        let pool = DB.get()?;
        insert_bubble_message_with(pool, device, ts_ms, strokes_pb).await
    }

    /// 测试专用: 清空全局测试库里的气泡消息(气泡历史测试之间隔离)。
    #[cfg(test)]
    pub(crate) async fn clear_bubble_messages_for_test() {
        if let Some(pool) = DB.get() {
            let _ = sqlx::query("DELETE FROM bubble_messages")
                .execute(pool)
                .await;
        }
    }

    pub(crate) async fn insert_bubble_message_with(
        pool: &SqlitePool,
        device: &str,
        ts_ms: u64,
        strokes_pb: &[u8],
    ) -> Option<i64> {
        match sqlx::query_scalar::<_, i64>(
            "INSERT INTO bubble_messages (device, ts_ms, strokes_pb)              VALUES (?1, ?2, ?3) RETURNING id",
        )
        .bind(device)
        .bind(ts_ms as i64)
        .bind(strokes_pb)
        .fetch_optional(pool)
        .await
        {
            Ok(id) => id,
            Err(e) => {
                dblog!("ERR 气泡消息落库失败: {e}");
                None
            }
        }
    }

    // ── 无限画布(独立存储,全局仅一个画布) ──

    /// 读取整个无限画布的笔迹(全局 DB)。
    pub async fn load_infinite_strokes() -> Vec<StrokeData> {
        match DB.get() {
            Some(pool) => load_infinite_strokes_with(pool).await,
            None => Vec::new(),
        }
    }

    /// 读取整个无限画布的笔迹(指定连接池;导出用只读池时走这个)。
    pub async fn load_infinite_strokes_with(pool: &SqlitePool) -> Vec<StrokeData> {
        let rows: Vec<(i64, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT id, color_r, color_g, color_b, width_scale FROM infinite_strokes WHERE deleted_at IS NULL ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        if rows.is_empty() {
            return Vec::new();
        }
        let pts: Vec<(i64, i64, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT p.stroke_id, p.seq, p.x, p.y, p.width, p.t \
             FROM infinite_points p ORDER BY p.stroke_id, p.seq",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let strokes: Vec<StrokeData> = rows
            .into_iter()
            .map(|(id, r, g, b, ws)| StrokeData {
                id,
                r,
                g,
                b,
                width_scale: ws,
                points: Vec::new(),
            })
            .collect();
        dblog!("载入无限 → {} 笔/{} 点", strokes.len(), pts.len());
        attach_points(strokes, pts)
    }

    /// 平移无限画布所选笔迹(面板圈选移动)。返回受影响点数(0 = 无)。
    pub async fn move_infinite_strokes_translate(ids: &[i64], dx: f64, dy: f64) -> u64 {
        let Some(pool) = DB.get() else { return 0 };
        if ids.is_empty() {
            return 0;
        }
        let in_clause = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE infinite_points SET x = x + ?1, y = y + ?2 \
             WHERE stroke_id IN ({in_clause}) AND EXISTS (SELECT 1 FROM infinite_strokes \
             WHERE infinite_strokes.id = infinite_points.stroke_id AND deleted_at IS NULL)"
        );
        match sqlx::query(&sql).bind(dx).bind(dy).execute(pool).await {
            Ok(r) => {
                dblog!("无限笔迹平移 {} 笔 (dx={dx:.1} dy={dy:.1})", ids.len());
                r.rows_affected()
            }
            Err(e) => {
                dblog!("ERR 无限笔迹平移: {e}");
                0
            }
        }
    }

    /// 软删无限画布所选笔迹(面板圈选删除)。
    pub async fn delete_infinite_strokes(ids: &[i64]) -> u64 {
        let Some(pool) = DB.get() else { return 0 };
        if ids.is_empty() {
            return 0;
        }
        let in_clause = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE infinite_strokes SET deleted_at = ?1 \
             WHERE id IN ({in_clause}) AND deleted_at IS NULL"
        );
        match sqlx::query(&sql).bind(now_f64()).execute(pool).await {
            Ok(r) => {
                dblog!("无限笔迹软删 {} 笔", r.rows_affected());
                r.rows_affected()
            }
            Err(e) => {
                dblog!("ERR 无限笔迹软删: {e}");
                0
            }
        }
    }

    /// 粘贴笔迹到无限画布(新 id 新时间 = 新实体; 颜色保留)。
    pub async fn paste_infinite_strokes(
        strokes: &[(f64, f64, f64, Vec<(f64, f64, f64)>)],
    ) -> usize {
        let Some(pool) = DB.get() else { return 0 };
        let now = now_f64();
        let mut created = 0usize;
        for &(r, g, b, ref pts) in strokes {
            let Ok(id) = sqlx::query_scalar::<_, i64>(
                "INSERT INTO infinite_strokes \
                 (color_r, color_g, color_b, width_scale, created_at) \
                 VALUES (?1, ?2, ?3, 1.0, ?4) RETURNING id",
            )
            .bind(r)
            .bind(g)
            .bind(b)
            .bind(now)
            .fetch_one(pool)
            .await
            else {
                dblog!("ERR 无限粘贴 INSERT 失败");
                continue;
            };
            for (i, &(x, y, w)) in pts.iter().enumerate() {
                if sqlx::query(
                    "INSERT INTO infinite_points (stroke_id, seq, x, y, width, t) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 0.0)",
                )
                .bind(id)
                .bind(i as i64)
                .bind(x)
                .bind(y)
                .bind(w)
                .execute(pool)
                .await
                .is_err()
                {
                    dblog!("ERR 无限粘贴点写入失败 stroke={id}");
                }
            }
            created += 1;
            dblog!("无限笔迹+ id={id} (粘贴, {} 点)", pts.len());
        }
        created
    }

    pub async fn delete_infinite_stroke_by_id(stroke_id: i64) -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        // 软删除:标记而非物理删除
        let now = now_f64();
        let deleted = sqlx::query(
            "UPDATE infinite_strokes SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
        )
        .bind(stroke_id)
        .bind(now)
        .execute(pool)
        .await;
        match &deleted {
            Ok(r) => dblog!("无限笔迹- id={stroke_id} ({})", r.rows_affected()),
            Err(e) => dblog!("ERR 删无限笔迹 id={stroke_id}: {e}"),
        }
        deleted.map(|r| r.rows_affected() > 0).unwrap_or(false)
    }

    pub async fn delete_last_infinite_stroke() -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        let stroke_id = match sqlx::query_scalar::<_, i64>(
            "SELECT id FROM infinite_strokes ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        {
            Ok(Some(id)) => id,
            _ => {
                dblog!("无限撤销末笔 → 无笔迹");
                return false;
            }
        };
        delete_infinite_stroke_by_id(stroke_id).await
    }

    pub async fn infinite_canvas_has_strokes() -> bool {
        let pool = match DB.get() {
            Some(p) => p,
            None => return false,
        };
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM infinite_strokes WHERE deleted_at IS NULL)",
        )
        .fetch_one(pool)
        .await
        .unwrap_or(0)
            != 0;
        dblog!("无限有无笔迹 → {r}");
        r
    }

    /// 清空无限画布的全部内容(不删画布本身,画布只有一个)。
    pub async fn clear_infinite_canvas() {
        let pool = match DB.get() {
            Some(p) => p,
            None => return,
        };
        // 软删除:标记而非物理删除
        let now = now_f64();
        match sqlx::query("UPDATE infinite_strokes SET deleted_at = ?1 WHERE deleted_at IS NULL")
            .bind(now)
            .execute(pool)
            .await
        {
            Ok(r) => dblog!("无限清空 {} 条", r.rows_affected()),
            Err(e) => dblog!("ERR 无限清空: {e}"),
        }
    }

    /// 当前页高度(逻辑 px)
    pub async fn page_height(screen_id: i64) -> Option<f64> {
        let pool = DB.get()?;
        let r = sqlx::query_scalar::<_, i32>("SELECT screen_h FROM screens WHERE id = ?1")
            .bind(screen_id)
            .fetch_optional(pool)
            .await
            .ok()?
            .map(|v| v as f64);
        dblog!("页高 {screen_id} → {:?}", r);
        r
    }

    /// 当前页的笔迹数（排除软删除）
    pub async fn page_stroke_count(screen_id: i64) -> u64 {
        let pool = match DB.get() {
            Some(p) => p,
            None => return 0,
        };
        let r = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM strokes WHERE screen_id = ?1 AND deleted_at IS NULL",
        )
        .bind(screen_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0) as u64;
        dblog!("页笔迹数 {screen_id} → {r}");
        r
    }

    /// 无限画布镜头变换(全局唯一,存 user_settings)。
    pub async fn set_infinite_transform(pan_x: f64, pan_y: f64, zoom: f64) {
        dblog!("无限镜头存 pan=({pan_x:.1},{pan_y:.1}) zoom={zoom:.3}");
        // 落库格式({:.6}, 键名)唯一来源: camera::Camera::to_db_values(D5b)。
        let (px, py, pz) = crate::camera::Camera::new(pan_x, pan_y, zoom).to_db_values();
        save_setting("infinite_pan_x", &px).await;
        save_setting("infinite_pan_y", &py).await;
        save_setting("infinite_zoom", &pz).await;
    }

    /// 无限画布镜头变换(未设置 → None,调用方用 0,0,1)。
    pub async fn get_infinite_transform() -> Option<(f64, f64, f64)> {
        let x = load_setting("infinite_pan_x").await?.parse::<f64>().ok()?;
        let y = load_setting("infinite_pan_y").await?.parse::<f64>().ok()?;
        let z = load_setting("infinite_zoom").await?.parse::<f64>().ok()?;
        dblog!("无限镜头读 pan=({x:.1},{y:.1}) zoom={z:.3}");
        Some((x, y, z))
    }

    /// 面板/壳传进来的键 → 落库规范键(唯一来源: `crate::settings`)。
    /// 非登记键原样返回(迁移期宽进)。
    pub(crate) fn canonical_setting_key(key: &str) -> &str {
        crate::settings::canonical_db_key(key)
    }

    async fn load_setting_raw(pool: &SqlitePool, key: &str) -> Option<String> {
        sqlx::query_scalar::<_, String>("SELECT value FROM user_settings WHERE key = ?1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn save_setting_with(pool: &SqlitePool, key: &str, value: &str) {
        let canonical = canonical_setting_key(key);
        match sqlx::query("INSERT OR REPLACE INTO user_settings (key, value) VALUES (?1, ?2)")
            .bind(canonical)
            .bind(value)
            .execute(pool)
            .await
        {
            Ok(_) => dblog!("设置写 {canonical}={value}"),
            Err(e) => dblog!("ERR 设置写 {canonical}: {e}"),
        }
        // 旧版 Windows 写下的别名行删掉, 避免同义键两份值互相打架。
        if canonical != key
            && let Err(e) = sqlx::query("DELETE FROM user_settings WHERE key = ?1")
                .bind(key)
                .execute(pool)
                .await
        {
            tracing::warn!("清理旧设置键 {key} 失败: {e}");
        }
    }

    pub async fn save_setting(key: &str, value: &str) {
        let Some(pool) = DB.get() else {
            dblog!("ERR 设置写 {key}: DB 未初始化");
            return;
        };
        save_setting_with(pool, key, value).await;
    }

    pub(crate) async fn load_setting_with(pool: &SqlitePool, key: &str) -> Option<String> {
        let canonical = canonical_setting_key(key);
        let mut r = load_setting_raw(pool, canonical).await;
        if r.is_none() {
            // 旧库兼容: 传入键自身(别名)或反向别名行。
            if canonical != key {
                r = load_setting_raw(pool, key).await;
            }
            if r.is_none() {
                // 反向别名: 用规范键读, 但旧库只存了面板键(如 glass_enabled ← frostedGlass)。
                for def in crate::settings::SETTINGS {
                    if def.db_key == canonical && def.key != canonical {
                        r = load_setting_raw(pool, def.key).await;
                        if r.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        dblog!("设置读 {key} → {:?}", r);
        r
    }

    /// 读取快捷键表(action → chord); 新库/迁移后不再经过 JSON。
    pub async fn load_shortcuts() -> std::collections::BTreeMap<String, String> {
        let Some(pool) = DB.get() else {
            return std::collections::BTreeMap::new();
        };
        load_shortcuts_with(pool).await
    }

    pub(crate) async fn load_shortcuts_with(
        pool: &SqlitePool,
    ) -> std::collections::BTreeMap<String, String> {
        sqlx::query_as::<_, (String, String)>("SELECT action, chord FROM shortcuts")
            .fetch_all(pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .unwrap_or_else(|e| {
                dblog!("ERR 快捷键读取失败: {e}");
                std::collections::BTreeMap::new()
            })
    }

    /// 整体替换快捷键表(面板保存完整表/首次启动补默认后调用)。
    pub async fn save_shortcuts(map: &std::collections::BTreeMap<String, String>) {
        let Some(pool) = DB.get() else {
            return;
        };
        save_shortcuts_with(pool, map).await;
    }

    pub(crate) async fn save_shortcuts_with(
        pool: &SqlitePool,
        map: &std::collections::BTreeMap<String, String>,
    ) {
        let mut tx = match pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                dblog!("ERR 快捷键事务失败: {e}");
                return;
            }
        };
        if let Err(e) = sqlx::query("DELETE FROM shortcuts").execute(&mut *tx).await {
            dblog!("ERR 快捷键清空失败: {e}");
            return;
        }
        for (action, chord) in map {
            if let Err(e) = sqlx::query("INSERT INTO shortcuts (action, chord) VALUES (?1, ?2)")
                .bind(action)
                .bind(chord)
                .execute(&mut *tx)
                .await
            {
                dblog!("ERR 快捷键写入失败 {action}: {e}");
                let _ = tx.rollback().await;
                return;
            }
        }
        if let Err(e) = tx.commit().await {
            dblog!("ERR 快捷键提交失败: {e}");
        }
    }

    pub async fn load_setting(key: &str) -> Option<String> {
        let pool = DB.get()?;
        load_setting_with(pool, key).await
    }

    /// 当前全局库连接(未初始化 = None)。
    ///
    /// 设置快照(`settings_snapshot`)与测试注入用: 快照一次读全表, 不再逐键
    /// `block_on`; `None` 时调用方按"全新库 = 全缺省值"处理。
    pub(crate) fn pool() -> Option<&'static SqlitePool> {
        DB.get()
    }

    /// 一次读出全部 `user_settings` 行(D12 设置快照用)。
    ///
    /// 快照要读 ~37 项, 逐条 `load_setting` 是 37 次 round-trip; 这张表只有
    /// 几十行, 全表一次取回再在内存里按键解析(含旧别名回退)更快也少锁竞争。
    pub(crate) async fn load_user_settings_map_with(
        pool: &SqlitePool,
    ) -> std::collections::HashMap<String, String> {
        sqlx::query_as::<_, (String, String)>("SELECT key, value FROM user_settings")
            .fetch_all(pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .unwrap_or_default()
    }

    /// 把旧版 Windows 写下的 camelCase 设置键并到规范 snake_case 键上。
    /// 无别名行时零成本; 幂等。
    pub(crate) async fn migrate_setting_keys(pool: &SqlitePool) {
        let mut moved = 0usize;
        for def in crate::settings::SETTINGS {
            if def.key == def.db_key {
                continue;
            }
            let alias = def.key;
            let canonical = def.db_key;
            let Some(value) = load_setting_raw(pool, alias).await else {
                continue;
            };
            if load_setting_raw(pool, canonical).await.is_none() {
                if let Err(e) =
                    sqlx::query("INSERT OR REPLACE INTO user_settings (key, value) VALUES (?1, ?2)")
                        .bind(canonical)
                        .bind(&value)
                        .execute(pool)
                        .await
                {
                    tracing::warn!("迁移设置键 {alias}→{canonical} 失败: {e}");
                    continue;
                }
                moved += 1;
            }
            if let Err(e) = sqlx::query("DELETE FROM user_settings WHERE key = ?1")
                .bind(alias)
                .execute(pool)
                .await
            {
                tracing::warn!("清理旧设置键 {alias} 失败: {e}");
            }
        }
        if moved > 0 {
            tracing::info!("跨平台设置键迁移: {moved} 项合并到规范键");
        }
    }

    pub async fn save_settings(pen_r: f64, pen_g: f64, pen_b: f64, width_scale: f64) {
        let pool = match DB.get() {
            Some(p) => p,
            None => {
                dblog!("ERR 设置写画笔: DB 未初始化");
                return;
            }
        };
        for &(k, v) in &[
            ("pen_r", pen_r),
            ("pen_g", pen_g),
            ("pen_b", pen_b),
            ("width_scale", width_scale),
        ] {
            if let Err(e) =
                sqlx::query("INSERT OR REPLACE INTO user_settings (key, value) VALUES (?1, ?2)")
                    .bind(k)
                    .bind(format!("{:.6}", v))
                    .execute(pool)
                    .await
            {
                dblog!("ERR 设置写 {k}: {e}");
            }
        }
        dblog!("设置写画笔 rgb=({pen_r:.2},{pen_g:.2},{pen_b:.2}) w={width_scale:.2}");
    }

    pub async fn load_settings() -> Option<(f64, f64, f64, f64)> {
        let pool = DB.get()?;
        let r: f64 =
            sqlx::query_scalar::<_, String>("SELECT value FROM user_settings WHERE key = 'pen_r'")
                .fetch_optional(pool)
                .await
                .ok()??
                .parse()
                .ok()?;
        let g: f64 =
            sqlx::query_scalar::<_, String>("SELECT value FROM user_settings WHERE key = 'pen_g'")
                .fetch_optional(pool)
                .await
                .ok()??
                .parse()
                .ok()?;
        let b: f64 =
            sqlx::query_scalar::<_, String>("SELECT value FROM user_settings WHERE key = 'pen_b'")
                .fetch_optional(pool)
                .await
                .ok()??
                .parse()
                .ok()?;
        let ws: f64 = sqlx::query_scalar::<_, String>(
            "SELECT value FROM user_settings WHERE key = 'width_scale'",
        )
        .fetch_optional(pool)
        .await
        .ok()??
        .parse()
        .ok()?;
        dblog!("设置读画笔 rgb=({r:.2},{g:.2},{b:.2}) w={ws:.2}");
        Some((r, g, b, ws))
    }
}

pub use platform::*;

#[cfg(test)]
mod tests {
    use super::StrokeData;
    use super::platform::{
        SCHEMA_VERSION, attach_points, backup_before_migration, backup_to_with,
        insert_bubble_message_with, last_screen_with_geometry_with, list_screens_with,
        load_bubble_messages_with, load_setting_with, load_shortcuts_with, migrate_setting_keys,
        migrate_with, migrate_with_hook, next_screen_with, page_info_with, prev_screen_with,
        reorder_screen_with, restore_merge_from_with, save_setting_with, save_shortcuts_with,
        screen_stroke_version_with, stroke_versions_many_with, thumbnail_lookup_with,
        thumbnail_store_with, thumbnails_many_with, thumbnails_purge_screen_with,
    };
    use crate::runtime;
    use sqlx::SqlitePool;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DB_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// Fresh temp-file DB per test (pool + :memory: would fragment the DB
    /// across connections).
    /// 只创建连接、不建任何表 —— 迁移测试要从空库或老 schema 起步
    /// (temp_pool 会先把新 schema 建好, 那样测不到迁移)。
    async fn raw_temp_pool() -> (SqlitePool, std::path::PathBuf) {
        let n = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("glaspen2_db_raw_{}_{}.db", std::process::id(), n));
        let _ = std::fs::remove_file(&path);
        let pool = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        (pool, path)
    }

    async fn temp_pool() -> (SqlitePool, std::path::PathBuf) {
        let n = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("glaspen2_db_test_{}_{}.db", std::process::id(), n));
        let _ = std::fs::remove_file(&path);
        let pool = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE screens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at REAL NOT NULL,
                screen_w INTEGER NOT NULL,
                screen_h INTEGER NOT NULL,
                edited INTEGER NOT NULL DEFAULT 0,
                order_index INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        (pool, path)
    }

    async fn add_screen(pool: &SqlitePool, ts: f64) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO screens (created_at, screen_w, screen_h, order_index) \
             VALUES (?1, 1920, 1080, COALESCE((SELECT MAX(order_index) FROM screens), 0) + 1) \
             RETURNING id",
        )
        .bind(ts)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn add_screen_at(pool: &SqlitePool, ts: f64, w: i32, h: i32) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO screens (created_at, screen_w, screen_h, order_index) \
             VALUES (?1, ?2, ?3, COALESCE((SELECT MAX(order_index) FROM screens), 0) + 1) \
             RETURNING id",
        )
        .bind(ts)
        .bind(w)
        .bind(h)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[test]
    fn test_page_nav_grouped_by_geometry() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            // temp_pool 刻意建旧 schema(给迁移测试用); 本测试需要
            // deleted_at → 先迁移到当前版本
            migrate_with(&pool).await.unwrap();
            // 页序列: 1(1920) 2(3440) 3(1920) 4(3440) —— 交错, 组内 id 不连续
            let p1 = add_screen_at(&pool, 1.0, 1920, 1080).await;
            let p2 = add_screen_at(&pool, 2.0, 3440, 1440).await;
            let p3 = add_screen_at(&pool, 3.0, 1920, 1080).await;
            let p4 = add_screen_at(&pool, 4.0, 3440, 1440).await;

            // 1920 组内: 1 ↔ 3 互为前后, 不串到 3440
            assert_eq!(prev_screen_with(&pool, p3).await, Some(p1));
            assert_eq!(next_screen_with(&pool, p1).await, Some(p3));
            assert_eq!(prev_screen_with(&pool, p1).await, None);
            // 3440 组内: 2 ↔ 4
            assert_eq!(prev_screen_with(&pool, p4).await, Some(p2));
            assert_eq!(next_screen_with(&pool, p4).await, None);

            // 组末页查询
            assert_eq!(
                last_screen_with_geometry_with(&pool, 1920, 1080).await,
                Some(p3)
            );
            assert_eq!(
                last_screen_with_geometry_with(&pool, 3440, 1440).await,
                Some(p4)
            );
            assert_eq!(
                last_screen_with_geometry_with(&pool, 1280, 1024).await,
                None
            );

            let _ = sqlx::query(&format!("DELETE FROM screens WHERE id = {}", p1))
                .execute(&pool)
                .await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// D7: 缩略图条页窗的页来源 = list_screens —— 软删页/无笔迹页不出现,
    /// 页内笔迹全软删但 screens 未删的页仍算"有笔迹"(两端旧实现同款)。
    #[test]
    fn test_list_screens_excludes_soft_deleted_and_blank_pages() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            migrate_with(&pool).await.unwrap();
            // 插入顺序 = order_index 顺序: p1, p2(空页), p3(软删页), p4。
            let p1 = add_screen_at(&pool, 1.0, 1920, 1080).await;
            let blank = add_screen_at(&pool, 2.0, 3440, 1440).await;
            let deleted = add_screen_at(&pool, 3.0, 1920, 1080).await;
            let p4 = add_screen_at(&pool, 4.0, 1920, 1080).await;
            assert_ne!((p1, blank, deleted, p4), (0, 0, 0, 0));
            for sid in [p1, deleted, p4] {
                sqlx::query(
                    "INSERT INTO strokes (screen_id, color_r, color_g, color_b, width_scale, created_at) \
                     VALUES (?1, 1.0, 0.0, 0.0, 1.0, 1.0)",
                )
                .bind(sid)
                .execute(&pool)
                .await
                .unwrap();
            }
            // 软删 deleted 页(及其笔迹);blank 页没有 strokes 行。
            sqlx::query("UPDATE screens SET deleted_at = 2.0 WHERE id = ?1")
                .bind(deleted)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE strokes SET deleted_at = 2.0 WHERE screen_id = ?1")
                .bind(deleted)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(
                list_screens_with(&pool).await,
                vec![(p1, 1920, 1080), (p4, 1920, 1080)],
                "页窗只含 screens.deleted_at IS NULL 且有 strokes 行的页, 按 order_index,id"
            );
            let _ = sqlx::query(&format!("DELETE FROM screens WHERE id = {}", p1))
                .execute(&pool)
                .await;
            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn test_page_info_grouping_local_dates() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            // temp_pool 建旧 schema; page_info 的 SQL 引用 deleted_at /
            // order_index → 先迁移到当前版本
            migrate_with(&pool).await.unwrap();
            // Fixed reference (2025-01-01 08:00 local): grouping is relative
            // to the stored rows, never to the wall clock.
            let a = 1735689600.0; // 2025-01-01 08:00 (UTC+8)
            let prev_day = add_screen(&pool, a - 86400.0).await; // 2024-12-31
            let _today1 = add_screen(&pool, a).await; // 2025-01-01
            let today2 = add_screen(&pool, a + 3600.0).await; // 2025-01-01
            let next_day = add_screen(&pool, a + 86400.0).await; // 2025-01-02

            let (nth, date_total, pos, total, _created) =
                page_info_with(&pool, today2).await.unwrap();
            assert_eq!((nth, date_total, pos, total), (2, 2, 3, 4));

            let (nth, date_total, pos, total, _created) =
                page_info_with(&pool, prev_day).await.unwrap();
            assert_eq!((nth, date_total, pos, total), (1, 1, 1, 4));

            let (nth, date_total, pos, total, _created) =
                page_info_with(&pool, next_day).await.unwrap();
            assert_eq!((nth, date_total, pos, total), (1, 1, 4, 4));

            // Invalid ids
            assert!(page_info_with(&pool, 0).await.is_none());
            assert!(page_info_with(&pool, 9999).await.is_none());

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn test_attach_points_groups_and_ignores_orphans() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let strokes = vec![
            StrokeData {
                id: 2,
                r: 1.0,
                g: 0.0,
                b: 0.0,
                width_scale: 1.0,
                points: vec![],
            },
            StrokeData {
                id: 5,
                r: 0.0,
                g: 1.0,
                b: 0.0,
                width_scale: 1.5,
                points: vec![],
            },
        ];
        let pts = vec![
            (2, 0, 0.0, 0.0, 2.0, 0.0),
            (2, 1, 1.0, 1.0, 3.0, 0.1),
            (5, 0, 10.0, 10.0, 2.0, 0.0),
            (5, 1, 20.0, 20.0, 2.0, 0.5),
            (99, 0, 9.0, 9.0, 9.0, 9.0), // orphan (only possible after the known strokes in the real JOIN query)
        ];
        let out = attach_points(strokes, pts);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].points.len(), 2);
        assert_eq!(out[0].points[1], (1.0, 1.0, 3.0, 0.1));
        assert_eq!(out[1].points.len(), 2);
        assert_eq!(out[1].points[0], (10.0, 10.0, 2.0, 0.0));
        // stroke without points keeps an empty list
        let empty = attach_points(
            vec![StrokeData {
                id: 1,
                r: 0.0,
                g: 0.0,
                b: 0.0,
                width_scale: 1.0,
                points: vec![],
            }],
            vec![],
        );
        assert!(empty[0].points.is_empty());
    }

    /// Strokes + thumbnails tables mirroring the real migration, for tests
    /// that exercise the thumbnail cache without touching the global DB.
    async fn add_thumb_tables(pool: &SqlitePool) {
        sqlx::query(
            "CREATE TABLE strokes (
                id INTEGER PRIMARY KEY,
                screen_id INTEGER NOT NULL REFERENCES screens(id),
                color_r REAL NOT NULL,
                color_g REAL NOT NULL,
                color_b REAL NOT NULL,
                width_scale REAL NOT NULL DEFAULT 1.0,
                created_at REAL NOT NULL,
                deleted_at REAL
            )",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE screen_thumbnails (
                screen_id INTEGER NOT NULL REFERENCES screens(id),
                max_size INTEGER NOT NULL,
                stroke_count INTEGER NOT NULL,
                max_stroke_id INTEGER NOT NULL,
                outline INTEGER NOT NULL DEFAULT 0,
                png BLOB NOT NULL,
                generated_at REAL NOT NULL,
                PRIMARY KEY (screen_id, max_size)
            )",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn add_stroke(pool: &SqlitePool, screen_id: i64, deleted: bool) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO strokes (screen_id, color_r, color_g, color_b, width_scale, created_at, deleted_at) \
             VALUES (?1, 1.0, 0.0, 0.0, 1.0, 1.0, ?2) RETURNING id",
        )
        .bind(screen_id)
        .bind(if deleted { Some(1.0f64) } else { None })
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[test]
    fn test_thumbnail_cache_lookup_store_purge() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            add_thumb_tables(&pool).await;
            let sid = add_screen(&pool, 1.0).await;
            let s1 = add_stroke(&pool, sid, false).await;
            let _s2 = add_stroke(&pool, sid, true).await; // soft-deleted: excluded

            // Version counts only live strokes
            let (count, max_id) = screen_stroke_version_with(&pool, sid).await;
            assert_eq!((count, max_id), (1, s1));

            // Miss → store → hit
            let png_a = vec![1u8, 2, 3];
            assert!(
                thumbnail_lookup_with(&pool, sid, 280, count, max_id, false)
                    .await
                    .is_none()
            );
            thumbnail_store_with(&pool, sid, 280, count, max_id, false, &png_a).await;
            assert_eq!(
                thumbnail_lookup_with(&pool, sid, 280, count, max_id, false).await,
                Some(png_a.clone())
            );

            // Any version-key change invalidates: outline / max_size / content
            assert!(
                thumbnail_lookup_with(&pool, sid, 280, count, max_id, true)
                    .await
                    .is_none()
            );
            assert!(
                thumbnail_lookup_with(&pool, sid, 128, count, max_id, false)
                    .await
                    .is_none()
            );
            let _s3 = add_stroke(&pool, sid, false).await;
            let (count2, max_id2) = screen_stroke_version_with(&pool, sid).await;
            assert_ne!((count2, max_id2), (count, max_id));
            assert!(
                thumbnail_lookup_with(&pool, sid, 280, count2, max_id2, false)
                    .await
                    .is_none()
            );

            // Re-store same key replaces (upsert), other max_size variant coexists
            let png_b = vec![9u8, 8, 7];
            thumbnail_store_with(&pool, sid, 280, count2, max_id2, false, &png_b).await;
            thumbnail_store_with(&pool, sid, 128, count2, max_id2, false, &png_b).await;
            assert_eq!(
                thumbnail_lookup_with(&pool, sid, 280, count2, max_id2, false).await,
                Some(png_b)
            );
            assert!(
                thumbnail_lookup_with(&pool, sid, 128, count2, max_id2, false)
                    .await
                    .is_some()
            );

            // Purge drops both variants
            thumbnails_purge_screen_with(&pool, sid).await;
            assert!(
                thumbnail_lookup_with(&pool, sid, 280, count2, max_id2, false)
                    .await
                    .is_none()
            );
            assert!(
                thumbnail_lookup_with(&pool, sid, 128, count2, max_id2, false)
                    .await
                    .is_none()
            );

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// The batched variants must agree with the per-screen ones, including
    /// soft-delete handling, size/outline keying and missing screens.
    #[test]
    fn test_thumbnail_batch_helpers() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            add_thumb_tables(&pool).await;
            let a = add_screen(&pool, 1.0).await;
            let b = add_screen(&pool, 1.0).await;
            let a1 = add_stroke(&pool, a, false).await;
            let _a2 = add_stroke(&pool, a, true).await; // soft-deleted: excluded
            let b1 = add_stroke(&pool, b, false).await;

            let ids = [a, b, 9999]; // 9999 has no strokes
            let versions = stroke_versions_many_with(&pool, &ids).await;
            assert_eq!(versions.get(&a), Some(&(1, a1)));
            assert_eq!(versions.get(&b), Some(&(1, b1)));
            assert!(!versions.contains_key(&9999));
            assert!(stroke_versions_many_with(&pool, &[]).await.is_empty());

            // Empty cache → nothing, and other sizes/outlines never leak in
            assert!(
                thumbnails_many_with(&pool, &ids, 280, false)
                    .await
                    .is_empty()
            );
            thumbnail_store_with(&pool, a, 280, 1, a1, false, &[1, 2, 3]).await;
            thumbnail_store_with(&pool, b, 128, 1, b1, false, &[4, 5, 6]).await;
            thumbnail_store_with(&pool, b, 280, 1, b1, true, &[7, 8, 9]).await;

            let got = thumbnails_many_with(&pool, &ids, 280, false).await;
            assert_eq!(got.len(), 1);
            assert_eq!(got.get(&a), Some(&(1, a1, vec![1u8, 2, 3])));
            assert!(
                thumbnails_many_with(&pool, &[b], 280, false)
                    .await
                    .is_empty()
            );
            assert_eq!(
                thumbnails_many_with(&pool, &[b], 128, false).await.get(&b),
                Some(&(1, b1, vec![4u8, 5, 6]))
            );
            assert_eq!(
                thumbnails_many_with(&pool, &[b], 280, true).await.get(&b),
                Some(&(1, b1, vec![7u8, 8, 9]))
            );

            // Purge is still per screen and drops the batch view too
            thumbnails_purge_screen_with(&pool, a).await;
            assert!(
                thumbnails_many_with(&pool, &ids, 280, false)
                    .await
                    .is_empty()
            );

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }
    async fn user_version(pool: &SqlitePool) -> i32 {
        sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn has_table(pool: &SqlitePool, table: &str) -> bool {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        )
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
        n > 0
    }

    async fn has_column(pool: &SqlitePool, table: &str, column: &str) -> bool {
        use sqlx::Row;
        sqlx::query(&format!("PRAGMA table_info({table})"))
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .any(|r| {
                r.try_get::<String, _>("name")
                    .map(|n| n == column)
                    .unwrap_or(false)
            })
    }

    /// schema 版本与迁移: 全新库、老库升级、重复执行、以及"更新版本写过的库"。
    /// 这是数据安全的地基 —— 迁移失败必须中止, 而不是带着半个 schema 继续跑。
    #[test]
    fn test_schema_version_and_migrations() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            // 1) 全新库: 建表后版本号落到 SCHEMA_VERSION, 且重复执行不报错
            let (pool, path) = raw_temp_pool().await;
            migrate_with(&pool).await.expect("全新库迁移");
            assert_eq!(user_version(&pool).await, SCHEMA_VERSION);
            migrate_with(&pool).await.expect("重复迁移应幂等(每次启动都会跑)");
            pool.close().await;
            let _ = std::fs::remove_file(&path);

            // 2) 老库: 缺 edited / deleted_at / t, 版本 0 → 迁移补齐并升版本
            let (pool, path) = raw_temp_pool().await;
            for sql in [
                "CREATE TABLE screens (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at REAL NOT NULL, screen_w INTEGER NOT NULL, screen_h INTEGER NOT NULL)",
                "CREATE TABLE strokes (id INTEGER PRIMARY KEY, screen_id INTEGER NOT NULL, color_r REAL NOT NULL, color_g REAL NOT NULL, color_b REAL NOT NULL, width_scale REAL NOT NULL DEFAULT 1.0, created_at REAL NOT NULL)",
                "CREATE TABLE points (stroke_id INTEGER NOT NULL, seq INTEGER NOT NULL, x REAL NOT NULL, y REAL NOT NULL, width REAL NOT NULL, PRIMARY KEY (stroke_id, seq))",
                "CREATE TABLE infinite_strokes (id INTEGER PRIMARY KEY, color_r REAL NOT NULL, color_g REAL NOT NULL, color_b REAL NOT NULL, width_scale REAL NOT NULL DEFAULT 1.0, created_at REAL NOT NULL)",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            migrate_with(&pool).await.expect("老库升级");
            assert_eq!(user_version(&pool).await, SCHEMA_VERSION);
            for (table, column) in [
                ("screens", "edited"),
                ("screens", "deleted_at"),
                ("screens", "order_index"),
                ("strokes", "deleted_at"),
                ("infinite_strokes", "deleted_at"),
                ("points", "t"),
            ] {
                assert!(
                    has_column(&pool, table, column).await,
                    "迁移后仍缺列 {table}.{column}"
                );
            }
            pool.close().await;
            let _ = std::fs::remove_file(&path);

            // 3) 更新版本的 glaspen2 写过的库: 必须拒绝打开
            let (pool, path) = raw_temp_pool().await;
            sqlx::query(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
                .execute(&pool)
                .await
                .unwrap();
            let err = migrate_with(&pool)
                .await
                .expect_err("来自更新版本的库必须被拒绝");
            assert!(
                err.contains("请升级程序"),
                "错误信息要能直接指导用户, 实际是: {err}"
            );
            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// 迁移必须整体成功或整体回滚: 注入中途失败后, 已执行了一半的建表/加列
    /// 不能留在库里(否则下次启动看到一个"半套 schema + 旧版本号"的库);
    /// 回滚后正常迁移仍能从干净状态成功。
    #[test]
    fn test_migration_is_atomic_on_failure() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            // 老库(v0): 只有最基础的三张表 + 一行数据
            for sql in [
                "CREATE TABLE screens (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at REAL NOT NULL, screen_w INTEGER NOT NULL, screen_h INTEGER NOT NULL)",
                "CREATE TABLE strokes (id INTEGER PRIMARY KEY, screen_id INTEGER NOT NULL, color_r REAL NOT NULL, color_g REAL NOT NULL, color_b REAL NOT NULL, width_scale REAL NOT NULL DEFAULT 1.0, created_at REAL NOT NULL)",
                "CREATE TABLE points (stroke_id INTEGER NOT NULL, seq INTEGER NOT NULL, x REAL NOT NULL, y REAL NOT NULL, width REAL NOT NULL, PRIMARY KEY (stroke_id, seq))",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            sqlx::query(
                "INSERT INTO screens (created_at, screen_w, screen_h) VALUES (1.0, 100, 100)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO strokes (id, screen_id, color_r, color_g, color_b, created_at) \
                 VALUES (1, 1, 0.0, 0.0, 0.0, 1.0)",
            )
            .execute(&pool)
            .await
            .unwrap();

            let err = migrate_with_hook(&pool, Some(2))
                .await
                .expect_err("注入失败必须上报");
            assert!(err.contains("测试注入"), "错误信息要能定位: {err}");

            // 回滚: 版本号保持原值, 半套 schema 不落库
            assert_eq!(user_version(&pool).await, 0, "失败后版本号必须保持原值");
            assert!(
                !has_table(&pool, "bubble_messages").await,
                "事务内新建的表必须整体回滚"
            );
            assert!(
                !has_table(&pool, "user_settings").await,
                "事务内新建的表必须整体回滚"
            );
            assert!(
                !has_column(&pool, "screens", "edited").await,
                "事务内加的列必须整体回滚"
            );
            assert!(!has_column(&pool, "points", "t").await);
            let screens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
                .fetch_one(&pool)
                .await
                .unwrap();
            let strokes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM strokes")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!((screens, strokes), (1, 1), "旧数据必须原样在");

            // 回滚后的库仍是干净的老库: 正常迁移应成功, 且旧数据保留
            migrate_with(&pool)
                .await
                .expect("回滚后正常迁移应成功");
            assert_eq!(user_version(&pool).await, SCHEMA_VERSION);
            assert!(has_column(&pool, "screens", "edited").await);
            assert!(has_column(&pool, "points", "t").await);
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM screens")
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT order_index FROM screens")
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                1,
                "v2 之前的老库要按 id 回填页序"
            );

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// 迁移前备份: 损坏/截断的旧备份不能被"文件已存在"挡成永久缺角 ——
    /// 必须校验、挪走、重新生成一份可用的; 临时文件不残留。
    #[test]
    fn test_backup_before_migration_validates_and_regenerates() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "glaspen2_migbak_{}_{}",
                std::process::id(),
                DB_COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("glaspen2.db");
            let pool = SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            // 老库(v0)有数据 —— 备份里必须能看到
            sqlx::query(
                "CREATE TABLE screens (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at REAL NOT NULL, screen_w INTEGER NOT NULL, screen_h INTEGER NOT NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO screens (created_at, screen_w, screen_h) VALUES (1.0, 100, 100)",
            )
            .execute(&pool)
            .await
            .unwrap();

            // 上一次备份中途失败留下的垃圾文件
            let bak = dir.join("glaspen2.db.before-v0");
            std::fs::write(&bak, b"this is not a database").unwrap();

            backup_before_migration(&pool, &db_path)
                .await
                .expect("坏备份应被校验发现并重新生成");

            // 新备份必须可打开、结构完整、版本与数据都对
            let vp = SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&bak)
                    .create_if_missing(false)
                    .read_only(true),
            )
            .await
            .unwrap();
            let check: String = sqlx::query_scalar("PRAGMA quick_check")
                .fetch_one(&vp)
                .await
                .unwrap();
            assert_eq!(check, "ok");
            let ver: i32 = sqlx::query_scalar("PRAGMA user_version")
                .fetch_one(&vp)
                .await
                .unwrap();
            assert_eq!(ver, 0, "备份必须记录迁移前版本");
            let screens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
                .fetch_one(&vp)
                .await
                .unwrap();
            assert_eq!(screens, 1);
            vp.close().await;

            let names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names.iter().any(|n| n.contains(".corrupt-")),
                "坏备份应被挪走留证, 实际: {names:?}"
            );
            assert!(
                !names.iter().any(|n| n.contains(".tmp-")),
                "临时文件不应残留, 实际: {names:?}"
            );

            pool.close().await;
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn test_reorder_screen_and_navigation() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = temp_pool().await;
            migrate_with(&pool).await.unwrap();
            let p1 = add_screen(&pool, 1000.0).await;
            let p2 = add_screen(&pool, 2000.0).await;
            let p3 = add_screen(&pool, 3000.0).await;

            // 初始序 [1,2,3]: p3 移到 p1 前 → [3,1,2]
            reorder_screen_with(&pool, p3, p1, true).await.unwrap();
            let order: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM screens WHERE deleted_at IS NULL ORDER BY order_index",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(order, vec![p3, p1, p2], "重排后顺序");

            // 翻页跟随新序: p1 的上一页 = p3, 下一页 = p2
            assert_eq!(prev_screen_with(&pool, p1).await, Some(p3));
            assert_eq!(next_screen_with(&pool, p1).await, Some(p2));
            assert_eq!(prev_screen_with(&pool, p3).await, None, "p3 已是首页");

            // 移到末尾: p3 移到 p2 后 → [1,2,3]
            reorder_screen_with(&pool, p3, p2, false).await.unwrap();
            let order: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM screens WHERE deleted_at IS NULL ORDER BY order_index",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(order, vec![p1, p2, p3]);

            // 序号密集重编号(1..N, 无空洞)
            let ois: Vec<i64> = sqlx::query_scalar(
                "SELECT order_index FROM screens WHERE deleted_at IS NULL ORDER BY order_index",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(ois, vec![1, 2, 3]);

            // 软删页不参与: 删 p2 → [1,3], p1 的下一页 = p3
            sqlx::query("UPDATE screens SET deleted_at = 1 WHERE id = ?1")
                .bind(p2)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(next_screen_with(&pool, p1).await, Some(p3));

            // 锚点不存在 → 报错(跨笔记本误传拦截)
            assert!(reorder_screen_with(&pool, p1, 9999, true).await.is_err());

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// 备份 → 继续画 → 从备份合并恢复: 现有数据不丢, 备份里的内容回来。
    /// 这是"库损坏/换机不丢笔迹史"那条承诺的具体形式。
    #[test]
    fn test_backup_then_restore_merge() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            migrate_with(&pool).await.unwrap();

            // 线上库: 2 页, 第 1 页一笔一点
            for _ in 0..2 {
                sqlx::query(
                    "INSERT INTO screens (created_at, screen_w, screen_h) VALUES (1.0, 100, 100)",
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query(
                "INSERT INTO strokes (id, screen_id, color_r, color_g, color_b, width_scale, created_at) \
                 VALUES (1, 1, 0.0, 0.0, 0.0, 1.0, 1.0)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO points (stroke_id, seq, x, y, width, t) VALUES (1, 0, 1.0, 2.0, 3.0, 0.0)")
                .execute(&pool)
                .await
                .unwrap();

            // 备份
            let backup = path.with_extension("bak.db");
            backup_to_with(&pool, &backup).await.expect("备份应成功");
            assert!(backup.exists());

            // 备份文件本身必须是可打开的 glaspen2 库, 且带着当前 schema 版本
            let backup_pool = SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(&backup),
            )
            .await
            .unwrap();
            assert_eq!(user_version(&backup_pool).await, SCHEMA_VERSION);
            let backup_screens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
                .fetch_one(&backup_pool)
                .await
                .unwrap();
            assert_eq!(backup_screens, 2);
            backup_pool.close().await;

            // 备份之后又画了一页一笔(恢复时不能被抹掉)
            sqlx::query(
                "INSERT INTO screens (created_at, screen_w, screen_h) VALUES (1.0, 100, 100)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO strokes (id, screen_id, color_r, color_g, color_b, width_scale, created_at) \
                 VALUES (2, 3, 0.0, 0.0, 0.0, 1.0, 1.0)",
            )
            .execute(&pool)
            .await
            .unwrap();

            let pages = restore_merge_from_with(&pool, &backup)
                .await
                .expect("恢复应成功");
            assert_eq!(pages, 3, "合并恢复: 备份的 2 页 + 备份后新画的 1 页");
            let strokes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM strokes")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(strokes, 2, "两边的笔迹都要在");
            let points: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM points")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(points, 1, "备份里的点要回来");

            // 损坏/非备份文件必须被拒绝, 而不是把库写坏
            let junk = path.with_extension("junk.db");
            std::fs::write(&junk, b"this is not a database").unwrap();
            assert!(
                restore_merge_from_with(&pool, &junk).await.is_err(),
                "非数据库文件必须被拒绝"
            );

            // 来自更新版本的备份同样拒绝
            let future = path.with_extension("future.db");
            {
                let fp = SqlitePool::connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(&future)
                        .create_if_missing(true),
                )
                .await
                .unwrap();
                sqlx::query(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
                    .execute(&fp)
                    .await
                    .unwrap();
                fp.close().await;
            }
            let err = restore_merge_from_with(&pool, &future)
                .await
                .expect_err("更新版本的备份必须被拒绝");
            assert!(err.contains("请升级程序"), "错误信息要能指导用户: {err}");

            pool.close().await;
            for f in [&path, &backup, &junk, &future] {
                let _ = std::fs::remove_file(f);
            }
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn migrate_legacy_db_copies_once_and_never_clobbers() {
        let dir = std::env::temp_dir().join(format!("glaspen2_migrate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("legacy.db");
        let new_path = dir.join("persistent.db");

        // 无旧库:什么都不做
        super::migrate_legacy_db(&legacy, &new_path);
        assert!(!new_path.exists());

        // 有旧库(含 -wal):整体搬过去
        std::fs::write(&legacy, b"db-bytes").unwrap();
        std::fs::write(dir.join("legacy.db-wal"), b"wal-bytes").unwrap();
        super::migrate_legacy_db(&legacy, &new_path);
        assert_eq!(std::fs::read(&new_path).unwrap(), b"db-bytes");
        assert_eq!(
            std::fs::read(dir.join("persistent.db-wal")).unwrap(),
            b"wal-bytes"
        );

        // 持久库已存在:旧库不得覆盖它
        std::fs::write(&legacy, b"stale").unwrap();
        super::migrate_legacy_db(&legacy, &new_path);
        assert_eq!(std::fs::read(&new_path).unwrap(), b"db-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v4 迁移: 旧 strokes_json 文本转为 strokes_pb BLOB, 旧列/表消失。
    #[test]
    fn bubble_messages_v4_migrates_json_to_pb() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            sqlx::query(
                "CREATE TABLE bubble_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    device TEXT NOT NULL,
                    ts_ms INTEGER NOT NULL,
                    strokes_json TEXT NOT NULL
                )",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO bubble_messages (device, ts_ms, strokes_json) VALUES ('dev', 123, ?1)",
            )
            .bind(r#"[{"rgb":16711736,"w":1.5,"g":42,"pts":[1.0,2.0,3.0,4.5,5.5,6.5]}]"#)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("PRAGMA user_version = 3")
                .execute(&pool)
                .await
                .unwrap();
            migrate_with(&pool).await.unwrap();

            let cols: Vec<String> = sqlx::query("PRAGMA table_info(bubble_messages)")
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .filter_map(|r| sqlx::Row::try_get::<String, _>(r, "name").ok())
                .collect();
            assert!(cols.iter().any(|c| c == "strokes_pb"));
            assert!(!cols.iter().any(|c| c == "strokes_json"));

            let rows = load_bubble_messages_with(&pool, 10).await;
            assert_eq!(rows.len(), 1);
            use prost::Message;
            let msg = glaspen_ipc::proto::BubbleMessage::decode(rows[0].strokes_pb.as_slice())
                .expect("迁移后应为合法 protobuf");
            assert_eq!(msg.strokes.len(), 1);
            assert_eq!(msg.strokes[0].rgb, 16711736);
            assert_eq!(msg.strokes[0].gap_ms, 42);
            assert_eq!(msg.strokes[0].points[1].x, 4.5);
            let _ = std::fs::remove_file(path);
        });
    }

    /// v5 迁移: user_settings.shortcuts JSON → shortcuts 表, 旧行删除。
    #[test]
    fn shortcuts_v5_migrates_json_to_table() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            sqlx::query("CREATE TABLE user_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO user_settings (key, value) VALUES ('shortcuts', ?1)")
                .bind(r#"{"undo":"cmd+ctrl+Z","redo":""}"#)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("PRAGMA user_version = 4")
                .execute(&pool)
                .await
                .unwrap();
            migrate_with(&pool).await.unwrap();

            let map = load_shortcuts_with(&pool).await;
            assert_eq!(map.get("undo").map(String::as_str), Some("cmd+ctrl+Z"));
            assert_eq!(map.get("redo").map(String::as_str), Some(""));
            let old: Option<String> =
                sqlx::query_scalar("SELECT value FROM user_settings WHERE key = 'shortcuts'")
                    .fetch_optional(&pool)
                    .await
                    .unwrap();
            assert!(old.is_none(), "旧 JSON 行应被删除");

            let replaced = std::collections::BTreeMap::from([(
                "page_next".to_string(),
                "cmd+ctrl+1".to_string(),
            )]);
            save_shortcuts_with(&pool, &replaced).await;
            let map = load_shortcuts_with(&pool).await;
            assert_eq!(map.len(), 1);
            assert_eq!(map.get("page_next").map(String::as_str), Some("cmd+ctrl+1"));
            let _ = std::fs::remove_file(path);
        });
    }

    /// 气泡消息落库/按最近 N 条升序读回; limit=0 返回空。
    #[test]
    fn bubble_messages_insert_and_load() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            migrate_with(&pool).await.unwrap();

            let first = insert_bubble_message_with(&pool, "dev-a", 1_000, b"first-pb-blob")
                .await
                .expect("第一条应写入");
            let second = insert_bubble_message_with(&pool, "dev-b", 2_000, b"second-pb-blob")
                .await
                .expect("第二条应写入");
            assert!(second > first);

            let rows = load_bubble_messages_with(&pool, 10).await;
            assert_eq!(rows.len(), 2);
            // 按 id 升序(面板从上到下)
            assert_eq!(rows[0].id, first);
            assert_eq!(rows[0].device, "dev-a");
            assert_eq!(rows[0].ts_ms, 1_000);
            assert!(!rows[0].strokes_pb.is_empty());
            assert_eq!(rows[1].id, second);

            // 只取最近一条
            let newest = load_bubble_messages_with(&pool, 1).await;
            assert_eq!(newest.len(), 1);
            assert_eq!(newest[0].id, second);
            assert!(load_bubble_messages_with(&pool, 0).await.is_empty());

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }

    /// 跨平台设置键: Windows 面板用的 camelCase 键与 macOS 的 snake_case 键
    /// 现在落到同一条记录; 旧库里的别名行在启动迁移时被合并(跨平台备份可互换)。
    #[test]
    fn test_cross_platform_setting_keys() {
        let _g = crate::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        runtime().block_on(async {
            let (pool, path) = raw_temp_pool().await;
            migrate_with(&pool).await.unwrap();

            // 写 Windows 键 → 规范键/别名键都能读出同一个值
            save_setting_with(&pool, "frostedGlass", "1").await;
            assert_eq!(
                load_setting_with(&pool, "glass_enabled").await.as_deref(),
                Some("1")
            );
            assert_eq!(
                load_setting_with(&pool, "frostedGlass").await.as_deref(),
                Some("1")
            );
            // 落库只剩规范化后的键
            let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM user_settings")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert!(keys.contains(&"glass_enabled".to_string()));
            assert!(!keys.contains(&"frostedGlass".to_string()));

            // D1: core 统一落库按面板键写规范 snake 键; 两端启动恢复读取的是
            // snake 字面量(如 "grid_size"), 必须能读到, 否则重启丢设置。
            for (panel_key, restore_key, value) in [
                ("gridSize", "grid_size", "40"),
                ("gifFps", "gif_fps", "15"),
                ("chatApiBase", "chat_api_base", "http://127.0.0.1:1"),
                ("showFreeCanvas", "show_free_canvas", "1"),
            ] {
                save_setting_with(&pool, panel_key, value).await;
                assert_eq!(
                    load_setting_with(&pool, restore_key).await.as_deref(),
                    Some(value),
                    "面板键 {panel_key} 落库后, 恢复路径读 {restore_key} 应拿到同一个值"
                );
                assert_eq!(
                    load_setting_with(&pool, panel_key).await.as_deref(),
                    Some(value),
                    "面板键 {panel_key} 本身也应可读(协议层兼容)"
                );
            }

            // 模拟 0.5.x Windows 旧库: 只有别名行; 启动迁移后并入规范键
            sqlx::query(
                "INSERT OR REPLACE INTO user_settings (key, value) VALUES ('invertInk', '1')",
            )
            .execute(&pool)
            .await
            .unwrap();
            migrate_setting_keys(&pool).await;
            assert_eq!(
                load_setting_with(&pool, "invert_ink").await.as_deref(),
                Some("1")
            );
            assert!(
                load_setting_with(&pool, "invertInk").await.is_some(),
                "读别名仍应兼容(回落到规范键)"
            );
            let alias_rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM user_settings WHERE key = 'invertInk'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(alias_rows, 0, "迁移后旧别名行应被删除");

            // 两边都有值: 规范键优先, 别名被清掉
            sqlx::query(
                "INSERT OR REPLACE INTO user_settings (key, value) VALUES ('soft_shadow', '0')",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT OR REPLACE INTO user_settings (key, value) VALUES ('softShadow', '1')",
            )
            .execute(&pool)
            .await
            .unwrap();
            migrate_setting_keys(&pool).await;
            assert_eq!(
                load_setting_with(&pool, "softShadow").await.as_deref(),
                Some("0"),
                "规范键已存在时不能被别名覆盖"
            );

            pool.close().await;
            let _ = std::fs::remove_file(&path);
        });
    }
}

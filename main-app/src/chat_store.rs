//! ChatStoreActor — actix actor wrapping SQLite-backed chat history.
//!
//! Each row stores role + content with a timestamp.
//!
//! ## Messages
//!
//! | Message             | Response           | Description                    |
//! |---------------------|--------------------|--------------------------------|
//! | `FetchRecent`       | `Vec<Record>`      | Load recent N records          |
//! | `AppendRecord`      | `()`               | Insert one message             |
//! | `AppendPair`        | `()`               | Insert user + assistant pair   |
//! | `ListChatSessions`  | `Vec<ChatSessionSummary>` | List per-peer sessions |
//! | `ClearAll`          | `usize`            | Delete all records             |

use actix::prelude::*;
use plugin_interface::{
    AppendChatFile, AppendChatImage, AppendChatRecord, ChatHistoryRecord, ChatStoreMsg,
    ChatStoreResponse, FetchChatHistory,
};
use rusqlite::{params, Connection, OptionalExtension, Result as SqlResult};

// ── 跨平台身份别名 ───────────────────────────────────────────────────────────
//
// 同一个人在 telegram / android / 微信各有各的 peer_id。记忆海那层按主身份归并，
// 但「谁是主人」这件事在宿主这边：主人六月份绑的是 telegram，现在人在手机上，
// 若只比字符串就会把主人当访客，注入「保持克制」的关系提示。
//
// 所以这里也读同一份 `MEMORY_PEER_ALIASES`（`alias=canonical,...`），
// 判断主人时两边都先归一到主身份再比。

/// 解析别名配置（与 memory-plugin 同格式，逗号/分号/换行分隔）。
pub fn parse_peer_aliases(raw: &str) -> std::collections::HashMap<String, String> {
    raw.split([';', ',', '\n'])
        .filter_map(|item| {
            let (alias, canonical) = item.split_once('=')?;
            let (alias, canonical) = (alias.trim(), canonical.trim());
            if alias.is_empty() || canonical.is_empty() || alias == canonical {
                return None;
            }
            Some((alias.to_string(), canonical.to_string()))
        })
        .collect()
}

/// 别名映射（读一次缓存；进程内配置不会变）。
fn peer_aliases() -> &'static std::collections::HashMap<String, String> {
    static ALIASES: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    ALIASES.get_or_init(|| {
        parse_peer_aliases(&std::env::var("MEMORY_PEER_ALIASES").unwrap_or_default())
    })
}

/// peer 归一化：别名 → 主身份，最多跟 4 跳（防配置成环）。
pub fn resolve_peer_alias(peer: &str) -> String {
    resolve_with(peer_aliases(), peer)
}

/// 纯函数版本（可测）：给定映射把 peer 追到主身份。
fn resolve_with(aliases: &std::collections::HashMap<String, String>, peer: &str) -> String {
    let mut cur = peer.trim().to_string();
    for _ in 0..4 {
        match aliases.get(&cur) {
            Some(next) if !next.is_empty() && *next != cur => cur = next.clone(),
            _ => break,
        }
    }
    cur
}

// ── Records ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Record {
    pub role: String,
    pub content: String,
    pub created_at: String,
    /// Full OpenAI message JSON (supports tool_calls, tool role, etc.).
    /// NULL for legacy records.
    pub message_json: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatSessionSummary {
    pub peer_id: String,
    pub title: String,
    pub summary: String,
    pub message_count: usize,
    pub first_message_at: String,
    pub last_message_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct ChatLongSummary {
    pub summary: String,
    pub summarized_until_id: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct LongSummaryRecord {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct LongSummaryBatch {
    pub peer_id: String,
    pub existing_summary: String,
    pub summarized_until_id: i64,
    pub records: Vec<LongSummaryRecord>,
}

// ── Messages ─────────────────────────────────────────────────────────────────

/// Fetch the most recent N records (oldest first).
#[derive(Message)]
#[rtype(result = "Vec<Record>")]
pub struct FetchRecent {
    pub limit: usize,
    pub peer_id: String,
}

/// 最近若干条用户发来的图片（服务端缓存文件名 + 收到时间），供聊天上下文与生图工具复用。
///
/// 图片文件本身已由 `AppendChatImage` 落在 `data/chat_images/`，这里只查元数据；
/// 进程重启后内存里的 base64 缓存会丢，但这条记录仍在，生图时按路径重新读盘即可。
#[derive(Message)]
#[rtype(result = "Vec<RecentUserImage>")]
pub struct FetchRecentUserImages {
    pub peer_id: String,
    pub limit: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecentUserImage {
    pub file_name: String,
    pub created_at: String,
}

/// Append a single message.
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendRecord {
    pub role: String,
    pub content: String,
    pub peer_id: String,
}

/// Append a user + assistant pair atomically.
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendPair {
    pub user_msg: String,
    pub assistant_msg: String,
    pub peer_id: String,
}

/// Clear all records in the database.
#[derive(Message)]
#[rtype(result = "usize")]
pub struct ClearAll;

/// Clear history + session summary for a single peer (used by the phone's
/// 「清空聊天记录」: the server is the source of truth for chat history, so
/// clearing locally without clearing here would just bring the messages back).
#[derive(Message)]
#[rtype(result = "usize")]
pub struct ClearPeer {
    pub peer_id: String,
}

/// Append a full OpenAI-format message JSON to the history.
/// Supports tool_calls, tool role, and standard user/assistant/system messages.
/// Also extracts role+content for backward compatibility with legacy queries.
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendJsonMessage {
    /// Serialized OpenAI message JSON string.
    pub message_json: String,
    /// Peer identity, format: "{source}:{platform_unique_id}".
    pub peer_id: String,
}

/// Ensure owner peer is bound. First valid peer becomes owner permanently.
#[derive(Message)]
#[rtype(result = "Option<String>")]
pub struct EnsureOwnerPeer {
    pub peer_id: String,
}

#[derive(Message)]
#[rtype(result = "Vec<ChatSessionSummary>")]
pub struct ListChatSessions {
    pub peer_id: Option<String>,
    pub limit: usize,
}

#[derive(Message)]
#[rtype(result = "Option<ChatSessionSummary>")]
pub struct RefreshChatSession {
    pub peer_id: String,
}

#[derive(Message)]
#[rtype(result = "Option<ChatLongSummary>")]
pub struct GetChatLongSummary {
    pub peer_id: String,
}

#[derive(Message)]
#[rtype(result = "Option<LongSummaryBatch>")]
pub struct FetchLongSummaryBatch {
    pub peer_id: String,
    pub keep_recent: usize,
    pub batch_size: usize,
}

#[derive(Message)]
#[rtype(result = "Option<ChatLongSummary>")]
pub struct UpdateLongSummary {
    pub peer_id: String,
    pub summary: String,
    pub summarized_until_id: i64,
}

// ── Actor ────────────────────────────────────────────────────────────────────

pub struct ChatStoreActor {
    conn: Connection,
}

impl ChatStoreActor {
    /// Open or create the SQLite database.
    pub fn open(path: &str) -> SqlResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chat_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                peer_id TEXT DEFAULT '',
                message_json TEXT DEFAULT NULL,
                image_name TEXT DEFAULT NULL,
                file_name TEXT DEFAULT NULL,
                file_size INTEGER DEFAULT NULL,
                file_mime TEXT DEFAULT NULL,
                file_stored TEXT DEFAULT NULL,
                visible INTEGER NOT NULL DEFAULT 1,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );",
        )?;
        // 平滑升级旧库：追加 message_json/peer_id 列（已存在则忽略）
        let _ = conn
            .execute_batch("ALTER TABLE chat_history ADD COLUMN message_json TEXT DEFAULT NULL");
        let _ = conn.execute_batch("ALTER TABLE chat_history ADD COLUMN peer_id TEXT DEFAULT ''");
        // 图片消息：单独一列存文件名（`/api/chat/image/<name>`），
        // 不塞 message_json —— 那列会被原样当作模型消息发出去。
        let _ = conn
            .execute_batch("ALTER TABLE chat_history ADD COLUMN image_name TEXT DEFAULT NULL");
        // 数据修复：早期版本把整条 message_json 写进了 image_name，历史接口据此
        // 拼出 `/api/chat/image/{"content":"…","role":"user"}` 这类必然 404 的假
        // 图片地址。这里一次性把 JSON 形态的脏值清掉（只认 JSON 特征，不动正常文件名）。
        let _ = conn.execute(
            "UPDATE chat_history SET image_name = NULL
              WHERE image_name IS NOT NULL
                AND (INSTR(image_name, '{') > 0 OR INSTR(image_name, '\"') > 0)",
            [],
        );
        // 文件消息：原始名 / 大小 / MIME / 服务端缓存文件名，
        // 读的时候 file_stored 拼成 `/api/chat/file/<name>` 给手机端下载。
        let _ = conn.execute_batch(
            "ALTER TABLE chat_history ADD COLUMN file_name TEXT DEFAULT NULL;
             ALTER TABLE chat_history ADD COLUMN file_size INTEGER DEFAULT NULL;
             ALTER TABLE chat_history ADD COLUMN file_mime TEXT DEFAULT NULL;
             ALTER TABLE chat_history ADD COLUMN file_stored TEXT DEFAULT NULL;",
        );
        // 可见性：工具行 / 空 assistant tool_calls 行 / 通话转写只进 LLM 上下文，
        // 不该出现在手机端的聊天历史里。旧库按默认值 1 回填成可见。
        let _ = conn.execute_batch(
            "ALTER TABLE chat_history ADD COLUMN visible INTEGER NOT NULL DEFAULT 1",
        );
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_created ON chat_history(created_at);
            CREATE INDEX IF NOT EXISTS idx_peer_id_id ON chat_history(peer_id, id);
            CREATE TABLE IF NOT EXISTS owner_binding (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                owner_peer_id TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE IF NOT EXISTS chat_sessions (
                peer_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                summary TEXT NOT NULL DEFAULT '',
                long_summary TEXT NOT NULL DEFAULT '',
                summarized_until_id INTEGER NOT NULL DEFAULT 0,
                long_summary_updated_at DATETIME DEFAULT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                first_message_at DATETIME DEFAULT NULL,
                last_message_at DATETIME DEFAULT NULL,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );",
        )?;
        let _ = conn.execute_batch(
            "ALTER TABLE chat_sessions ADD COLUMN long_summary TEXT NOT NULL DEFAULT ''",
        );
        let _ = conn.execute_batch(
            "ALTER TABLE chat_sessions ADD COLUMN summarized_until_id INTEGER NOT NULL DEFAULT 0",
        );
        let _ = conn.execute_batch(
            "ALTER TABLE chat_sessions ADD COLUMN long_summary_updated_at DATETIME DEFAULT NULL",
        );
        let _ = rebuild_all_session_metadata(&conn);
        Ok(Self { conn })
    }

    /// Default database file path.
    pub fn db_path() -> std::path::PathBuf {
        std::path::PathBuf::from("data/chat_history.db")
    }
}

impl Actor for ChatStoreActor {
    type Context = Context<Self>;

    fn started(&mut self, _ctx: &mut Self::Context) {
        log::info!("[ChatStoreActor] started");
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────────

fn recent_record_from_row(row: &rusqlite::Row<'_>) -> SqlResult<Record> {
    Ok(Record {
        role: row.get(0)?,
        content: row.get(1)?,
        created_at: row.get(2)?,
        message_json: row.get(3)?,
    })
}

/// 供 LLM 最近上下文使用的取数（与 Handler 解耦，便于单测）。
///
/// 空正文的图片/文件行（AppendChatImage/AppendChatFile，content = ''、
/// message_json = NULL）不能进这里：会被当成空 user 消息发给上游，或挤掉真正的文本。
/// 用户图片在 LLM 上下文里由 LlmActor 另存的占位文本行代表，不会丢信息。
fn fetch_recent_records(conn: &Connection, limit: usize, peer_id: &str) -> Vec<Record> {
    let sql_scoped = "SELECT role, content, created_at, message_json FROM (
        SELECT id, role, content, created_at, message_json FROM chat_history
            WHERE peer_id = ?2
              AND (TRIM(content) <> '' OR message_json IS NOT NULL)
            ORDER BY id DESC
            LIMIT ?1
        ) ORDER BY id ASC";
    let sql_global = "SELECT role, content, created_at, message_json FROM (
        SELECT id, role, content, created_at, message_json FROM chat_history
            WHERE (TRIM(content) <> '' OR message_json IS NOT NULL)
            ORDER BY id DESC
            LIMIT ?1
        ) ORDER BY id ASC";
    let sql = if peer_id.is_empty() {
        sql_global
    } else {
        sql_scoped
    };

    let Ok(mut stmt) = conn.prepare(sql) else {
        return vec![];
    };
    let rows = if peer_id.is_empty() {
        stmt.query_map(params![limit as i64], recent_record_from_row)
    } else {
        stmt.query_map(params![limit as i64, peer_id], recent_record_from_row)
    };
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            log::error!("[ChatStoreActor] FetchRecent failed: {}", e);
            vec![]
        }
    }
}

impl Handler<FetchRecent> for ChatStoreActor {
    type Result = Vec<Record>;

    fn handle(&mut self, msg: FetchRecent, _ctx: &mut Self::Context) -> Self::Result {
        fetch_recent_records(&self.conn, msg.limit, &msg.peer_id)
    }
}

fn fetch_recent_user_images(
    conn: &Connection,
    peer_id: &str,
    limit: usize,
) -> Vec<RecentUserImage> {
    let peer_id = peer_id.trim();
    if peer_id.is_empty() || limit == 0 {
        return vec![];
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT image_name, created_at FROM chat_history
          WHERE peer_id = ?1 AND role = 'user'
            AND image_name IS NOT NULL
          ORDER BY id DESC
          LIMIT ?2",
    ) else {
        return vec![];
    };
    let rows = stmt.query_map(params![peer_id, limit as i64], |row| {
        Ok(RecentUserImage {
            file_name: row.get(0)?,
            created_at: row.get(1)?,
        })
    });
    match rows {
        Ok(iter) => iter
            .filter_map(|row| row.ok())
            .filter(|image| image_basename_for_context(&image.file_name).is_some())
            .collect(),
        Err(e) => {
            log::error!("[ChatStoreActor] FetchRecentUserImages failed: {}", e);
            vec![]
        }
    }
}

impl Handler<FetchRecentUserImages> for ChatStoreActor {
    type Result = Vec<RecentUserImage>;

    fn handle(&mut self, msg: FetchRecentUserImages, _ctx: &mut Self::Context) -> Self::Result {
        fetch_recent_user_images(&self.conn, &msg.peer_id, msg.limit)
    }
}

impl Handler<EnsureOwnerPeer> for ChatStoreActor {
    type Result = Option<String>;

    fn handle(&mut self, msg: EnsureOwnerPeer, _ctx: &mut Self::Context) -> Self::Result {
        if msg.peer_id.trim().is_empty() {
            return None;
        }

        let existing = self.conn.query_row(
            "SELECT owner_peer_id FROM owner_binding WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        );

        match existing {
            Ok(owner) => {
                // 跨平台别名：主人换了平台也还是同一个人，别按字符串判成访客。
                if resolve_peer_alias(&owner) == resolve_peer_alias(&msg.peer_id) {
                    Some(msg.peer_id)
                } else {
                    Some(owner)
                }
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                if let Err(e) = self.conn.execute(
                    "INSERT OR IGNORE INTO owner_binding (id, owner_peer_id) VALUES (1, ?1)",
                    params![msg.peer_id.clone()],
                ) {
                    log::error!("[ChatStoreActor] EnsureOwnerPeer insert failed: {}", e);
                    return None;
                }
                // 首次绑定主人后，把旧的无 peer 历史归档给主人。
                if let Err(e) = self.conn.execute(
                    "UPDATE chat_history SET peer_id = ?1 WHERE peer_id IS NULL OR peer_id = ''",
                    params![msg.peer_id.clone()],
                ) {
                    log::error!("[ChatStoreActor] EnsureOwnerPeer backfill failed: {}", e);
                }
                refresh_session_metadata_best_effort(&self.conn, &msg.peer_id);
                self.conn
                    .query_row(
                        "SELECT owner_peer_id FROM owner_binding WHERE id = 1",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .ok()
            }
            Err(e) => {
                log::error!("[ChatStoreActor] EnsureOwnerPeer query failed: {}", e);
                None
            }
        }
    }
}

impl Handler<AppendRecord> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendRecord, _ctx: &mut Self::Context) {
        let peer_id = msg.peer_id;
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history (role, content, peer_id) VALUES (?1, ?2, ?3)",
            params![msg.role, msg.content, &peer_id],
        ) {
            log::error!("[ChatStoreActor] AppendRecord failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &peer_id);
    }
}

impl Handler<AppendChatRecord> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendChatRecord, _ctx: &mut Self::Context) {
        let peer_id = msg.peer_id.unwrap_or_default();
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history (role, content, peer_id) VALUES (?1, ?2, ?3)",
            params![msg.role, msg.content, &peer_id],
        ) {
            log::error!("[ChatStoreActor] AppendChatRecord failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &peer_id);
    }
}

impl Handler<AppendPair> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendPair, _ctx: &mut Self::Context) {
        let peer_id = msg.peer_id;
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history (role, content, peer_id) VALUES ('user', ?1, ?2)",
            params![msg.user_msg, &peer_id],
        ) {
            log::error!("[ChatStoreActor] AppendPair user failed: {}", e);
            return;
        }
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history (role, content, peer_id) VALUES ('assistant', ?1, ?2)",
            params![msg.assistant_msg, &peer_id],
        ) {
            log::error!("[ChatStoreActor] AppendPair assistant failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &peer_id);
    }
}

/// 清空全部历史，并回收对应的图片文件。
fn clear_all_in(conn: &Connection, images_dir: &std::path::Path) -> usize {
    let images = collect_image_names(
        conn,
        "SELECT image_name FROM chat_history WHERE image_name IS NOT NULL",
        [],
    );
    match conn.execute("DELETE FROM chat_history", []) {
        Ok(n) => {
            remove_chat_images_in(images_dir, &images);
            if let Err(e) = conn.execute("DELETE FROM chat_sessions", []) {
                log::error!("[ChatStoreActor] ClearAll sessions failed: {}", e);
            }
            n
        }
        Err(e) => {
            log::error!("[ChatStoreActor] ClearAll failed: {}", e);
            0
        }
    }
}

impl Handler<ClearAll> for ChatStoreActor {
    type Result = usize;

    fn handle(&mut self, _msg: ClearAll, _ctx: &mut Self::Context) -> Self::Result {
        clear_all_in(&self.conn, &crate::chat_images_dir())
    }
}

/// 清空单个 peer 的历史 + 会话摘要，并回收该 peer 的图片文件。
fn clear_peer_in(conn: &Connection, peer_id: &str, images_dir: &std::path::Path) -> usize {
    let images = collect_image_names(
        conn,
        "SELECT image_name FROM chat_history
          WHERE peer_id = ?1 AND image_name IS NOT NULL",
        params![peer_id],
    );
    match conn.execute(
        "DELETE FROM chat_history WHERE peer_id = ?1",
        params![peer_id],
    ) {
        Ok(n) => {
            remove_chat_images_in(images_dir, &images);
            if let Err(e) = conn.execute(
                "DELETE FROM chat_sessions WHERE peer_id = ?1",
                params![peer_id],
            ) {
                log::error!("[ChatStoreActor] ClearPeer session delete failed: {}", e);
            }
            log::info!(
                "[ChatStoreActor] cleared {} history record(s) for peer '{}'",
                n,
                peer_id
            );
            n
        }
        Err(e) => {
            log::error!("[ChatStoreActor] ClearPeer failed: {}", e);
            0
        }
    }
}

impl Handler<ClearPeer> for ChatStoreActor {
    type Result = usize;

    fn handle(&mut self, msg: ClearPeer, _ctx: &mut Self::Context) -> Self::Result {
        let peer_id = msg.peer_id.trim();
        if peer_id.is_empty() {
            return 0;
        }
        clear_peer_in(&self.conn, peer_id, &crate::chat_images_dir())
    }
}

fn chat_history_max_per_peer() -> usize {
    std::env::var("CHAT_HISTORY_MAX_PER_PEER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
}

const CHAT_SESSION_TITLE_MAX_CHARS: usize = 60;
const CHAT_SESSION_SUMMARY_MAX_CHARS: usize = 600;
const CHAT_SESSION_SUMMARY_RECENT_LIMIT: usize = 12;
const CHAT_SESSION_LIST_LIMIT_DEFAULT: usize = 100;
const CHAT_SESSION_LIST_LIMIT_MAX: usize = 500;

fn compact_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    if max_chars <= 3 {
        return input.chars().take(max_chars).collect();
    }
    let mut out: String = input.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn derive_session_title(first_user: Option<&str>, fallback: Option<&str>, peer_id: &str) -> String {
    let raw = first_user.or(fallback).unwrap_or(peer_id);
    let compact = compact_whitespace(raw);
    let title = if compact.is_empty() {
        peer_id.to_string()
    } else {
        compact
    };
    truncate_chars(&title, CHAT_SESSION_TITLE_MAX_CHARS)
}

fn role_label(role: &str) -> &'static str {
    match role {
        "user" => "用户",
        "assistant" => "助手",
        "tool" => "工具",
        "system" => "系统",
        _ => "消息",
    }
}

fn build_session_summary(records: &[(String, String)], max_chars: usize) -> String {
    let lines: Vec<String> = records
        .iter()
        .filter_map(|(role, content)| {
            let compact = compact_whitespace(content);
            if compact.is_empty() {
                None
            } else {
                Some(format!("{}：{}", role_label(role), compact))
            }
        })
        .collect();
    truncate_chars(&lines.join("\n"), max_chars)
}

fn normalize_session_list_limit(limit: usize) -> usize {
    if limit == 0 {
        CHAT_SESSION_LIST_LIMIT_DEFAULT
    } else {
        limit.min(CHAT_SESSION_LIST_LIMIT_MAX)
    }
}

fn chat_session_from_row(row: &rusqlite::Row<'_>) -> SqlResult<ChatSessionSummary> {
    let message_count: i64 = row.get(3)?;
    Ok(ChatSessionSummary {
        peer_id: row.get(0)?,
        title: row.get(1)?,
        summary: row.get(2)?,
        message_count: message_count.max(0) as usize,
        first_message_at: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        last_message_at: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        updated_at: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
    })
}

fn fetch_session_summary(
    conn: &Connection,
    peer_id: &str,
) -> SqlResult<Option<ChatSessionSummary>> {
    conn.query_row(
        "SELECT peer_id, title, summary, message_count, first_message_at, last_message_at, updated_at
            FROM chat_sessions WHERE peer_id = ?1",
        params![peer_id],
        chat_session_from_row,
    )
    .optional()
}

fn chat_long_summary_from_row(row: &rusqlite::Row<'_>) -> SqlResult<ChatLongSummary> {
    Ok(ChatLongSummary {
        summary: row.get(0)?,
        summarized_until_id: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
        updated_at: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
    })
}

fn fetch_chat_long_summary(conn: &Connection, peer_id: &str) -> SqlResult<Option<ChatLongSummary>> {
    conn.query_row(
        "SELECT long_summary, summarized_until_id, long_summary_updated_at
            FROM chat_sessions WHERE peer_id = ?1",
        params![peer_id],
        chat_long_summary_from_row,
    )
    .optional()
}

fn long_summary_cutoff_id(
    conn: &Connection,
    peer_id: &str,
    keep_recent: usize,
) -> SqlResult<Option<i64>> {
    if keep_recent == 0 {
        return conn
            .query_row(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM chat_history WHERE peer_id = ?1",
                params![peer_id],
                |row| row.get::<_, i64>(0),
            )
            .map(Some);
    }

    conn.query_row(
        "SELECT MIN(id) FROM (
            SELECT id FROM chat_history WHERE peer_id = ?1 ORDER BY id DESC LIMIT ?2
        )",
        params![peer_id, keep_recent as i64],
        |row| row.get::<_, Option<i64>>(0),
    )
}

fn fetch_long_summary_batch(
    conn: &Connection,
    peer_id: &str,
    keep_recent: usize,
    batch_size: usize,
) -> SqlResult<Option<LongSummaryBatch>> {
    let peer_id = peer_id.trim();
    if peer_id.is_empty() || batch_size == 0 {
        return Ok(None);
    }

    let _ = refresh_session_metadata(conn, peer_id)?;
    let summary = fetch_chat_long_summary(conn, peer_id)?.unwrap_or(ChatLongSummary {
        summary: String::new(),
        summarized_until_id: 0,
        updated_at: String::new(),
    });
    let Some(cutoff_id) = long_summary_cutoff_id(conn, peer_id, keep_recent)? else {
        return Ok(None);
    };

    let mut stmt = conn.prepare(
        "SELECT id, role, content, created_at FROM chat_history
            WHERE peer_id = ?1
              AND id > ?2
              AND id < ?3
              AND role IN ('user', 'assistant')
              AND TRIM(content) <> ''
            ORDER BY id ASC
            LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![
            peer_id,
            summary.summarized_until_id,
            cutoff_id,
            batch_size as i64
        ],
        |row| {
            Ok(LongSummaryRecord {
                id: row.get(0)?,
                role: row.get(1)?,
                content: row.get(2)?,
                created_at: row.get(3)?,
            })
        },
    )?;
    let records = rows.collect::<SqlResult<Vec<_>>>()?;
    if records.is_empty() {
        return Ok(None);
    }

    Ok(Some(LongSummaryBatch {
        peer_id: peer_id.to_string(),
        existing_summary: summary.summary,
        summarized_until_id: summary.summarized_until_id,
        records,
    }))
}

fn update_chat_long_summary(
    conn: &Connection,
    peer_id: &str,
    summary: &str,
    summarized_until_id: i64,
) -> SqlResult<Option<ChatLongSummary>> {
    let peer_id = peer_id.trim();
    if peer_id.is_empty() || summarized_until_id <= 0 {
        return Ok(None);
    }

    let _ = refresh_session_metadata(conn, peer_id)?;
    conn.execute(
        "UPDATE chat_sessions SET
            long_summary = ?2,
            summarized_until_id = ?3,
            long_summary_updated_at = CURRENT_TIMESTAMP
        WHERE peer_id = ?1 AND summarized_until_id <= ?3",
        params![peer_id, summary, summarized_until_id],
    )?;

    fetch_chat_long_summary(conn, peer_id)
}

fn fetch_recent_session_snippets(
    conn: &Connection,
    peer_id: &str,
    limit: usize,
) -> SqlResult<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT role, content FROM (
            SELECT id, role, content FROM chat_history
            WHERE peer_id = ?1 AND TRIM(content) <> ''
            ORDER BY id DESC
            LIMIT ?2
        ) ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![peer_id, limit as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.collect()
}

fn refresh_session_metadata(
    conn: &Connection,
    peer_id: &str,
) -> SqlResult<Option<ChatSessionSummary>> {
    let peer_id = peer_id.trim();
    if peer_id.is_empty() {
        return Ok(None);
    }

    let message_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM chat_history WHERE peer_id = ?1",
        params![peer_id],
        |row| row.get(0),
    )?;
    if message_count == 0 {
        conn.execute(
            "DELETE FROM chat_sessions WHERE peer_id = ?1",
            params![peer_id],
        )?;
        return Ok(None);
    }

    let (first_message_at, last_message_at): (Option<String>, Option<String>) = conn.query_row(
        "SELECT MIN(created_at), MAX(created_at) FROM chat_history WHERE peer_id = ?1",
        params![peer_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let first_user = conn
        .query_row(
            "SELECT content FROM chat_history
            WHERE peer_id = ?1 AND role = 'user' AND TRIM(content) <> ''
            ORDER BY id ASC LIMIT 1",
            params![peer_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let fallback_content = conn
        .query_row(
            "SELECT content FROM chat_history
            WHERE peer_id = ?1 AND TRIM(content) <> ''
            ORDER BY id ASC LIMIT 1",
            params![peer_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let title = derive_session_title(first_user.as_deref(), fallback_content.as_deref(), peer_id);
    let snippets = fetch_recent_session_snippets(conn, peer_id, CHAT_SESSION_SUMMARY_RECENT_LIMIT)?;
    let summary = build_session_summary(&snippets, CHAT_SESSION_SUMMARY_MAX_CHARS);

    conn.execute(
        "INSERT INTO chat_sessions (
            peer_id, title, summary, message_count, first_message_at, last_message_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, CURRENT_TIMESTAMP)
        ON CONFLICT(peer_id) DO UPDATE SET
            title = excluded.title,
            summary = excluded.summary,
            message_count = excluded.message_count,
            first_message_at = excluded.first_message_at,
            last_message_at = excluded.last_message_at,
            updated_at = CURRENT_TIMESTAMP",
        params![
            peer_id,
            &title,
            &summary,
            message_count,
            first_message_at.as_deref(),
            last_message_at.as_deref(),
        ],
    )?;

    fetch_session_summary(conn, peer_id)
}

fn refresh_session_metadata_best_effort(conn: &Connection, peer_id: &str) {
    if let Err(e) = refresh_session_metadata(conn, peer_id) {
        log::error!(
            "[ChatStoreActor] refresh session metadata failed for peer '{}': {}",
            peer_id,
            e
        );
    }
}

fn rebuild_all_session_metadata(conn: &Connection) -> SqlResult<usize> {
    let peer_ids = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT peer_id FROM chat_history
            WHERE peer_id IS NOT NULL AND TRIM(peer_id) <> ''",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<SqlResult<Vec<_>>>()?
    };

    let mut refreshed = 0;
    for peer_id in peer_ids {
        if refresh_session_metadata(conn, &peer_id)?.is_some() {
            refreshed += 1;
        }
    }
    Ok(refreshed)
}

fn list_session_summaries(
    conn: &Connection,
    peer_id: Option<String>,
    limit: usize,
) -> SqlResult<Vec<ChatSessionSummary>> {
    if let Some(peer_id) = peer_id.filter(|p| !p.trim().is_empty()) {
        return Ok(fetch_session_summary(conn, peer_id.trim())?
            .into_iter()
            .collect());
    }

    let limit = normalize_session_list_limit(limit);
    let mut stmt = conn.prepare(
        "SELECT peer_id, title, summary, message_count, first_message_at, last_message_at, updated_at
            FROM chat_sessions
            ORDER BY COALESCE(last_message_at, updated_at) DESC, peer_id ASC
            LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], chat_session_from_row)?;
    rows.collect()
}

// ── 图片文件回收 ─────────────────────────────────────────────────────────────
//
// 图片消息在库里只存文件名，文件本体在 `data/chat_images/`。裁剪历史 / 清空聊天
// 如果只删行不删文件，图片会随使用时间无限增长。这里在删除行之前先收集
// `image_name`，删完再按 basename 删文件（只接受 basename，忽略删除失败）。

/// 取文件名部分，拒绝空名 / `.` / `..` / 含路径分隔符的脏数据。
fn image_basename(name: &str) -> Option<&str> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let base = name.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let base = base.trim();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some(base)
}

/// 聊天上下文拼缓存路径时复用同一套 basename + 白名单校验，避免把脏值
/// （路径、URL、整段 JSON）拼到 `data/chat_images` 外面。
pub(crate) fn image_basename_for_context(name: &str) -> Option<&str> {
    let name = name.trim();
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    image_basename(name).filter(|base| is_safe_image_name(base))
}

/// 删除 `names` 对应的图片文件；删除失败只记 debug，不影响数据库操作。
fn remove_chat_images_in(dir: &std::path::Path, names: &[String]) {
    for name in names {
        let Some(base) = image_basename(name) else {
            continue;
        };
        if let Err(e) = std::fs::remove_file(dir.join(base)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::debug!("[ChatStoreActor] 删除图片 {} 失败：{}", base, e);
            }
        }
    }
}

fn collect_image_names(
    conn: &Connection,
    sql: &str,
    sql_params: impl rusqlite::Params,
) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        return vec![];
    };
    let rows = stmt.query_map(sql_params, |row| row.get::<_, String>(0));
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            log::error!("[ChatStoreActor] collect image names failed: {}", e);
            vec![]
        }
    }
}

/// 删除某 peer 超出保留上限的旧记录（仅保留最近 `keep` 条）。返回删除行数。keep=0 不删。
///
/// 图片目录由调用方传入，测试可以用临时目录，不依赖真实的 `data/chat_images`。
fn prune_peer_history_in(
    conn: &Connection,
    peer_id: &str,
    keep: usize,
    images_dir: &std::path::Path,
) -> usize {
    if keep == 0 {
        return 0;
    }
    let doomed_images = collect_image_names(
        conn,
        "SELECT image_name FROM chat_history
          WHERE peer_id = ?1
            AND image_name IS NOT NULL
            AND id NOT IN (
                SELECT id FROM chat_history WHERE peer_id = ?1 ORDER BY id DESC LIMIT ?2
            )",
        params![peer_id, keep as i64],
    );
    let removed = conn
        .execute(
            "DELETE FROM chat_history WHERE peer_id = ?1 AND id NOT IN (
                SELECT id FROM chat_history WHERE peer_id = ?1 ORDER BY id DESC LIMIT ?2
            )",
            params![peer_id, keep as i64],
        )
        .unwrap_or(0);
    if removed > 0 {
        remove_chat_images_in(images_dir, &doomed_images);
    }
    removed
}

/// 生产路径：图片目录固定取服务端聊天图片缓存。
fn prune_peer_history(conn: &Connection, peer_id: &str, keep: usize) -> usize {
    prune_peer_history_in(conn, peer_id, keep, &crate::chat_images_dir())
}

fn prune_and_refresh_peer(conn: &Connection, peer_id: &str) {
    let removed = prune_peer_history(conn, peer_id, chat_history_max_per_peer());
    if removed > 0 {
        log::debug!(
            "[ChatStoreActor] pruned {} old record(s) for peer '{}'",
            removed,
            peer_id
        );
    }
    refresh_session_metadata_best_effort(conn, peer_id);
}

/// 从 OpenAI message JSON 里拆出 role / content，写进兼容列。
fn extract_llm_role_content(message_json: &str) -> (String, String) {
    match serde_json::from_str::<serde_json::Value>(message_json) {
        Ok(val) => {
            let role = val
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("user")
                .to_string();
            let content = val
                .get("content")
                .and_then(|v| if v.is_null() { None } else { v.as_str() })
                .unwrap_or("")
                .to_string();
            (role, content)
        }
        Err(_) => {
            log::error!(
                "[ChatStoreActor] AppendJsonMessage: invalid JSON, storing as 'user' fallback"
            );
            ("user".to_string(), message_json.to_string())
        }
    }
}

/// 写入一条 OpenAI 格式消息。
///
/// 原始 JSON 必须进 `message_json` 列；`image_name` 只存图片文件名。
/// 之前这里把 `message_json` 写到 `image_name`，导致每条历史都带一个假
/// `image_url`、而 `message_json` 永远为 NULL —— 发消息的回归测试锁死这个行为。
fn append_json_message(conn: &Connection, message_json: &str, peer_id: &str) -> SqlResult<usize> {
    let (role, content) = extract_llm_role_content(message_json);
    conn.execute(
        "INSERT INTO chat_history (role, content, peer_id, message_json, visible)
         VALUES (?1, ?2, ?3, ?4, 1)",
        params![role, content, peer_id, message_json],
    )
}

/// 写入一条普通 role/content 消息；`hidden = true` 时只进 LLM 上下文、不进手机历史。
fn append_plain_message(
    conn: &Connection,
    role: &str,
    content: &str,
    peer_id: &str,
    hidden: bool,
) -> SqlResult<usize> {
    let visible = if hidden { 0i64 } else { 1i64 };
    conn.execute(
        "INSERT INTO chat_history (role, content, peer_id, visible) VALUES (?1, ?2, ?3, ?4)",
        params![role, content, peer_id, visible],
    )
}

impl Handler<AppendJsonMessage> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendJsonMessage, _ctx: &mut Self::Context) {
        if let Err(e) = append_json_message(&self.conn, &msg.message_json, &msg.peer_id) {
            log::error!("[ChatStoreActor] AppendJsonMessage failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &msg.peer_id);
    }
}

impl Handler<ListChatSessions> for ChatStoreActor {
    type Result = Vec<ChatSessionSummary>;

    fn handle(&mut self, msg: ListChatSessions, _ctx: &mut Self::Context) -> Self::Result {
        match list_session_summaries(&self.conn, msg.peer_id, msg.limit) {
            Ok(sessions) => sessions,
            Err(e) => {
                log::error!("[ChatStoreActor] ListChatSessions failed: {}", e);
                vec![]
            }
        }
    }
}

impl Handler<RefreshChatSession> for ChatStoreActor {
    type Result = Option<ChatSessionSummary>;

    fn handle(&mut self, msg: RefreshChatSession, _ctx: &mut Self::Context) -> Self::Result {
        match refresh_session_metadata(&self.conn, &msg.peer_id) {
            Ok(summary) => summary,
            Err(e) => {
                log::error!("[ChatStoreActor] RefreshChatSession failed: {}", e);
                None
            }
        }
    }
}

impl Handler<GetChatLongSummary> for ChatStoreActor {
    type Result = Option<ChatLongSummary>;

    fn handle(&mut self, msg: GetChatLongSummary, _ctx: &mut Self::Context) -> Self::Result {
        match fetch_chat_long_summary(&self.conn, msg.peer_id.trim()) {
            Ok(summary) => summary,
            Err(e) => {
                log::error!("[ChatStoreActor] GetChatLongSummary failed: {}", e);
                None
            }
        }
    }
}

impl Handler<FetchLongSummaryBatch> for ChatStoreActor {
    type Result = Option<LongSummaryBatch>;

    fn handle(&mut self, msg: FetchLongSummaryBatch, _ctx: &mut Self::Context) -> Self::Result {
        match fetch_long_summary_batch(&self.conn, &msg.peer_id, msg.keep_recent, msg.batch_size) {
            Ok(batch) => batch,
            Err(e) => {
                log::error!("[ChatStoreActor] FetchLongSummaryBatch failed: {}", e);
                None
            }
        }
    }
}

impl Handler<UpdateLongSummary> for ChatStoreActor {
    type Result = Option<ChatLongSummary>;

    fn handle(&mut self, msg: UpdateLongSummary, _ctx: &mut Self::Context) -> Self::Result {
        match update_chat_long_summary(
            &self.conn,
            &msg.peer_id,
            &msg.summary,
            msg.summarized_until_id,
        ) {
            Ok(summary) => summary,
            Err(e) => {
                log::error!("[ChatStoreActor] UpdateLongSummary failed: {}", e);
                None
            }
        }
    }
}

/// 图片文件名白名单：只允许 `[A-Za-z0-9._-]`，且不能以 `.` 开头。
///
/// 服务端生成的文件名是 `UUID + 扩展名`。历史库里可能躺着旧版写坏的脏值
/// （整条 message_json、路径、URL 片段），这些拼出来的 `/api/chat/image/<x>`
/// 必然 404，还会让手机端在气泡里留一块空白占位 —— 一律当作「没有图片」。
fn is_safe_image_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 || name.starts_with('.') || name.contains("..") {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// 把库里的图片文件名拼成客户端可直接加载的 URL。
///
/// 图片消息在库里单独占一列 `image_name`（见 `AppendChatImage`），这里还原成
/// `/api/chat/image/<file>` —— 手机端拉历史时才不会只剩一句「（对方给你发来一张图片）」。
fn image_url_from_name(name: Option<String>) -> Option<String> {
    let name = name?.trim().to_string();
    // 只允许 basename，防止历史数据被写坏时出现 ../ 穿越。
    let base = image_basename(&name)?;
    if !is_safe_image_name(base) {
        return None;
    }
    Some(format!("/api/chat/image/{}", base))
}

/// 把库里的服务端缓存文件名拼成客户端可下载的 URL。
fn file_url_from_name(name: Option<String>) -> Option<String> {
    let name = name?.trim().to_string();
    // 只允许 basename，防止历史数据被写坏时出现 ../ 穿越。
    let base = image_basename(&name)?;
    Some(format!("/api/chat/file/{}", base))
}

impl Handler<AppendChatImage> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendChatImage, _ctx: &mut Self::Context) {
        let peer_id = msg.peer_id.unwrap_or_default();
        // 写入口就掐死脏文件名：库里的 image_name 会直接拼成 `/api/chat/image/<x>`
        // 发给手机端，脏值会变成永久 404 的空白图片气泡。
        let Some(name) = image_basename(&msg.image).filter(|n| is_safe_image_name(n)) else {
            log::warn!(
                "[ChatStoreActor] AppendChatImage 收到非法图片名，已忽略：{:?}",
                msg.image
            );
            return;
        };
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history (role, content, peer_id, image_name) VALUES (?1, ?2, ?3, ?4)",
            params![msg.role, msg.content, &peer_id, name],
        ) {
            log::error!("[ChatStoreActor] AppendChatImage failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &peer_id);
    }
}

impl Handler<AppendChatFile> for ChatStoreActor {
    type Result = ();

    fn handle(&mut self, msg: AppendChatFile, _ctx: &mut Self::Context) {
        let peer_id = msg.peer_id.unwrap_or_default();
        let visible = if msg.hidden { 0i64 } else { 1i64 };
        if let Err(e) = self.conn.execute(
            "INSERT INTO chat_history
             (role, content, peer_id, file_name, file_size, file_mime, file_stored, visible)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                msg.role,
                msg.content,
                &peer_id,
                msg.file_name,
                msg.file_size,
                msg.file_mime,
                msg.stored,
                visible
            ],
        ) {
            log::error!("[ChatStoreActor] AppendChatFile failed: {}", e);
            return;
        }
        prune_and_refresh_peer(&self.conn, &peer_id);
    }
}

/// 手机端可显示的历史过滤条件。
///
/// 只返回 `visible = 1` 的用户/助手行，且必须有正文 / 图片 / 文件：
/// - 工具行（`role = 'tool'`）与空 assistant tool_calls 行不再是聊天消息；
/// - 通话转写等隐藏行只喂给模型，不在这里露头；
/// - 「只发了一张图」的用户行 `content` 为空，靠 `image_name` 保住；
/// - 文件消息同理靠 `file_stored` 保住。
/// 把一行历史映射成对外记录（`/api/chat/history` 与 `FetchRecent` 共用列序）。
fn chat_history_record_from_row(row: &rusqlite::Row<'_>) -> SqlResult<ChatHistoryRecord> {
    Ok(ChatHistoryRecord {
        role: row.get(0)?,
        content: row.get(1)?,
        peer_id: row.get(2)?,
        image_url: image_url_from_name(row.get(3)?),
        file_name: row.get(4)?,
        file_size: row.get(5)?,
        file_mime: row.get(6)?,
        file_url: file_url_from_name(row.get(7)?),
    })
}

const VISIBLE_HISTORY_FILTER: &str =
    "visible = 1 AND role IN ('user', 'assistant') AND (TRIM(content) <> '' OR image_name IS NOT NULL OR file_stored IS NOT NULL)";

/// `/api/chat/history` 的实际取数逻辑（与 actix Handler 解耦，便于单测）。
fn fetch_visible_chat_history(
    conn: &Connection,
    limit: usize,
    peer_id: Option<&str>,
) -> Vec<ChatHistoryRecord> {
    let scoped = peer_id.unwrap_or_default().trim().to_string();
    let sql_scoped = format!(
        "SELECT role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM (
            SELECT id, role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM chat_history
            WHERE peer_id = ?2 AND {VISIBLE_HISTORY_FILTER}
            ORDER BY id DESC
            LIMIT ?1
        ) ORDER BY id ASC"
    );
    let sql_global = format!(
        "SELECT role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM (
            SELECT id, role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM chat_history
            WHERE {VISIBLE_HISTORY_FILTER}
            ORDER BY id DESC
            LIMIT ?1
        ) ORDER BY id ASC"
    );
    let sql = if scoped.is_empty() {
        sql_global
    } else {
        sql_scoped
    };

    let Ok(mut stmt) = conn.prepare(&sql) else {
        return vec![];
    };

    // 用命名函数而不是两段闭包：两个分支的闭包类型不同，`if/else` 合不到一起。
    let rows = if scoped.is_empty() {
        stmt.query_map(params![limit as i64], chat_history_record_from_row)
    } else {
        stmt.query_map(params![limit as i64, scoped], chat_history_record_from_row)
    };
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            log::error!("[ChatStoreActor] FetchChatHistory failed: {}", e);
            vec![]
        }
    }
}

impl Handler<FetchChatHistory> for ChatStoreActor {
    type Result = Vec<ChatHistoryRecord>;

    fn handle(&mut self, msg: FetchChatHistory, _ctx: &mut Self::Context) -> Self::Result {
        fetch_visible_chat_history(&self.conn, msg.limit, msg.peer_id.as_deref())
    }
}

impl Handler<ChatStoreMsg> for ChatStoreActor {
    type Result = ChatStoreResponse;

    fn handle(&mut self, msg: ChatStoreMsg, _ctx: &mut Self::Context) -> Self::Result {
        match msg {
            ChatStoreMsg::Append {
                role,
                content,
                peer_id,
                hidden,
            } => {
                let peer_id = peer_id.unwrap_or_default();
                if let Err(e) = append_plain_message(&self.conn, &role, &content, &peer_id, hidden) {
                    log::error!("[ChatStoreActor] ChatStoreMsg::Append failed: {}", e);
                } else {
                    prune_and_refresh_peer(&self.conn, &peer_id);
                }
                ChatStoreResponse::AppendOk
            }
            ChatStoreMsg::FetchRecent { limit, peer_id } => {
                let scoped = peer_id.unwrap_or_default();
                let sql_scoped = "SELECT role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM (
                        SELECT id, role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM chat_history
                        WHERE peer_id = ?2
                        ORDER BY id DESC
                        LIMIT ?1
                    ) ORDER BY id ASC";
                let sql_global = "SELECT role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM (
                        SELECT id, role, content, peer_id, image_name, file_name, file_size, file_mime, file_stored FROM chat_history
                        ORDER BY id DESC
                        LIMIT ?1
                    ) ORDER BY id ASC";
                let sql = if scoped.is_empty() {
                    sql_global
                } else {
                    sql_scoped
                };

                let Ok(mut stmt) = self.conn.prepare(sql) else {
                    return ChatStoreResponse::FetchRecent(vec![]);
                };

                let records = if scoped.is_empty() {
                    let rows = stmt.query_map(params![limit as i64], |row| {
                        Ok(ChatHistoryRecord {
                            role: row.get(0)?,
                            content: row.get(1)?,
                            peer_id: row.get(2)?,
                            image_url: image_url_from_name(row.get(3)?),
                            file_name: row.get(4)?,
                            file_size: row.get(5)?,
                            file_mime: row.get(6)?,
                            file_url: file_url_from_name(row.get(7)?),
                        })
                    });
                    match rows {
                        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                        Err(e) => {
                            log::error!("[ChatStoreActor] ChatStoreMsg::FetchRecent failed: {}", e);
                            vec![]
                        }
                    }
                } else {
                    let rows = stmt.query_map(params![limit as i64, scoped], |row| {
                        Ok(ChatHistoryRecord {
                            role: row.get(0)?,
                            content: row.get(1)?,
                            peer_id: row.get(2)?,
                            image_url: image_url_from_name(row.get(3)?),
                            file_name: row.get(4)?,
                            file_size: row.get(5)?,
                            file_mime: row.get(6)?,
                            file_url: file_url_from_name(row.get(7)?),
                        })
                    });
                    match rows {
                        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                        Err(e) => {
                            log::error!("[ChatStoreActor] ChatStoreMsg::FetchRecent failed: {}", e);
                            vec![]
                        }
                    }
                };
                ChatStoreResponse::FetchRecent(records)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chat_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                role TEXT NOT NULL DEFAULT 'user',
                content TEXT NOT NULL DEFAULT '',
                peer_id TEXT DEFAULT '',
                message_json TEXT DEFAULT NULL,
                image_name TEXT DEFAULT NULL,
                file_name TEXT DEFAULT NULL,
                file_size INTEGER DEFAULT NULL,
                file_mime TEXT DEFAULT NULL,
                file_stored TEXT DEFAULT NULL,
                visible INTEGER NOT NULL DEFAULT 1,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE chat_sessions (
                peer_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                summary TEXT NOT NULL DEFAULT '',
                long_summary TEXT NOT NULL DEFAULT '',
                summarized_until_id INTEGER NOT NULL DEFAULT 0,
                long_summary_updated_at DATETIME DEFAULT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                first_message_at DATETIME DEFAULT NULL,
                last_message_at DATETIME DEFAULT NULL,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );",
        )
        .unwrap();
        conn
    }

    fn insert_n(conn: &Connection, peer: &str, n: usize) {
        for i in 0..n {
            conn.execute(
                "INSERT INTO chat_history (role, content, peer_id) VALUES ('user', ?1, ?2)",
                params![format!("msg-{}", i), peer],
            )
            .unwrap();
        }
    }

    fn insert_role(conn: &Connection, peer: &str, role: &str, content: &str) {
        conn.execute(
            "INSERT INTO chat_history (role, content, peer_id) VALUES (?1, ?2, ?3)",
            params![role, content, peer],
        )
        .unwrap();
    }

    fn count(conn: &Connection, peer: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM chat_history WHERE peer_id = ?1",
            params![peer],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn prune_keeps_when_under_limit() {
        let conn = mem_db();
        insert_n(&conn, "p1", 5);
        assert_eq!(prune_peer_history(&conn, "p1", 10), 0);
        assert_eq!(count(&conn, "p1"), 5);
    }

    #[test]
    fn prune_removes_excess_oldest() {
        let conn = mem_db();
        insert_n(&conn, "p1", 10);
        assert_eq!(prune_peer_history(&conn, "p1", 3), 7);
        assert_eq!(count(&conn, "p1"), 3);
    }

    #[test]
    fn prune_zero_keep_disables() {
        let conn = mem_db();
        insert_n(&conn, "p1", 5);
        assert_eq!(prune_peer_history(&conn, "p1", 0), 0);
        assert_eq!(count(&conn, "p1"), 5);
    }

    #[test]
    fn prune_only_affects_target_peer() {
        let conn = mem_db();
        insert_n(&conn, "p1", 10);
        insert_n(&conn, "p2", 4);
        prune_peer_history(&conn, "p1", 2);
        assert_eq!(count(&conn, "p1"), 2);
        assert_eq!(count(&conn, "p2"), 4);
    }

    #[test]
    fn prune_keeps_most_recent() {
        let conn = mem_db();
        insert_n(&conn, "p1", 5);
        prune_peer_history(&conn, "p1", 2);
        let mut stmt = conn
            .prepare("SELECT content FROM chat_history WHERE peer_id = 'p1' ORDER BY id ASC")
            .unwrap();
        let contents: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(contents, vec!["msg-3", "msg-4"]);
    }

    #[test]
    fn derive_session_title_prefers_first_user_message() {
        let title = derive_session_title(
            Some("  hello\nthere  "),
            Some("assistant fallback"),
            "telegram:1",
        );
        assert_eq!(title, "hello there");
    }

    #[test]
    fn refresh_session_metadata_builds_title_and_summary() {
        let conn = mem_db();
        insert_role(&conn, "telegram:1", "assistant", "先打个招呼");
        insert_role(&conn, "telegram:1", "user", "  我 想 记录 一件事  ");
        insert_role(&conn, "telegram:1", "assistant", "好的，继续说");

        let session = refresh_session_metadata(&conn, "telegram:1")
            .unwrap()
            .expect("session summary");

        assert_eq!(session.peer_id, "telegram:1");
        assert_eq!(session.title, "我 想 记录 一件事");
        assert_eq!(session.message_count, 3);
        assert!(session.summary.contains("助手：先打个招呼"));
        assert!(session.summary.contains("用户：我 想 记录 一件事"));
    }

    #[test]
    fn rebuild_all_session_metadata_indexes_existing_peers() {
        let conn = mem_db();
        insert_role(&conn, "telegram:1", "user", "第一段对话");
        insert_role(&conn, "wechat:2", "user", "第二段对话");

        assert_eq!(rebuild_all_session_metadata(&conn).unwrap(), 2);
        let sessions = list_session_summaries(&conn, None, 0).unwrap();

        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|s| s.peer_id == "telegram:1"));
        assert!(sessions.iter().any(|s| s.peer_id == "wechat:2"));
    }

    #[test]
    fn list_session_summaries_can_filter_exact_peer() {
        let conn = mem_db();
        insert_role(&conn, "telegram:1", "user", "第一段对话");
        insert_role(&conn, "wechat:2", "user", "第二段对话");
        rebuild_all_session_metadata(&conn).unwrap();

        let sessions = list_session_summaries(&conn, Some("wechat:2".into()), 100).unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].peer_id, "wechat:2");
        assert_eq!(sessions[0].title, "第二段对话");
    }

    #[test]
    fn fetch_long_summary_batch_excludes_recent_window() {
        let conn = mem_db();
        insert_n(&conn, "telegram:1", 6);

        let batch = fetch_long_summary_batch(&conn, "telegram:1", 2, 10)
            .unwrap()
            .expect("summary batch");

        assert_eq!(batch.peer_id, "telegram:1");
        assert_eq!(batch.summarized_until_id, 0);
        let contents: Vec<_> = batch.records.iter().map(|r| r.content.as_str()).collect();
        assert_eq!(contents, vec!["msg-0", "msg-1", "msg-2", "msg-3"]);
    }

    #[test]
    fn update_long_summary_advances_cursor() {
        let conn = mem_db();
        insert_n(&conn, "telegram:1", 6);
        let batch = fetch_long_summary_batch(&conn, "telegram:1", 2, 10)
            .unwrap()
            .expect("summary batch");
        let until = batch.records.last().unwrap().id;

        let summary = update_chat_long_summary(&conn, "telegram:1", "长期摘要", until)
            .unwrap()
            .expect("long summary");

        assert_eq!(summary.summary, "长期摘要");
        assert_eq!(summary.summarized_until_id, until);
        assert!(fetch_long_summary_batch(&conn, "telegram:1", 2, 10)
            .unwrap()
            .is_none());
    }

    #[test]
    fn peer_alias_config_parses_tolerantly() {
        let map = parse_peer_aliases("telegram:1=android:yy, wechat:2 = android:yy ;bad;  =x");
        assert_eq!(map.get("telegram:1").map(String::as_str), Some("android:yy"));
        assert_eq!(map.get("wechat:2").map(String::as_str), Some("android:yy"));
        assert_eq!(map.len(), 2, "空别名/缺等号的条目应被丢弃: {map:?}");
    }

    #[test]
    fn peer_alias_resolution_follows_chains_and_survives_cycles() {
        let map = parse_peer_aliases("a=b,b=c,c=d");
        assert_eq!(resolve_with(&map, "a"), "d", "链式别名应追到最终主身份");
        assert_eq!(resolve_with(&map, "d"), "d");

        // 配成环也不能死循环：追 4 跳后停下
        let cyc = parse_peer_aliases("x=y,y=z,z=x");
        let out = resolve_with(&cyc, "x");
        assert!(out == "x" || out == "y" || out == "z", "{out}");
    }

    // ── 历史落库 / 可见性 / 图片回收 回归测试 ────────────────────────────────

    fn insert_image_row(
        conn: &Connection,
        peer: &str,
        role: &str,
        content: &str,
        image_name: &str,
        visible: i64,
    ) {
        conn.execute(
            "INSERT INTO chat_history (role, content, peer_id, image_name, visible)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![role, content, peer, image_name, visible],
        )
        .unwrap();
    }

    fn temp_images_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bn_agent_chat_images_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &std::path::Path) {
        std::fs::write(path, b"png-bytes").unwrap();
    }

    /// LLM 最近历史不能收到「只发图」的空正文行（content=''、message_json=NULL）。
    #[test]
    fn fetch_recent_records_skips_empty_image_rows() {
        let conn = mem_db();
        insert_role(&conn, "p1", "user", "文本");
        insert_image_row(&conn, "p1", "user", "", "pic.png", 1);
        insert_role(&conn, "p1", "assistant", "");

        let records = fetch_recent_records(&conn, 20, "p1");

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].content, "文本");
    }

    #[test]
    fn fetch_recent_user_images_is_scoped_and_skips_dirty_names() {
        let conn = mem_db();
        insert_image_row(&conn, "p1", "user", "", "older.png", 1);
        insert_role(&conn, "p1", "user", "文字");
        insert_image_row(&conn, "p1", "assistant", "", "her.png", 1);
        insert_image_row(&conn, "p1", "user", "", "newest.png", 1);
        insert_image_row(&conn, "p2", "user", "", "other.png", 1);
        insert_image_row(&conn, "p1", "user", "", "../bad.png", 1);

        let images = fetch_recent_user_images(&conn, "p1", 4);
        let names: Vec<&str> = images.iter().map(|i| i.file_name.as_str()).collect();

        assert_eq!(names, vec!["newest.png", "older.png"]);
        assert!(
            fetch_recent_user_images(&conn, "p1", 4)
                .iter()
                .all(|i| i.file_name != "her.png"),
            "她发来的图不能当用户衣服参考"
        );
        assert!(
            fetch_recent_user_images(&conn, "p1", 4)
                .iter()
                .all(|i| !i.file_name.contains("..")),
            "脏文件名不能拼进缓存路径"
        );
    }

    /// P0 回归：message_json 必须进 `message_json` 列，不能写进 `image_name`。
    /// 否则 `/api/chat/history` 每条都带一个假 image_url，而工具链上下文丢失。
    #[test]
    fn append_json_message_persists_message_json_not_image_name() {
        let conn = mem_db();
        let json = r#"{"role":"assistant","content":"好的","tool_calls":[{"id":"c1"}]}"#;
        append_json_message(&conn, json, "p1").unwrap();

        let (role, content, message_json, image_name): (
            String,
            String,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT role, content, message_json, image_name FROM chat_history",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();

        assert_eq!(role, "assistant");
        assert_eq!(content, "好的");
        assert_eq!(message_json.as_deref(), Some(json));
        assert_eq!(image_name, None, "message_json 不许再落到 image_name 列");
    }

    /// 脏 `image_name` 不许拼成 URL：手机端拿到 404 链接会在气泡里留一块空白。
    #[test]
    fn image_url_ignores_dirty_image_names() {
        let conn = mem_db();
        // 旧版写坏的行：整条 message_json 落在 image_name
        insert_image_row(
            &conn,
            "p1",
            "user",
            "看看照片",
            r#"{"content":"看看照片","role":"user"}"#,
            1,
        );
        // 含空格的名字同样非法
        insert_image_row(&conn, "p1", "assistant", "", "bad name.png", 1);
        // 正常 UUID 文件名
        insert_image_row(&conn, "p1", "assistant", "", "ok-1.PNG", 1);

        let records = fetch_visible_chat_history(&conn, 50, Some("p1"));

        assert_eq!(records.len(), 3);
        assert_eq!(records[0].image_url, None, "JSON 脏值不能拼成图片地址");
        assert_eq!(records[1].image_url, None, "带空格的文件名不能拼成图片地址");
        assert_eq!(
            records[2].image_url.as_deref(),
            Some("/api/chat/image/ok-1.PNG")
        );
    }

    #[test]
    fn image_url_keeps_only_basename() {
        assert_eq!(
            image_url_from_name(Some("data/chat_images/03af9c.png".into())).as_deref(),
            Some("/api/chat/image/03af9c.png")
        );
        assert_eq!(image_url_from_name(Some("..".into())), None);
        assert_eq!(image_url_from_name(Some("  ".into())), None);
        assert_eq!(image_url_from_name(None), None);
    }

    /// 启动时必须清掉旧版留下的 JSON 脏行，否则历史接口会一直下发 404 图片链接。
    #[test]
    fn open_clears_json_dirty_image_names() {
        let path = std::env::temp_dir().join(format!(
            "bn_chat_store_migration_{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        {
            // 造一个「还没有 image_name 列」的旧库，再补列写入脏值
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE chat_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    role TEXT NOT NULL DEFAULT 'user',
                    content TEXT NOT NULL DEFAULT '',
                    peer_id TEXT DEFAULT '',
                    visible INTEGER NOT NULL DEFAULT 1,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
                );",
            )
            .unwrap();
            conn.execute_batch(
                "ALTER TABLE chat_history ADD COLUMN image_name TEXT DEFAULT NULL",
            )
            .unwrap();
            insert_image_row(
                &conn,
                "p1",
                "user",
                "看看照片",
                r#"{"content":"看看照片","role":"user"}"#,
                1,
            );
            insert_image_row(&conn, "p1", "assistant", "", "keep-1.png", 1);
        }

        let actor = ChatStoreActor::open(path.to_str().unwrap()).unwrap();
        let records = fetch_visible_chat_history(&actor.conn, 50, Some("p1"));

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].image_url, None, "脏值必须被迁移清空");
        assert_eq!(records[0].content, "看看照片", "正文不能被误删");
        assert_eq!(
            records[1].image_url.as_deref(),
            Some("/api/chat/image/keep-1.png"),
            "正常文件名不能被迁移误伤"
        );
        drop(actor);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn fetch_chat_history_filters_hidden_tool_and_empty_rows() {
        let conn = mem_db();
        // 可见：用户文字 / 助手文字 / 纯图片用户消息
        insert_role(&conn, "p1", "user", "你好");
        insert_role(&conn, "p1", "assistant", "在呢");
        insert_image_row(&conn, "p1", "user", "", "pic-1.png", 1);
        // 不可见：通话转写（hidden）、工具行、空 assistant tool_calls 行
        insert_role(&conn, "p1", "user", "通话里说的话");
        conn.execute(
            "UPDATE chat_history SET visible = 0 WHERE content = '通话里说的话'",
            [],
        )
        .unwrap();
        insert_role(&conn, "p1", "tool", "tool output");
        insert_role(&conn, "p1", "assistant", "");
        // 别的 peer 不串台
        insert_role(&conn, "p2", "user", "别人的消息");

        let records = fetch_visible_chat_history(&conn, 50, Some("p1"));
        let contents: Vec<&str> = records.iter().map(|r| r.content.as_str()).collect();

        assert_eq!(contents, vec!["你好", "在呢", ""]);
        assert_eq!(records.len(), 3);
        assert_eq!(
            records[2].image_url.as_deref(),
            Some("/api/chat/image/pic-1.png")
        );
        assert!(records.iter().all(|r| r.role == "user" || r.role == "assistant"));
    }

    #[test]
    fn hidden_append_is_stored_but_not_visible_in_history() {
        let conn = mem_db();
        append_plain_message(&conn, "user", "通话转写", "p1", true).unwrap();
        append_plain_message(&conn, "assistant", "通话回复", "p1", false).unwrap();

        assert_eq!(count(&conn, "p1"), 2, "隐藏行仍要落库供 LLM 上下文使用");
        let records = fetch_visible_chat_history(&conn, 50, Some("p1"));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].content, "通话回复");
    }

    #[test]
    fn prune_deletes_image_files_of_removed_rows() {
        let dir = temp_images_dir();
        let old_img = dir.join("old.png");
        let new_img = dir.join("new.png");
        touch(&old_img);
        touch(&new_img);

        let conn = mem_db();
        insert_image_row(&conn, "p1", "user", "", "old.png", 1);
        insert_n(&conn, "p1", 2); // msg-0, msg-1
        insert_image_row(&conn, "p1", "user", "", "new.png", 1);

        let removed = prune_peer_history_in(&conn, "p1", 2, &dir);

        assert_eq!(removed, 2);
        assert!(!old_img.exists(), "被裁掉的图片文件要删除");
        assert!(new_img.exists(), "保留行对应的图片不动");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_peer_deletes_its_image_files_only() {
        let dir = temp_images_dir();
        let mine = dir.join("mine.png");
        let other = dir.join("other.png");
        touch(&mine);
        touch(&other);

        let conn = mem_db();
        insert_image_row(&conn, "p1", "user", "", "mine.png", 1);
        insert_image_row(&conn, "p2", "user", "", "other.png", 1);

        assert_eq!(clear_peer_in(&conn, "p1", &dir), 1);
        assert_eq!(count(&conn, "p1"), 0);
        assert_eq!(count(&conn, "p2"), 1);
        assert!(!mine.exists());
        assert!(other.exists(), "别的 peer 的图片不能被误删");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_all_deletes_all_image_files() {
        let dir = temp_images_dir();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        touch(&a);
        touch(&b);

        let conn = mem_db();
        insert_image_row(&conn, "p1", "user", "", "a.png", 1);
        insert_image_row(&conn, "p2", "assistant", "带图", "b.png", 1);
        insert_role(&conn, "p1", "user", "纯文本");

        assert_eq!(clear_all_in(&conn, &dir), 3);
        assert!(!a.exists());
        assert!(!b.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_basename_rejects_traversal() {
        assert_eq!(image_basename("a.png"), Some("a.png"));
        assert_eq!(image_basename("../../etc/passwd"), Some("passwd"));
        assert_eq!(image_basename(""), None);
        assert_eq!(image_basename("  "), None);
        assert_eq!(image_basename(".."), None);
        assert_eq!(image_basename("dir/"), None);
    }
}

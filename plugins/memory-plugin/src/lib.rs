//! memory-plugin — Engram-style bi-temporal memory extraction.
//!
//! Listens to `user.message` / `assistant.message`, buffers dialogue,
//! and periodically asks the LLM to extract key facts. Facts are stored
//! in a local SQLite database with contradiction tracking:
//! old facts are never deleted — they're marked `is_active=0` with a
//! `superseded_by` pointer to the newer fact.
//!
//! ## Environment variables
//!
//! | Variable               | Default            | Description                      |
//! |------------------------|--------------------|----------------------------------|
//! | `MEMORY_EXTRACT_EVERY` | `10`               | Messages between extractions     |
//! | `MEMORY_DB_PATH`       | `data/memories.db` | SQLite database path             |
//! | `MEMORY_SEA_RECALL`    | `6`                | Recalled snippets per query      |
//! | `MEMORY_SEA_MAX_CHARS` | `1600`             | Char budget for injected recall  |
//! | `MEMORY_BACKFILL`      | `true`             | Import history into the sea      |
//! | `MEMORY_BACKFILL_LIMIT`| `20000`            | Max rows imported per pass       |
//! | `MEMORY_SEA_SYNC_SECS` | `120`              | Re-sync interval (`0` = once)    |
//!
//! ## How it works
//!
//! 1. Buffer user + assistant messages in-memory
//! 2. Every N messages → ask LLM "extract key facts; mark contradictions"
//! 3. LLM returns JSON with optional `supersedes` ids → mark old inactive
//! 4. `snapshot()` returns active facts + recently superseded ones (7-day window)

use chrono::Datelike;
use plugin_interface::*;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

mod mem_sea;

// ── Constants ────────────────────────────────────────────────────────────────

const DEFAULT_EXTRACT_EVERY: usize = 10;
/// Days a superseded fact remains visible in snapshot (Engram window).
const SUPERSEDED_VISIBLE_DAYS: i64 = 7;
/// 记忆海默认召回条数。
const DEFAULT_SEA_RECALL: usize = 6;
/// 记忆海注入 system prompt 的默认字符预算。
const DEFAULT_SEA_MAX_CHARS: usize = 1600;
/// 默认回灌历史条数上限（一次性）。
const DEFAULT_BACKFILL_LIMIT: usize = 20000;
/// 回灌之后多久再增量同步一次 chat_history（秒）。0 = 只跑一次。
const DEFAULT_SEA_SYNC_SECS: u64 = 120;
/// 原文超过这么多天，注入时降级成情景卡。
const DEFAULT_SCENE_OLDER_DAYS: i64 = 7;
/// 情景卡的话题切分间隔：中间空了这么久没聊就算换了一场。
const DEFAULT_SCENE_GAP_MINUTES: i64 = 45;
/// 单张情景卡最多收多少条原文（超了就切开，避免一整天糊成一张卡）。
const DEFAULT_SCENE_MAX_EVENTS: usize = 80;
/// 主动回忆回头看几天（主动开口时给「最近聊过什么」）。
const DEFAULT_PROACTIVE_DAYS: i64 = 3;
/// 向量服务默认地址（设为空字符串 = 关闭语义召回）。
const DEFAULT_EMBED_URL: &str = "http://127.0.0.1:8191";
/// 补算向量时单批条数。
const DEFAULT_EMBED_BATCH: usize = 32;
/// 查询向量超时（毫秒）：宁可退回字面召回，也不让对话等向量服务。
const DEFAULT_EMBED_TIMEOUT_MS: u64 = 800;
/// 单轮后台补算最多跑多少批（防止服务刚起来时一轮吃掉太久）。
const EMBED_BATCHES_PER_ROUND: usize = 40;

// ── LLM extraction output ────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct ExtractedFact {
    fact: String,
    #[serde(default)]
    category: String,
    /// ID of an existing fact this one contradicts / replaces.
    #[serde(default)]
    supersedes: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ExtractedEntity {
    name: String,
    #[serde(default)]
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ExtractionResult {
    #[serde(default)]
    facts: Vec<ExtractedFact>,
    /// 实体与事实同一次调用产出：多问一句几乎不增加成本，
    /// 单独再发一轮请求反而更贵、也更容易和事实对不上。
    #[serde(default)]
    entities: Vec<ExtractedEntity>,
}

// ── Shared state ─────────────────────────────────────────────────────────────

#[derive(Default)]
struct PeerBuffer {
    /// Buffered messages: Vec<(role, text)>
    buffer: Vec<(String, String)>,
    /// Total messages buffered since last extraction.
    msg_count: usize,
    /// Whether an extraction is in flight.
    extracting: bool,
}

struct SharedState {
    /// Per-peer buffered messages and extraction state.
    peers: HashMap<String, PeerBuffer>,
    /// Extraction threshold (env MEMORY_EXTRACT_EVERY).
    extract_every: usize,
    /// SQLite connection.
    db: Option<Connection>,
    /// LLM backend.
    llm: Option<Recipient<LlmRequest>>,
    /// Plugin logger.
    logger: Option<PluginLogger>,
    /// 记忆海召回条数。
    sea_recall: usize,
    /// 记忆海字符预算。
    sea_max_chars: usize,
    /// 原文超过多少天就降级成情景卡注入。
    sea_scene_days: i64,
    /// 情景卡的话题切分间隔（分钟）。
    sea_scene_gap: i64,
    /// 单张情景卡最多收多少条原文。
    sea_scene_max: usize,
    /// 主动回忆的回看天数。
    proactive_days: i64,
    /// 是否允许实体一跳补位召回。
    entity_hop: bool,
    /// 向量服务配置（None = 关闭语义召回）。
    embed: Option<mem_sea::EmbedConfig>,
}

// ── Plugin struct ────────────────────────────────────────────────────────────

struct MemoryPlugin {
    info: PluginInfo,
    state: Arc<Mutex<SharedState>>,
}

impl MemoryPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: "memory-plugin".into(),
                version: "0.1.0".into(),
                description:
                    "Engram-style bi-temporal memory: marks contradictions instead of deleting"
                        .into(),
                author: "bn-agent".into(),
                min_host_version: "0.1.0".into(),
            },
            state: Arc::new(Mutex::new(SharedState {
                peers: HashMap::new(),
                extract_every: DEFAULT_EXTRACT_EVERY,
                db: None,
                llm: None,
                logger: None,
                sea_recall: DEFAULT_SEA_RECALL,
                sea_max_chars: DEFAULT_SEA_MAX_CHARS,
                sea_scene_days: DEFAULT_SCENE_OLDER_DAYS,
                sea_scene_gap: DEFAULT_SCENE_GAP_MINUTES,
                sea_scene_max: DEFAULT_SCENE_MAX_EVENTS,
                proactive_days: DEFAULT_PROACTIVE_DAYS,
                entity_hop: true,
                embed: None,
            })),
        }
    }

    fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                peer_id TEXT NOT NULL DEFAULT '',
                fact TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT '',
                is_active INTEGER DEFAULT 1,
                superseded_by INTEGER DEFAULT NULL,
                importance INTEGER DEFAULT 1,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(peer_id, fact)
            );",
        )?;

        let _ = conn.execute(
            "ALTER TABLE memories ADD COLUMN peer_id TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE memories ADD COLUMN is_active INTEGER DEFAULT 1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE memories ADD COLUMN superseded_by INTEGER DEFAULT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE memories ADD COLUMN importance INTEGER DEFAULT 1",
            [],
        );

        let create_sql = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='memories'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default()
            .to_lowercase()
            .replace(' ', "");

        if !create_sql.contains("unique(peer_id,fact)") {
            conn.execute_batch(
                "CREATE TABLE memories_v2 (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    peer_id TEXT NOT NULL DEFAULT '',
                    fact TEXT NOT NULL,
                    category TEXT NOT NULL DEFAULT '',
                    is_active INTEGER DEFAULT 1,
                    superseded_by INTEGER DEFAULT NULL,
                    importance INTEGER DEFAULT 1,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(peer_id, fact)
                );
                INSERT OR IGNORE INTO memories_v2 (
                    id, peer_id, fact, category, is_active, superseded_by, importance, created_at
                )
                SELECT
                    id,
                    COALESCE(peer_id, ''),
                    fact,
                    category,
                    COALESCE(is_active, 1),
                    superseded_by,
                    COALESCE(importance, 1),
                    created_at
                FROM memories;
                DROP TABLE memories;
                ALTER TABLE memories_v2 RENAME TO memories;",
            )?;
        }

        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_memories_peer_active ON memories(peer_id, is_active);
             CREATE INDEX IF NOT EXISTS idx_memories_created ON memories(created_at);",
        )?;
        Ok(())
    }

    fn owner_peer_id_from_chat_store() -> Option<String> {
        let path =
            std::env::var("CHAT_HISTORY_DB_PATH").unwrap_or_else(|_| "data/chat_history.db".into());
        if !std::path::Path::new(&path).exists() {
            return None;
        }
        let conn = Connection::open(path).ok()?;
        conn.query_row(
            "SELECT owner_peer_id FROM owner_binding WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .filter(|s| !s.trim().is_empty())
    }

    fn backfill_legacy_memories_to_owner(db: &Connection, logger: &Option<PluginLogger>) {
        let Some(owner_peer_id) = Self::owner_peer_id_from_chat_store() else {
            return;
        };
        // 主人可能已经换到另一个平台（telegram → android），归一到主身份，
        // 否则无主历史会被塞进一个正在被合并掉的旧身份里。
        let owner_peer_id = mem_sea::resolve_peer(db, &owner_peer_id);
        match db.execute(
            "UPDATE memories SET peer_id = ?1 WHERE peer_id IS NULL OR peer_id = ''",
            params![owner_peer_id],
        ) {
            Ok(n) if n > 0 => {
                if let Some(ref l) = logger {
                    l.info(format!("backfilled {} legacy memories to owner peer", n));
                }
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(ref l) = logger {
                    l.error(format!("failed to backfill legacy memories: {}", e));
                }
            }
        }
    }

    fn peer_id_from_event(data: &serde_json::Value) -> Option<String> {
        if let Some(peer_id) = data.get("peer_id").and_then(|v| v.as_str()) {
            let peer_id = peer_id.trim();
            if !peer_id.is_empty() {
                return Some(peer_id.to_string());
            }
        }

        let source = data
            .get("source")
            .and_then(|v| v.as_str())
            .or_else(|| data.get("platform").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim();
        if source.is_empty() {
            return None;
        }

        let raw_id = data
            .get("chat_id")
            .and_then(|v| v.as_str().map(String::from))
            .or_else(|| {
                data.get("chat_id")
                    .and_then(|v| v.as_i64().map(|n| n.to_string()))
            })
            .or_else(|| {
                data.get("from_user_id")
                    .and_then(|v| v.as_str().map(String::from))
            })
            .or_else(|| {
                data.get("user_id")
                    .and_then(|v| v.as_str().map(String::from))
            });

        raw_id.and_then(|id| {
            let id = id.trim();
            if id.is_empty() {
                None
            } else {
                Some(format!("{}:{}", source, id))
            }
        })
    }

    /// Read active facts from DB and format them for the extraction prompt.
    fn existing_facts_context(db: &Connection, peer_id: &str) -> String {
        let mut stmt = match db.prepare(
            "SELECT id, fact, category FROM memories
             WHERE peer_id=?1 AND is_active=1
             ORDER BY importance DESC, created_at DESC",
        ) {
            Ok(s) => s,
            Err(_) => return String::new(),
        };
        let rows: Vec<String> = stmt
            .query_map(params![peer_id], |row| {
                let id: i64 = row.get(0)?;
                let fact: String = row.get(1)?;
                let cat: String = row.get(2)?;
                Ok(format!("[id:{}] {} ({})", id, fact, cat))
            })
            .ok()
            .map(|iter| iter.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();

        if rows.is_empty() {
            String::new()
        } else {
            format!(
                "已有记忆（带 id，如新事实与某条矛盾请引用其 id）：\n{}\n",
                rows.join("\n")
            )
        }
    }

    /// Build the LLM prompt for extracting facts from a conversation batch.
    fn build_extraction_prompt(conversation: &str, existing: &str) -> String {
        let existing_section = if existing.is_empty() {
            "（尚无已有记忆）\n".to_string()
        } else {
            format!(
                "{}\n矛盾检测规则：\n\
                 - 如果新事实与某条已有记忆矛盾或更新了它（如年龄变了、名字改了），\n\
                   在 supersedes 字段填那条记忆的 id\n\
                 - 被取代的旧记忆不会被删除，只是标记为过时\n\
                 - 如果新事实是全新的，supersedes 留空\n\n",
                existing,
            )
        };

        format!(
            "你是一个记忆助手。分析以下对话，提取关于用户的关键事实。\n\
             \n\
             提取规则：\n\
             - 只提取关于用户的信息（身份、偏好、习惯、经历、关系等）\n\
             - 每条事实用一句话简洁表达\n\
             - 如果对话中没有新的事实，返回空数组\n\
             - category 用简短的类别标签（如：个人信息、偏好、经历、关系）\n\
             \n\
             同时提取对话里提到的**具体实体**（人、地点、物品、组织、作品）：\n\
             - 只要专名：人名/昵称、地名/店名、具体的物品型号、公司学校、影视书游戏\n\
             - 不要抽「手机」「公司」「朋友」这类泛称，也不要抽代词\n\
             - kind 只能取：person / place / thing / org / work\n\
             - 用对话里出现的叫法，不要自己改写或翻译\n\
             - 没有实体就给空数组\n\
             \n\
             {}\
             对话：\n\
             {}\n\
             \n\
             以 JSON 格式输出，只输出 JSON 不要解释：\n\
             {{\n\
               \"facts\": [\n\
                 {{\"fact\": \"用户叫小明\", \"category\": \"个人信息\", \"supersedes\": null}},\n\
                 {{\"fact\": \"小明喜欢打游戏\", \"category\": \"偏好\", \"supersedes\": null}},\n\
                 {{\"fact\": \"小明今年21岁\", \"category\": \"个人信息\", \"supersedes\": 2}}\n\
               ],\n\
               \"entities\": [\n\
                 {{\"name\": \"小明\", \"kind\": \"person\"}},\n\
                 {{\"name\": \"星巴克\", \"kind\": \"place\"}}\n\
               ]\n\
             }}",
            existing_section, conversation,
        )
    }

    /// Store extracted facts with Engram-style contradiction tracking.
    fn store_facts(
        db: &Connection,
        peer_id: &str,
        facts: &[ExtractedFact],
        logger: &Option<PluginLogger>,
    ) {
        for f in facts {
            // UPSERT: new fact, or bump importance + refresh timestamp on re-extraction.
            let result = db.execute(
                "INSERT INTO memories (peer_id, fact, category, is_active, importance) VALUES (?1, ?2, ?3, 1, 1)
                 ON CONFLICT(peer_id, fact) DO UPDATE SET
                     category=excluded.category,
                     is_active=1,
                     importance=importance+1,
                     created_at=CURRENT_TIMESTAMP",
                params![peer_id, f.fact, f.category],
            );

            match result {
                Ok(_) => {
                    // Get the id of the just-inserted/updated fact.
                    let new_id: Option<i64> = db
                        .query_row(
                            "SELECT id FROM memories WHERE peer_id=?1 AND fact=?2",
                            params![peer_id, f.fact],
                            |row| row.get(0),
                        )
                        .ok();

                    // If this fact supersedes an old one, mark the old as inactive
                    // and link both directions.
                    if let (Some(old_id), Some(nid)) = (f.supersedes, new_id) {
                        let _ = db.execute(
                            "UPDATE memories SET is_active=0, superseded_by=?1
                             WHERE id=?2 AND peer_id=?3 AND is_active=1",
                            params![nid, old_id, peer_id],
                        );
                    }

                    let supersedes_note = if f.supersedes.is_some() {
                        " (supersedes old)"
                    } else {
                        ""
                    };
                    if let Some(ref l) = logger {
                        l.info(format!(
                            "memory stored{} for {}: [{}] {}",
                            supersedes_note, peer_id, f.category, f.fact
                        ));
                    }
                }
                Err(e) => {
                    if let Some(ref l) = logger {
                        l.error(format!("failed to store memory: {}", e));
                    }
                }
            }
        }

        // Clean up: deactivate superseded facts older than the visibility window.
        let cutoff = format!("-{} days", SUPERSEDED_VISIBLE_DAYS);
        if let Err(e) = db.execute(
            "UPDATE memories SET is_active=-1 WHERE is_active=0 AND created_at < datetime('now', ?1)",
            params![cutoff],
        ) {
            if let Some(ref l) = logger {
                l.error(format!("failed to archive old memories: {}", e));
            }
        }
    }
}

impl Plugin for MemoryPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        let extract_every: usize = std::env::var("MEMORY_EXTRACT_EVERY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_EXTRACT_EVERY);
        let db_path = std::env::var("MEMORY_DB_PATH").unwrap_or_else(|_| "data/memories.db".into());

        // Ensure the data directory exists.
        if let Some(parent) = std::path::Path::new(&db_path).parent() {
            std::fs::create_dir_all(parent).ok();
        }

        let conn = Connection::open(&db_path)?;
        Self::init_schema(&conn)?;
        mem_sea::init_schema(&conn)?;

        let logger = ctx.logger.clone();

        let sea_recall = std::env::var("MEMORY_SEA_RECALL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SEA_RECALL);
        let sea_max_chars = std::env::var("MEMORY_SEA_MAX_CHARS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SEA_MAX_CHARS);
        let sea_scene_days: i64 = std::env::var("MEMORY_SCENE_OLDER_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SCENE_OLDER_DAYS);
        let sea_scene_gap: i64 = std::env::var("MEMORY_SCENE_GAP_MINUTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SCENE_GAP_MINUTES);
        let sea_scene_max: usize = std::env::var("MEMORY_SCENE_MAX_EVENTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SCENE_MAX_EVENTS);
        let backfill_limit = std::env::var("MEMORY_BACKFILL_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_BACKFILL_LIMIT);
        let backfill_enabled = std::env::var("MEMORY_BACKFILL")
            .ok()
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "disabled"))
            .unwrap_or(true);
        let proactive_days: i64 = std::env::var("MEMORY_PROACTIVE_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_PROACTIVE_DAYS)
            .clamp(1, 30);

        let entity_hop = std::env::var("MEMORY_ENTITY_HOP")
            .ok()
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "disabled"))
            .unwrap_or(true);

        let scenes_enabled = std::env::var("MEMORY_SCENES")
            .ok()
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "disabled"))
            .unwrap_or(true);

        // 主题线索（跨会话聚合）：在情景卡之上再串一层，可独立关闭。
        let threads_enabled = std::env::var("MEMORY_THREADS")
            .ok()
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "disabled"))
            .unwrap_or(true);

        // 跨平台身份别名：`telegram:xxx=android:yueyue,wechat:yy=android:yueyue`。
        // 显式配置而不是自动识别——把陌生人并进主人是不可逆的事故。
        let peer_aliases = mem_sea::parse_aliases(
            &std::env::var("MEMORY_PEER_ALIASES").unwrap_or_default(),
        );
        if !peer_aliases.is_empty() {
            // 启动即迁移一次历史数据（幂等），之后的读写靠 resolve_peer 归一化。
            match mem_sea::sync_aliases(&conn, &peer_aliases) {
                Ok(n) if n > 0 => logger.info(format!(
                    "peer aliases: {} 组，迁移 {} 条原话",
                    peer_aliases.len(),
                    n
                )),
                Ok(_) => logger.info(format!(
                    "peer aliases: {} 组（无历史需要迁移）",
                    peer_aliases.len()
                )),
                Err(e) => logger.warn(format!("peer aliases 迁移失败: {}", e)),
            }
        }

        // 语义召回（可选）：连不上向量服务就静默退回字面匹配，不影响对话。
        let embed_url = std::env::var("MEMORY_EMBED_URL").unwrap_or_else(|_| DEFAULT_EMBED_URL.into());
        let embed_enabled = !embed_url.trim().is_empty()
            && std::env::var("MEMORY_EMBED")
                .ok()
                .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "disabled"))
                .unwrap_or(true);
        let embed_batch: usize = std::env::var("MEMORY_EMBED_BATCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_EMBED_BATCH)
            .clamp(1, 64);
        let embed_timeout_ms: u64 = std::env::var("MEMORY_EMBED_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_EMBED_TIMEOUT_MS)
            .clamp(100, 10_000);
        let embed = if embed_enabled {
            Some(mem_sea::EmbedConfig {
                url: embed_url.trim().trim_end_matches('/').to_string(),
                timeout_ms: embed_timeout_ms,
            })
        } else {
            None
        };

        logger.info(format!(
            "started (extract_every={}, db={}, semantic={})",
            extract_every,
            db_path,
            embed
                .as_ref()
                .map(|c| c.url.clone())
                .unwrap_or_else(|| "off".into()),
        ));

        {
            let mut s = self.state.lock().unwrap();
            s.extract_every = extract_every;
            s.db = Some(conn);
            s.llm = ctx.llm.clone();
            s.logger = Some(logger);
            s.sea_recall = sea_recall;
            s.sea_max_chars = sea_max_chars;
            s.sea_scene_days = sea_scene_days;
            s.sea_scene_gap = sea_scene_gap;
            s.sea_scene_max = sea_scene_max;
            s.proactive_days = proactive_days;
            s.entity_hop = entity_hop;
            s.embed = embed.clone();
        }

        // 记忆海工具：让模型在被动词注入不够用时自己去翻海。
        if let Some(ref registry) = ctx.tool_registry {
            let mut registry = registry.lock();
            registry.register(Arc::new(MemorySearchTool {
                state: Arc::clone(&self.state),
            }));
            registry.register(Arc::new(MemoryTimelineTool {
                state: Arc::clone(&self.state),
            }));
            registry.register(Arc::new(MemoryThreadsTool {
                state: Arc::clone(&self.state),
            }));
            ctx.logger
                .info("registered tools: memory_search, memory_timeline, memory_threads");
        }

        // 记忆海回灌：独立连接 + 断点续传，不阻塞插件启动，也不卡主线程。
        //
        // 回灌完还要「续着跑」：`/api/chat`（手机端）这条路径不发布 user.message
        // 事件，插件收不到，只能靠扫 chat_history 补。只在启动时扫一次的话，
        // 手机上说过的旧话永远进不了海——重启前都搜不到自己刚说的事。
        // 所以按 `MEMORY_SEA_SYNC_SECS` 周期增量同步（0 = 只跑一次）。
        if backfill_enabled && backfill_limit > 0 {
            let sync_secs: u64 = std::env::var("MEMORY_SEA_SYNC_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_SEA_SYNC_SECS);
            let db_path = db_path.clone();
            let backfill_logger = ctx.logger.clone();
            std::thread::spawn(move || {
                let chat_db = std::env::var("CHAT_HISTORY_DB_PATH")
                    .unwrap_or_else(|_| "data/chat_history.db".into());
                let conn = match Connection::open(&db_path) {
                    Ok(conn) => conn,
                    Err(e) => {
                        backfill_logger.warn(format!("sea backfill skipped: {}", e));
                        return;
                    }
                };
                if let Err(e) = mem_sea::init_schema(&conn) {
                    backfill_logger.warn(format!("sea backfill schema failed: {}", e));
                    return;
                }
                // 索引自愈：删过事件之后 FTS 会留孤儿行，行数对不上就重建一次。
                if let Ok((events, fts)) = mem_sea::index_row_count(&conn) {
                    if events != fts {
                        match mem_sea::rebuild_index(&conn) {
                            Ok(n) => backfill_logger.info(format!(
                                "sea index rebuilt: {} rows (events={}, fts={})",
                                n, events, fts
                            )),
                            Err(e) => {
                                backfill_logger.warn(format!("sea index rebuild failed: {}", e))
                            }
                        }
                    }
                }
                let mut first = true;
                let mut embed_failed = false;
                loop {
                    match mem_sea::backfill_from_chat_history(&conn, &chat_db, backfill_limit) {
                        Ok(0) => {
                            // 首次启动的「没有新历史」是有用的信号，之后的空轮不刷屏。
                            if first {
                                backfill_logger.info("sea backfill: no new history");
                            }
                        }
                        Ok(n) => backfill_logger.info(format!("sea sync: imported {} messages", n)),
                        Err(e) => backfill_logger.error(format!("sea backfill failed: {}", e)),
                    }
                    // 补齐新原文的向量（语义召回用）。失败只告警一次，不刷屏。
                    if let Some(cfg) = embed.as_ref() {
                        let mut added = 0usize;
                        let mut err: Option<String> = None;
                        for _ in 0..EMBED_BATCHES_PER_ROUND {
                            match backfill_vectors(&conn, cfg, embed_batch) {
                                Ok(n) if n > 0 => {
                                    added += n;
                                    if n < embed_batch {
                                        break;
                                    }
                                }
                                Ok(_) => break,
                                Err(e) => {
                                    err = Some(e);
                                    break;
                                }
                            }
                        }
                        if added > 0 {
                            backfill_logger.info(format!(
                                "sea vectors: +{} (total {})",
                                added,
                                mem_sea::vector_count(&conn)
                            ));
                        }
                        match err {
                            Some(e) if !embed_failed => {
                                backfill_logger.warn(format!(
                                    "sea vectors unavailable ({}), 语义召回暂时降级为字面匹配",
                                    e
                                ));
                                embed_failed = true;
                            }
                            None => embed_failed = false,
                            _ => {}
                        }
                    }

                    // 原文进海之后顺手把「聊完的那几段」封成情景卡。
                    if scenes_enabled {
                        match mem_sea::build_all_scenes(&conn, sea_scene_gap, sea_scene_max) {
                            Ok(n) if n > 0 => {
                                backfill_logger.info(format!("sea scenes: built {} cards", n))
                            }
                            Ok(_) => {}
                            Err(e) => {
                                backfill_logger.warn(format!("sea scenes failed: {}", e))
                            }
                        }
                    }
                    // 卡片落定之后再串线索：跨多天的同一件事并成一条，召回/主动开口都能用。
                    if threads_enabled {
                        match mem_sea::build_all_threads(&conn) {
                            Ok(n) if n > 0 => {
                                backfill_logger.info(format!("sea threads: built {} lines", n))
                            }
                            Ok(_) => {}
                            Err(e) => {
                                backfill_logger.warn(format!("sea threads failed: {}", e))
                            }
                        }
                    }
                    first = false;
                    if sync_secs == 0 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(sync_secs));
                }
            });
        }

        Ok(())
    }

    fn stop(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.llm = None;
            s.logger = None;
            s.db = None;
        }
        log::info!("[memory-plugin] stopped");
    }

    fn on_event(&self, event: &Event) -> bool {
        match event.topic.as_str() {
            "user.message" | "assistant.message" => {
                let peer_id = match Self::peer_id_from_event(&event.data) {
                    Some(id) => id,
                    None => return true,
                };
                // 同一人跨平台：先把 peer 归一到主身份，再落海/抽取/拼 prompt。
                // 否则 telegram 和 android 两个身份各攒一半记忆，谁都读不全。
                let peer_id = {
                    let s = match self.state.lock() {
                        Ok(s) => s,
                        Err(_) => return true,
                    };
                    s.db.as_ref()
                        .map(|db| mem_sea::resolve_peer(db, &peer_id))
                }
                .unwrap_or(peer_id);
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if text.is_empty() {
                    return true;
                }
                let role = if event.topic == "user.message" {
                    "user"
                } else {
                    "assistant"
                };

                let (should_extract, conversation, llm, existing_facts, logger) = {
                    let mut s = match self.state.lock() {
                        Ok(s) => s,
                        Err(_) => return true,
                    };

                    // 记忆海：原文先落海（hash 去重），抽取失败也不影响原文可检索。
                    if let Some(db) = s.db.as_ref() {
                        if let Err(e) = mem_sea::index_message(db, &peer_id, role, &text) {
                            if let Some(ref l) = s.logger {
                                l.error(format!("sea index failed: {}", e));
                            }
                        }
                    }

                    let extract_every = s.extract_every;
                    let (should_extract, conversation) = {
                        let peer = s.peers.entry(peer_id.clone()).or_default();
                        if peer.extracting {
                            return true;
                        }

                        peer.buffer.push((role.to_string(), text));
                        peer.msg_count += 1;

                        if peer.msg_count >= extract_every {
                            peer.extracting = true;
                            let conversation = peer
                                .buffer
                                .iter()
                                .map(|(r, t)| format!("{}: {}", r, t))
                                .collect::<Vec<_>>()
                                .join("\n");
                            (true, conversation)
                        } else {
                            (false, String::new())
                        }
                    };

                    if should_extract {
                        let logger = s.logger.clone();
                        if let Some(db) = s.db.as_ref() {
                            Self::backfill_legacy_memories_to_owner(db, &logger);
                        }
                        let existing =
                            s.db.as_ref()
                                .map(|db| Self::existing_facts_context(db, &peer_id))
                                .unwrap_or_default();
                        (true, conversation, s.llm.clone(), existing, logger)
                    } else {
                        (false, String::new(), None, String::new(), s.logger.clone())
                    }
                };

                if should_extract {
                    if let Some(llm) = llm {
                        let state = Arc::clone(&self.state);
                        let peer_id_for_task = peer_id.clone();
                        let prompt = Self::build_extraction_prompt(&conversation, &existing_facts);
                        let request = LlmRequest {
                            messages: vec![ChatMessage::user(prompt)],
                            model: None,
                            temperature: Some(0.3),
                            max_tokens: Some(1024),
                        };

                        std::thread::spawn(move || {
                            let rt = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .expect("tokio runtime for memory extraction");
                            rt.block_on(async {
                                let result = llm.send(request).await;
                                let response_text = match result {
                                    Ok(Ok(resp)) => resp.content,
                                    Ok(Err(e)) => {
                                        if let Ok(mut s) = state.lock() {
                                            if let Some(ref l) = s.logger {
                                                l.error(format!("LLM extraction error: {}", e));
                                            }
                                            if let Some(peer) = s.peers.get_mut(&peer_id_for_task) {
                                                peer.extracting = false;
                                            }
                                        }
                                        return;
                                    }
                                    Err(e) => {
                                        if let Ok(mut s) = state.lock() {
                                            if let Some(ref l) = s.logger {
                                                l.error(format!("LLM mailbox error: {}", e));
                                            }
                                            if let Some(peer) = s.peers.get_mut(&peer_id_for_task) {
                                                peer.extracting = false;
                                            }
                                        }
                                        return;
                                    }
                                };

                                let content = response_text.trim();
                                let json_str = if let Some(start) = content.find('{') {
                                    if let Some(end) = content.rfind('}') {
                                        &content[start..=end]
                                    } else {
                                        content
                                    }
                                } else {
                                    content
                                };

                                match serde_json::from_str::<ExtractionResult>(json_str) {
                                    Ok(extracted) => {
                                        let result = {
                                            let mut s = state.lock().unwrap();
                                            let db = s.db.as_ref();
                                            let logger = s.logger.clone();
                                            let fact_count = extracted.facts.len();
                                            let mut entity_count = 0usize;
                                            if let Some(db) = db {
                                                Self::store_facts(
                                                    db,
                                                    &peer_id_for_task,
                                                    &extracted.facts,
                                                    &logger,
                                                );
                                                let items: Vec<(String, String)> = extracted
                                                    .entities
                                                    .iter()
                                                    .map(|e| (e.name.clone(), e.kind.clone()))
                                                    .collect();
                                                match mem_sea::upsert_entities(
                                                    db,
                                                    &peer_id_for_task,
                                                    &items,
                                                ) {
                                                    Ok(n) => entity_count = n,
                                                    Err(e) => {
                                                        if let Some(ref l) = logger {
                                                            l.error(format!(
                                                                "entity store failed: {}",
                                                                e
                                                            ));
                                                        }
                                                    }
                                                }
                                            }
                                            if let Some(peer) = s.peers.get_mut(&peer_id_for_task) {
                                                peer.buffer.clear();
                                                peer.msg_count = 0;
                                                peer.extracting = false;
                                            }
                                            ((fact_count, entity_count), logger)
                                        };
                                        if let Some(ref l) = result.1 {
                                            l.info(format!(
                                                "extracted {} facts, {} entities for {}",
                                                result.0 .0, result.0 .1, peer_id_for_task
                                            ));
                                        }
                                    }
                                    Err(e) => {
                                        if let Ok(mut s) = state.lock() {
                                            if let Some(ref l) = s.logger {
                                                l.error(format!(
                                                    "failed to parse extraction JSON: {} — raw: {}",
                                                    e, content
                                                ));
                                            }
                                            if let Some(peer) = s.peers.get_mut(&peer_id_for_task) {
                                                peer.extracting = false;
                                            }
                                        }
                                    }
                                }
                            });
                        });
                    } else {
                        if let Ok(mut s) = self.state.lock() {
                            if let Some(ref l) = logger {
                                l.error(format!(
                                    "LLM unavailable for memory extraction: {}",
                                    peer_id
                                ));
                            }
                            if let Some(peer) = s.peers.get_mut(&peer_id) {
                                peer.extracting = false;
                            }
                        }
                    }
                }
                true
            }
            _ => true,
        }
    }

    fn snapshot(&self) -> Option<String> {
        None
    }

    /// 事实层快照（不含记忆海召回），用于无 query 的场景（如 agent loop）。
    fn snapshot_for_peer(&self, peer_id: &str) -> Option<String> {
        let peer_id = peer_id.trim();
        if peer_id.is_empty() {
            return None;
        }
        let s = self.state.lock().ok()?;
        let db = s.db.as_ref()?;
        // 跨平台别名：别名身份看到的是主身份那份记忆。
        let peer = mem_sea::resolve_peer(db, peer_id);
        let logger = s.logger.clone();
        Self::facts_snapshot(db, &peer, &logger)
    }

    /// 记忆海入口：常驻事实 + 按当前 query 召回的原文片段。
    fn snapshot_for_query(&self, peer_id: &str, query: &str) -> Option<String> {
        let peer_id = peer_id.trim();
        if peer_id.is_empty() {
            return None;
        }
        // 跨平台别名：整条路径都按主身份走（事实/召回/线索/主动回忆一视同仁）。
        let peer = match self.state.lock() {
            Ok(s) => s.db.as_ref().map(|db| mem_sea::resolve_peer(db, peer_id)),
            Err(_) => None,
        }
        .unwrap_or_else(|| peer_id.to_string());
        let peer_id = peer.as_str();

        // 主动触发 / 定时提醒注入的临时指令，本身不是一个「检索意图」：
        // 拿它去检索只会召回字面匹配「系统」「沉默」的垃圾，而这些正是主动开口时最没用的话。
        // 这时候宿主需要的是「最近聊到哪儿了」，所以走主动回忆路径。
        if mem_sea::is_control_text(query) {
            let s = match self.state.lock() {
                Ok(s) => s,
                Err(_) => return None,
            };
            let db = s.db.as_ref()?;
            let facts = Self::facts_snapshot(db, peer_id, &s.logger);
            let digest =
                mem_sea::recent_digest(db, peer_id, s.proactive_days, s.sea_max_chars)
                    .unwrap_or_default();
            return match (facts, digest.is_empty()) {
                (Some(f), false) => Some(format!("{}\n{}", f, digest)),
                (Some(f), true) => Some(f),
                (None, false) => Some(digest),
                (None, true) => None,
            };
        }

        // query 向量在拿锁之前算好：持锁期间不做 HTTP，避免卡住其它记忆操作。
        let embed = match self.state.lock() {
            Ok(s) => s.embed.clone(),
            Err(_) => None,
        };
        let query_vec: Option<Vec<f32>> = embed.as_ref().and_then(|cfg| {
            let mut vectors = mem_sea::embed_texts(cfg, &[query.to_string()]).ok()?;
            vectors.pop().filter(|v| !v.is_empty())
        });

        let (facts, sea) = {
            let s = match self.state.lock() {
                Ok(s) => s,
                Err(_) => return None,
            };
            let db = s.db.as_ref()?;
            let logger = s.logger.clone();
            let facts = Self::facts_snapshot(db, peer_id, &logger);

            // 召回失败不能让整轮对话失去画像，所以 err 直接降级为空。
            // 有 query 向量时走「字面 ∪ 语义」混合召回，否则纯字面。
            let hits = match query_vec.as_deref() {
                Some(qv) => {
                    let spec = mem_sea::SeaQuerySpec {
                        text: query.to_string(),
                        limit: s.sea_recall,
                        role: None,
                        since_days: None,
                    };
                    mem_sea::search_hybrid(
                        db,
                        peer_id,
                        &spec,
                        Some(qv),
                        s.sea_recall,
                        s.entity_hop,
                    )
                    .unwrap_or_default()
                }
                None => mem_sea::search(db, peer_id, query, s.sea_recall).unwrap_or_default(),
            };
            let sea = if hits.is_empty() {
                String::new()
            } else {
                // 冷记忆只给情景卡，热记忆给原话：既省预算，也不至于把上个月的一句话
                // 当成「他刚刚说的」。
                let mut text = mem_sea::render_recall(
                    db,
                    peer_id,
                    &hits,
                    s.sea_max_chars,
                    220,
                    s.sea_scene_days,
                );
                // 命中的事如果属于一条跨天的线索，把线索一并给出来——
                // 「这是第几次聊起、上次聊到哪」决定这次该怎么接话。
                // 只花召回剩下的预算（封顶 280 字），不挤占原文的位置。
                let thread_budget = s
                    .sea_max_chars
                    .saturating_sub(text.chars().count())
                    .min(280);
                if thread_budget >= 60 {
                    let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
                    if let Ok(threads) = mem_sea::threads_for_events(db, peer_id, &ids, 2) {
                        let thread_text = mem_sea::render_threads(&threads, thread_budget);
                        if !thread_text.is_empty() {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&thread_text);
                        }
                    }
                }
                let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
                let _ = mem_sea::mark_hits(db, &ids);
                text
            };
            (facts, sea)
        };

        match (facts, sea.is_empty()) {
            (Some(f), false) => Some(format!("{}\n{}", f, sea)),
            (Some(f), true) => Some(f),
            (None, false) => Some(sea),
            (None, true) => None,
        }
    }
}

impl MemoryPlugin {
    /// 事实层：按时间桶分组，每桶取前 3 条（原 snapshot_for_peer 逻辑）。
    fn facts_snapshot(
        db: &Connection,
        peer_id: &str,
        logger: &Option<PluginLogger>,
    ) -> Option<String> {
        Self::backfill_legacy_memories_to_owner(db, logger);

        let mut stmt = db
            .prepare(
                "SELECT fact, is_active, created_at FROM memories
                 WHERE peer_id=?1 AND is_active >= 0
                 ORDER BY is_active DESC, importance DESC, created_at DESC",
            )
            .ok()?;

        let mut labeled: Vec<(String, Vec<String>)> = Vec::new();

        let now = chrono::Local::now();
        let today = now.date_naive();
        let weekday = today.weekday().num_days_from_monday();
        let week_start = today - chrono::Duration::days(weekday as i64);
        let last_week_start = week_start - chrono::Duration::days(7);
        let month_start = today.with_day(1).unwrap();
        let last_month_start = if today.month() == 1 {
            chrono::NaiveDate::from_ymd_opt(today.year() - 1, 12, 1).unwrap()
        } else {
            chrono::NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1).unwrap()
        };

        let rows: Vec<(String, bool, chrono::NaiveDate)> = stmt
            .query_map(params![peer_id], |row| {
                let fact: String = row.get(0)?;
                let active: i64 = row.get(1)?;
                let created: String = row.get(2)?;
                let date = chrono::NaiveDateTime::parse_from_str(&created, "%Y-%m-%d %H:%M:%S")
                    .map(|dt| dt.date())
                    .unwrap_or(today);
                Ok((fact, active != 0, date))
            })
            .ok()?
            .filter_map(|r| r.ok())
            .collect();

        if rows.is_empty() {
            return None;
        }

        for (fact, is_active, date) in rows {
            let label: String = if date >= week_start {
                "本周".into()
            } else if date >= last_week_start {
                "上周".into()
            } else if date >= month_start {
                "本月".into()
            } else if date >= last_month_start {
                "上月".into()
            } else if date.year() == today.year() {
                format!("{}月", date.month())
            } else {
                "更早".into()
            };

            let prefix = if is_active {
                "[记忆]"
            } else {
                "[记忆][已过时]"
            };
            let line = format!("{} {}", prefix, fact);

            if let Some((_, facts)) = labeled.iter_mut().find(|(l, _)| l == &label) {
                facts.push(line);
            } else {
                labeled.push((label.clone(), vec![line]));
            }
        }

        if labeled.is_empty() {
            return None;
        }

        // Each bucket: top 3 by original order (already importance-sorted from DB).
        let lines: Vec<String> = labeled
            .into_iter()
            .flat_map(|(label, facts)| {
                let top: Vec<String> = facts.into_iter().take(3).collect();
                std::iter::once(format!("[记忆][{}]", label))
                    .chain(top.into_iter())
                    .chain(std::iter::once(String::new()))
            })
            .collect();

        Some(lines.join("\n").trim_end().to_string())
    }
}

// ── Tools ────────────────────────────────────────────────────────────────────

/// 工具执行时用哪个 peer 的记忆海：
/// 宿主会绑定当前对话的 peer；agent loop 等没有 peer 的场景回落到主人。
/// 把还没算向量的原文补上（后台线程调用）。返回本批成功条数。
fn backfill_vectors(
    conn: &Connection,
    cfg: &mem_sea::EmbedConfig,
    batch: usize,
) -> Result<usize, String> {
    let pending = mem_sea::pending_vectors(conn, batch).map_err(|e| e.to_string())?;
    if pending.is_empty() {
        return Ok(0);
    }

    let texts: Vec<String> = pending.iter().map(|(_, c)| c.clone()).collect();
    let vectors = mem_sea::embed_texts(cfg, &texts)?;
    if vectors.len() != pending.len() {
        return Err(format!(
            "向量条数不匹配: {} != {}",
            vectors.len(),
            pending.len()
        ));
    }

    let items: Vec<(i64, Vec<f32>)> = pending.iter().map(|(id, _)| *id).zip(vectors).collect();
    mem_sea::save_vectors(conn, &items).map_err(|e| e.to_string())
}

fn resolve_peer_for_tool(state: &SharedState, ctx_peer: Option<&str>) -> Option<String> {
    // 1) 显式上下文（跨 DLL 唯一可靠的途径）
    if let Some(peer) = ctx_peer.map(str::trim).filter(|p| !p.is_empty()) {
        return Some(peer.to_string());
    }
    // 2) 同进程内联注册时的 thread-local 绑定
    if let Some(peer) = plugin_interface::tool_context::current_peer() {
        return Some(peer);
    }
    // 3) 实在不知道是谁，退回主人
    let _ = state;
    MemoryPlugin::owner_peer_id_from_chat_store()
}

struct MemorySearchTool {
    state: Arc<Mutex<SharedState>>,
}

impl ToolExecutor for MemorySearchTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "memory_search".into(),
            description: "搜索长期记忆（原文海）。当用户提到过去说过的话、久远的细节、之前发生的事，\
                          而当前上下文里没有时，用它检索原始对话片段。query 用具体的名词（人名/地点/物品/事件）效果最好。"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "检索关键词或一句话，中文直接写" },
                    "limit": { "type": "integer", "description": "返回条数，默认 8，最大 20" },
                    "days": { "type": "integer", "description": "只看最近多少天；省略表示不限时间" },
                    "role": { "type": "string", "enum": ["user", "assistant"], "description": "只看某一方说过的话" }
                },
                "required": ["query"]
            }),
            internal: false,
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.run(args, None)
    }

    fn execute_with_ctx(
        &self,
        args: &serde_json::Value,
        ctx: &plugin_interface::ToolContext,
    ) -> ToolResult {
        self.run(args, ctx.peer())
    }
}

impl MemorySearchTool {
    fn run(&self, args: &serde_json::Value, ctx_peer: Option<&str>) -> ToolResult {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if query.is_empty() {
            return ToolResult::err("query 不能为空");
        }

        let spec = mem_sea::SeaQuerySpec {
            text: query,
            limit: args.get("limit").and_then(|v| v.as_u64()).unwrap_or(8) as usize,
            role: args
                .get("role")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            since_days: args.get("days").and_then(|v| v.as_i64()),
        };

        // 先把 query 向量算好（不持锁），再进临界区做检索。
        let embed = match self.state.lock() {
            Ok(s) => s.embed.clone(),
            Err(_) => return ToolResult::err("记忆状态不可用"),
        };
        let query_vec: Option<Vec<f32>> = embed.as_ref().and_then(|cfg| {
            let mut vectors = mem_sea::embed_texts(cfg, &[spec.text.clone()]).ok()?;
            vectors.pop().filter(|v| !v.is_empty())
        });

        let state = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return ToolResult::err("记忆状态不可用"),
        };
        let Some(db) = state.db.as_ref() else {
            return ToolResult::err("记忆库未打开");
        };
        let Some(peer) = resolve_peer_for_tool(&state, ctx_peer) else {
            return ToolResult::err("无法确定当前对话身份，检索已取消");
        };
        // 跨平台别名：用别名账号问旧事，也要能翻到主身份那份记忆。
        let peer = mem_sea::resolve_peer(db, &peer);

        // 有向量就走混合召回（能命中近义表达），否则纯字面。
        let result = mem_sea::search_hybrid(
            db,
            &peer,
            &spec,
            query_vec.as_deref(),
            spec.limit,
            state.entity_hop,
        );
        if let Some(l) = state.logger.as_ref() {
            l.info(format!(
                "memory_search peer={} query={:?} hits={}",
                peer,
                spec.text,
                result.as_ref().map(|h| h.len()).unwrap_or(0)
            ));
        }
        match result {
            Ok(hits) if hits.is_empty() => ToolResult::ok(
                "记忆海里没有找到相关内容。可以换更具体的关键词（人名、地点、物品、事件）再试一次；\
                 或改用 memory_timeline 按时间回看。",
            ),
            Ok(hits) => {
                let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
                let _ = mem_sea::mark_hits(db, &ids);
                let body = mem_sea::render_with(&hits, 4000, 400);
                ToolResult::ok(&format!(
                    "记忆海命中 {} 条（相关度从高到低）：\n{}",
                    hits.len(),
                    body
                ))
            }
            Err(e) => ToolResult::err(&format!("检索失败：{}", e)),
        }
    }
}

struct MemoryTimelineTool {
    state: Arc<Mutex<SharedState>>,
}

impl ToolExecutor for MemoryTimelineTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "memory_timeline".into(),
            description: "按时间回看最近的对话记录（从早到晚）。适合「最近几天都聊了什么」这类问题，\
                          或想确认某件事发生的大致时间。"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "days": { "type": "integer", "description": "回看最近多少天，默认 7" },
                    "limit": { "type": "integer", "description": "最多多少条消息，默认 40，最大 120" }
                }
            }),
            internal: false,
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.run(args, None)
    }

    fn execute_with_ctx(
        &self,
        args: &serde_json::Value,
        ctx: &plugin_interface::ToolContext,
    ) -> ToolResult {
        self.run(args, ctx.peer())
    }
}

impl MemoryTimelineTool {
    fn run(&self, args: &serde_json::Value, ctx_peer: Option<&str>) -> ToolResult {
        let days = args.get("days").and_then(|v| v.as_i64()).unwrap_or(7);
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(40) as usize;

        let state = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return ToolResult::err("记忆状态不可用"),
        };
        let Some(db) = state.db.as_ref() else {
            return ToolResult::err("记忆库未打开");
        };
        let Some(peer) = resolve_peer_for_tool(&state, ctx_peer) else {
            return ToolResult::err("无法确定当前对话身份，检索已取消");
        };
        // 跨平台别名：用别名账号问旧事，也要能翻到主身份那份记忆。
        let peer = mem_sea::resolve_peer(db, &peer);

        let result = mem_sea::timeline(db, &peer, Some(days), limit);
        // 先给「那几天都干了什么」的卡片，再给明细：模型多半只需要前者。
        let scenes = mem_sea::scenes_since(db, &peer, Some(days), 12).unwrap_or_default();
        if let Some(l) = state.logger.as_ref() {
            l.info(format!(
                "memory_timeline peer={} days={} hits={}",
                peer,
                days,
                result.as_ref().map(|h| h.len()).unwrap_or(0)
            ));
        }
        match result {
            Ok(hits) if hits.is_empty() => {
                ToolResult::ok(&format!("最近 {} 天没有可回看的记录。", days))
            }
            Ok(hits) => {
                let detail = mem_sea::render_timeline(&hits, 4000);
                let cards = mem_sea::render_scenes(&scenes, 1200);
                let body = if cards.is_empty() {
                    detail
                } else {
                    format!("【情景卡】\n{}\n--- 明细 ---\n{}", cards, detail)
                };
                ToolResult::ok(&format!(
                    "最近 {} 天的 {} 条记录（从早到晚）：\n{}",
                    days,
                    hits.len(),
                    body
                ))
            }
            Err(e) => ToolResult::err(&format!("回看失败：{}", e)),
        }
    }
}

struct MemoryThreadsTool {
    state: Arc<Mutex<SharedState>>,
}

impl ToolExecutor for MemoryThreadsTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "memory_threads".into(),
            description: "查看最近持续在聊的话题主线（跨多天、多次聊到的同一件事）。\
                          适合「最近在操心什么」「那件事后来聊到哪了」这类问题；\
                          想要具体内容再用 memory_search 按关键词查。"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "days": { "type": "integer", "description": "只看最近多少天内还有进展的主线，默认 14" },
                    "limit": { "type": "integer", "description": "返回条数，默认 6，最大 20" }
                }
            }),
            internal: false,
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.run(args, None)
    }

    fn execute_with_ctx(
        &self,
        args: &serde_json::Value,
        ctx: &plugin_interface::ToolContext,
    ) -> ToolResult {
        self.run(args, ctx.peer())
    }
}

impl MemoryThreadsTool {
    fn run(&self, args: &serde_json::Value, ctx_peer: Option<&str>) -> ToolResult {
        let days = args.get("days").and_then(|v| v.as_i64()).unwrap_or(14);
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(6) as usize;

        let state = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return ToolResult::err("记忆状态不可用"),
        };
        let Some(db) = state.db.as_ref() else {
            return ToolResult::err("记忆库未打开");
        };
        let Some(peer) = resolve_peer_for_tool(&state, ctx_peer) else {
            return ToolResult::err("无法确定当前对话身份，检索已取消");
        };
        // 跨平台别名：用别名账号问旧事，也要能翻到主身份那份记忆。
        let peer = mem_sea::resolve_peer(db, &peer);

        let result = mem_sea::recent_threads(db, &peer, days, limit);
        if let Some(l) = state.logger.as_ref() {
            l.info(format!(
                "memory_threads peer={} days={} hits={}",
                peer,
                days,
                result.as_ref().map(|t| t.len()).unwrap_or(0)
            ));
        }
        match result {
            Ok(threads) if threads.is_empty() => ToolResult::ok(&format!(
                "最近 {} 天没有跨天持续的话题主线；可以用 memory_timeline 按时间回看。",
                days
            )),
            Ok(threads) => {
                let body = mem_sea::render_threads(&threads, 3000);
                ToolResult::ok(&format!(
                    "最近 {} 天仍在持续的 {} 条话题主线（按最近一次聊起排序）：\n{}",
                    days,
                    threads.len(),
                    body
                ))
            }
            Err(e) => ToolResult::err(&format!("查询失败：{}", e)),
        }
    }
}

// ── FFI exports ──────────────────────────────────────────────────────────────
#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(MemoryPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

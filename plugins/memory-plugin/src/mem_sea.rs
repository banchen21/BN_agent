//! 记忆海 · 原文层（episodes）+ FTS5 检索。
//!
//! 与 `memories` 的事实层互补：
//! - 事实层（`memories`）：LLM 抽取的稳定画像，双时态、带矛盾链，量少。
//! - 原文层（`mem_events`）：每条消息的原话，hash 去重，靠 FTS5 按 query 召回，量可无限增长。
//!
//! ## 中文分词的坑
//!
//! FTS5 默认 `unicode61` 不切中文词，整句会成为一个 token，等于搜不到；
//! 而 `trigram` 又要求查询是 3 字以上的**连续**子串（「冰岛极光」搜不到「去冰岛看极光」）。
//!
//! 所以入库前自己做 bigram 伪分词：把中文连续段切成相邻双字
//! 「我打算去冰岛看极光」→ `我打 打算 算去 去冰 冰岛 岛看 看极 …`，
//! 查询侧同样切分后 OR 起来（`"冰岛" OR "岛看" OR "看极" OR "极光"`），
//! 词序不同、中间隔了字也能命中，2 字词（极光、键盘）更是直接精确匹配。
//! 索引仍是 FTS5 + unicode61 + bm25，零额外依赖。

use rusqlite::{params, Connection, OptionalExtension};

const FTS_TABLE: &str = "mem_events_fts";
/// 单条消息入库的最大字符数，超出部分截断（只影响检索，不影响 chat_history）。
const MAX_INDEXED_CHARS: usize = 8000;
/// 一条 query 最多生成多少个检索词，防止长文本把 SQL 撑爆。
const MAX_TERMS: usize = 12;
/// 召回时的时间衰减半衰期（天）。
const RECENCY_HALF_LIFE_DAYS: f64 = 45.0;

/// 综合排序时相关度与多样性的权衡（MMR λ，1=只看相关度）。
const MMR_LAMBDA: f64 = 0.75;

/// 一条召回结果。
#[derive(Debug, Clone)]
pub struct SeaHit {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: String,
    pub hit_count: i64,
    pub score: f64,
    /// 语义相似度（余弦，向量层命中才有值）。
    pub sim: Option<f32>,
}

/// 网关安全审查的罐头回复。它不是任何一方真正说过的话，只是拒绝模板；
/// 一旦被记忆海召回并塞回上下文，模型会跟着重复拒绝，形成自我强化的死循环。
pub fn is_safety_refusal(content: &str) -> bool {
    let t = content.trim_start();
    t.starts_with("抱歉，系统检测到您当前输入的信息存在敏感内容")
        || t.starts_with("系统检测到您当前输入的信息存在敏感内容")
}

/// SQL 侧的同一条过滤（不带表别名的 `content` 列）。
const NOT_REFUSAL_SQL: &str = "content NOT LIKE '抱歉，系统检测到您当前输入的信息存在敏感内容%' \
     AND content NOT LIKE '系统检测到您当前输入的信息存在敏感内容%'";

/// SQL 侧的同一条过滤（表别名为 `e` 时用）。
const NOT_REFUSAL_SQL_E: &str = "e.content NOT LIKE '抱歉，系统检测到您当前输入的信息存在敏感内容%' \
     AND e.content NOT LIKE '系统检测到您当前输入的信息存在敏感内容%'";

// ── Schema ───────────────────────────────────────────────────────────────────

/// 建表（幂等）+ 开启 WAL。`memories` 事实表仍由 lib.rs 负责。
pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    // WAL 让回灌线程与主线程可以并发读写；busy_timeout 避免瞬时锁冲突直接报错。
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mem_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            peer_id TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            hit_count INTEGER NOT NULL DEFAULT 0,
            last_hit_at DATETIME DEFAULT NULL,
            UNIQUE(peer_id, content_hash)
        );
        CREATE INDEX IF NOT EXISTS idx_mem_events_peer ON mem_events(peer_id, id);
        CREATE TABLE IF NOT EXISTS mem_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        -- 情景卡：把一段连续对话压成「话题 + 代表原话」，冷记忆注入时用它替代逐条原文。
        CREATE TABLE IF NOT EXISTS mem_scenes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            peer_id TEXT NOT NULL,
            title TEXT NOT NULL,
            summary TEXT NOT NULL,
            keywords TEXT NOT NULL DEFAULT '',
            start_event_id INTEGER NOT NULL,
            end_event_id INTEGER NOT NULL,
            start_at TEXT NOT NULL,
            end_at TEXT NOT NULL,
            event_count INTEGER NOT NULL DEFAULT 0,
            built_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(peer_id, start_event_id)
        );
        CREATE INDEX IF NOT EXISTS idx_mem_scenes_peer ON mem_scenes(peer_id, end_event_id);
        -- 向量层：f32 小端 BLOB，维度记在行上，换模型时整表清掉重算即可。
        CREATE TABLE IF NOT EXISTS mem_vectors (
            event_id INTEGER PRIMARY KEY,
            dim INTEGER NOT NULL,
            vec BLOB NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        -- 实体层：人/地/物/作品。用 name 做主键而不是 id——实体数量在千级，
        -- 存名字让「按名字查」不用回表，代价只是改名要重算（罕见）。
        CREATE TABLE IF NOT EXISTS mem_entities (
            peer_id TEXT NOT NULL,
            name TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'other',
            mentions INTEGER NOT NULL DEFAULT 1,
            first_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            last_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (peer_id, name)
        );
        -- 共现边：同一次抽取里一起出现的实体连一条，weight 是共现次数。
        -- 只记共现，不猜关系——「一起被提到」是事实，「是什么关系」要靠上层判断。
        CREATE TABLE IF NOT EXISTS mem_entity_edges (
            peer_id TEXT NOT NULL,
            a TEXT NOT NULL,
            b TEXT NOT NULL,
            weight INTEGER NOT NULL DEFAULT 1,
            last_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (peer_id, a, b)
        );
        CREATE INDEX IF NOT EXISTS idx_mem_edges_a ON mem_entity_edges(peer_id, a);
        -- 主题线索：把跨多天、多张情景卡的「同一件事」聚成一条线。
        -- 纯派生数据（由 mem_scenes + mem_entities 算出），指纹不变不重算。
        CREATE TABLE IF NOT EXISTS mem_threads (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            peer_id TEXT NOT NULL,
            label TEXT NOT NULL,
            summary TEXT NOT NULL,
            start_at TEXT NOT NULL,
            end_at TEXT NOT NULL,
            scene_count INTEGER NOT NULL DEFAULT 0,
            event_count INTEGER NOT NULL DEFAULT 0,
            built_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_mem_threads_peer ON mem_threads(peer_id, end_at);
        CREATE TABLE IF NOT EXISTS mem_thread_scenes (
            peer_id TEXT NOT NULL,
            thread_id INTEGER NOT NULL,
            scene_id INTEGER NOT NULL,
            PRIMARY KEY (thread_id, scene_id)
        );
        CREATE INDEX IF NOT EXISTS idx_mem_thread_scenes_scene ON mem_thread_scenes(peer_id, scene_id);
        -- 身份别名：同一个人在 telegram / android / 微信各有各的 peer_id，
        -- 记忆海按 peer 隔离 → 「六月说过的话」和「今天说的话」互相看不见。
        -- 这里显式记「别名 → 主身份」，读写两侧都做一次归一化。
        CREATE TABLE IF NOT EXISTS mem_peer_aliases (
            alias TEXT PRIMARY KEY,
            canonical TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );",
    )?;

    ensure_fts(conn)
}

fn ensure_fts(conn: &Connection) -> rusqlite::Result<()> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            params![FTS_TABLE],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(sql) = existing {
        if sql.to_lowercase().contains("unicode61") {
            return Ok(());
        }
        // P0 首版用的是 trigram，分词方案变了就重建（数据源是 mem_events，不会丢内容）。
        conn.execute_batch(&format!("DROP TABLE {};", FTS_TABLE))?;
    }

    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE {} USING fts5(body, tokenize='unicode61 remove_diacritics 2');",
        FTS_TABLE
    ))?;
    set_meta(conn, "fts_tokenizer", "bigram+unicode61")?;
    rebuild_index(conn)?;
    Ok(())
}

/// 原文表与倒排表的行数（events, fts）。两者不等说明 FTS 里留了孤儿行
/// （删事件时索引没跟着删），既浪费空间又可能命中脏数据。
pub fn index_row_count(conn: &Connection) -> rusqlite::Result<(usize, usize)> {
    let fts: usize = conn.query_row(
        &format!("SELECT count(*) FROM {}", FTS_TABLE),
        [],
        |r| r.get(0),
    )?;
    let events: usize = conn.query_row("SELECT count(*) FROM mem_events", [], |r| r.get(0))?;
    Ok((events, fts))
}

/// 用 `mem_events` 重建整张倒排表（换分词方案 / 索引损坏时调用）。
pub fn rebuild_index(conn: &Connection) -> rusqlite::Result<usize> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, content FROM mem_events")?;
        let iter = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        iter.filter_map(|r| r.ok()).collect()
    };

    conn.execute(&format!("DELETE FROM {}", FTS_TABLE), [])?;
    for (id, content) in &rows {
        conn.execute(
            &format!("INSERT INTO {}(rowid, body) VALUES (?1, ?2)", FTS_TABLE),
            params![id, segment_text(content)],
        )?;
    }
    Ok(rows.len())
}

/// 中文连续段切成相邻双字（bigram），英文/数字按原样保留，其余字符变分隔符。
pub fn segment_text(text: &str) -> String {
    fn push_run(run: &mut Vec<char>, tokens: &mut Vec<String>) {
        match run.len() {
            0 => {}
            1 => tokens.push(run[0].to_string()),
            _ => {
                for pair in run.windows(2) {
                    tokens.push(pair.iter().collect());
                }
            }
        }
        run.clear();
    }

    let mut tokens: Vec<String> = Vec::with_capacity(text.len());
    let mut run: Vec<char> = Vec::new();
    let mut ascii = String::new();

    for ch in text.chars() {
        if is_cjk(ch) {
            if !ascii.is_empty() {
                tokens.push(std::mem::take(&mut ascii));
            }
            run.push(ch);
        } else if ch.is_alphanumeric() {
            push_run(&mut run, &mut tokens);
            ascii.push(ch);
        } else {
            push_run(&mut run, &mut tokens);
            if !ascii.is_empty() {
                tokens.push(std::mem::take(&mut ascii));
            }
        }
    }
    push_run(&mut run, &mut tokens);
    if !ascii.is_empty() {
        tokens.push(ascii);
    }

    tokens.join(" ")
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO mem_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM mem_meta WHERE key=?1", params![key], |row| {
        row.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
}

// ── 写入 ─────────────────────────────────────────────────────────────────────

/// 双写原文层 + 倒排索引。返回 `true` 表示这是一条新内容（重复内容只保留一份）。
pub fn index_message(
    conn: &Connection,
    peer_id: &str,
    role: &str,
    content: &str,
) -> rusqlite::Result<bool> {
    index_message_at(conn, peer_id, role, content, None)
}

/// 与 [`index_message`] 相同，但可指定原始时间（回灌历史时用）。
pub fn index_message_at(
    conn: &Connection,
    peer_id: &str,
    role: &str,
    content: &str,
    created_at: Option<&str>,
) -> rusqlite::Result<bool> {
    let content = content.trim();
    // 单字符消息（"嗯"、"1"）不占检索位，避免把海灌成噪音；
    // 安全审查的拒绝模板更不该入海——它不是对话内容，召回后会让模型继续拒绝。
    if content.chars().count() < 2 || peer_id.trim().is_empty() || is_safety_refusal(content) {
        return Ok(false);
    }

    let stored: String = content.chars().take(MAX_INDEXED_CHARS).collect();
    let hash = hash_content(content);

    let inserted = conn.execute(
        "INSERT OR IGNORE INTO mem_events (peer_id, role, content, content_hash, created_at)
         VALUES (?1, ?2, ?3, ?4, COALESCE(?5, CURRENT_TIMESTAMP))",
        params![peer_id, role, stored, hash, created_at],
    )?;
    if inserted == 0 {
        return Ok(false);
    }

    let id = conn.last_insert_rowid();
    conn.execute(
        &format!("INSERT INTO {}(rowid, body) VALUES (?1, ?2)", FTS_TABLE),
        params![id, segment_text(&stored)],
    )?;
    Ok(true)
}

/// 稳定内容指纹（FNV-1a 64），用于跨重启去重。
pub fn hash_content(content: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in content.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:016x}", hash)
}

// ── 检索 ─────────────────────────────────────────────────────────────────────

/// 检索参数：被动注入与 `memory_search` 工具共用。
#[derive(Debug, Clone, Default)]
pub struct SeaQuerySpec {
    /// 检索文本（用户原话，或模型给的关键词）。
    pub text: String,
    /// 期望条数上限。
    pub limit: usize,
    /// 只看某个角色（`user` / `assistant`）。
    pub role: Option<String>,
    /// 只看最近 N 天。
    pub since_days: Option<i64>,
}

/// 按 query 召回该 peer 的原文片段，已按综合得分排序并做 MMR 去冗余。
pub fn search(
    conn: &Connection,
    peer_id: &str,
    query: &str,
    limit: usize,
) -> rusqlite::Result<Vec<SeaHit>> {
    search_spec(
        conn,
        peer_id,
        &SeaQuerySpec {
            text: query.to_string(),
            limit,
            role: None,
            since_days: None,
        },
    )
}

/// 带过滤条件的检索（工具调用入口）。
pub fn search_spec(
    conn: &Connection,
    peer_id: &str,
    spec: &SeaQuerySpec,
) -> rusqlite::Result<Vec<SeaHit>> {
    let limit = spec.limit.clamp(1, 50);
    // 先多取一些，MMR 去掉冗余后还能剩下接近 limit 条。
    let fetch = (limit * 3).min(60);
    let since = spec.since_days.map(|d| format!("-{} days", d.max(0)));
    let role = spec.role.as_deref();

    if let Some(match_expr) = build_fts_query(&spec.text) {
        if let Ok(hits) = search_fts(conn, peer_id, &match_expr, role, since.as_deref(), fetch) {
            if !hits.is_empty() {
                return Ok(mmr_diversify(rank(hits), limit, MMR_LAMBDA));
            }
        }
    }

    // 兜底：短查询 / 分词器不支持 / 零命中时按候选模式逐个 LIKE，先命中先用。
    for pattern in like_patterns(&spec.text) {
        let hits = search_like(conn, peer_id, &pattern, role, since.as_deref(), fetch)?;
        if !hits.is_empty() {
            return Ok(mmr_diversify(rank(hits), limit, MMR_LAMBDA));
        }
    }
    Ok(Vec::new())
}

fn search_fts(
    conn: &Connection,
    peer_id: &str,
    match_expr: &str,
    role: Option<&str>,
    since: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<SeaHit>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT e.id, e.role, e.content, e.created_at, e.hit_count
         FROM {fts}
         JOIN mem_events e ON e.id = {fts}.rowid
         WHERE {fts} MATCH ?1
           AND e.peer_id = ?2
           AND (?3 IS NULL OR e.role = ?3)
           AND (?4 IS NULL OR e.created_at >= datetime('now', ?4))
           AND {refusal}
         ORDER BY bm25({fts})
         LIMIT ?5",
        fts = FTS_TABLE,
        refusal = NOT_REFUSAL_SQL_E
    ))?;

    let rows = stmt.query_map(
        params![match_expr, peer_id, role, since, limit as i64],
        |row| {
            Ok(SeaHit {
                id: row.get(0)?,
                role: row.get(1)?,
                content: row.get(2)?,
                created_at: row.get(3)?,
                hit_count: row.get(4)?,
                score: 0.0,
                sim: None,
})
        },
    )?;

    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn search_like(
    conn: &Connection,
    peer_id: &str,
    pattern: &str,
    role: Option<&str>,
    since: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<SeaHit>> {
    let mut stmt = conn.prepare(
        &format!(
            "SELECT id, role, content, created_at, hit_count
         FROM mem_events
         WHERE peer_id=?1
           AND content LIKE ?2
           AND (?3 IS NULL OR role = ?3)
           AND (?4 IS NULL OR created_at >= datetime('now', ?4))
           AND {refusal}
         ORDER BY id DESC
         LIMIT ?5",
            refusal = NOT_REFUSAL_SQL
        ),
    )?;

    let rows = stmt.query_map(params![peer_id, pattern, role, since, limit as i64], |row| {
        Ok(SeaHit {
            id: row.get(0)?,
            role: row.get(1)?,
            content: row.get(2)?,
            created_at: row.get(3)?,
            hit_count: row.get(4)?,
            score: 0.0,
            sim: None,
})
    })?;

    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 按时间回看最近消息（`memory_timeline` 工具用），返回从早到晚。
pub fn timeline(
    conn: &Connection,
    peer_id: &str,
    days: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<SeaHit>> {
    let since = days.map(|d| format!("-{} days", d.max(0)));
    let limit = limit.clamp(1, 200);
    let mut stmt = conn.prepare(
        &format!(
            "SELECT id, role, content, created_at, hit_count
         FROM mem_events
         WHERE peer_id=?1
           AND (?2 IS NULL OR created_at >= datetime('now', ?2))
           AND {refusal}
         ORDER BY id DESC
         LIMIT ?3",
            refusal = NOT_REFUSAL_SQL
        ),
    )?;

    let mut hits: Vec<SeaHit> = stmt
        .query_map(params![peer_id, since, limit as i64], |row| {
            Ok(SeaHit {
                id: row.get(0)?,
                role: row.get(1)?,
                content: row.get(2)?,
                created_at: row.get(3)?,
                hit_count: row.get(4)?,
                score: 0.0,
                sim: None,
})
        })?
        .filter_map(|r| r.ok())
        .collect();

    hits.reverse();
    Ok(hits)
}

/// MMR 去冗余：λ·相关度 − (1−λ)·与已选结果的最大相似度。
///
/// 没有向量，用字符 trigram 的 Jaccard 相似度近似语义相似
/// （同一段内容被重复召回、或一问一答里高度重叠的片段都能被压掉）。
pub fn mmr_diversify(hits: Vec<SeaHit>, max: usize, lambda: f64) -> Vec<SeaHit> {
    if max == 0 || hits.is_empty() {
        return Vec::new();
    }

    let grams: Vec<std::collections::HashSet<String>> =
        hits.iter().map(|h| trigram_set(&h.content)).collect();
    let mut selected: Vec<usize> = Vec::with_capacity(max.min(hits.len()));
    let mut remaining: Vec<usize> = (0..hits.len()).collect();

    while selected.len() < max && !remaining.is_empty() {
        let mut best_pos = 0usize;
        let mut best_value = f64::NEG_INFINITY;
        for (pos, &idx) in remaining.iter().enumerate() {
            let redundancy = selected
                .iter()
                .map(|&chosen| jaccard(&grams[idx], &grams[chosen]))
                .fold(0.0f64, f64::max);
            let value = lambda * hits[idx].score - (1.0 - lambda) * redundancy;
            if value > best_value {
                best_value = value;
                best_pos = pos;
            }
        }
        selected.push(remaining.remove(best_pos));
    }

    selected.into_iter().map(|i| hits[i].clone()).collect()
}

fn trigram_set(text: &str) -> std::collections::HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut set = std::collections::HashSet::new();
    if chars.len() < 3 {
        if !chars.is_empty() {
            set.insert(chars.iter().collect::<String>());
        }
        return set;
    }
    for window in chars.windows(3) {
        set.insert(window.iter().collect::<String>());
    }
    set
}

fn jaccard(a: &std::collections::HashSet<String>, b: &std::collections::HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// 综合排序：相关度 60% + 时间新鲜度 25% + 历史命中率 15%。
///
/// 相关度取「字面名次」与「语义余弦」的较大值：任一条路径强命中就算相关，
/// 这样「毯子→毛毯」这种纯语义命中不会被字面名次拖死。
/// 名次归一化代替 bm25 绝对值（bm25 的量级随语料变化，不可比）。
fn rank(mut hits: Vec<SeaHit>) -> Vec<SeaHit> {
    let total = hits.len().max(1) as f64;
    for (idx, hit) in hits.iter_mut().enumerate() {
        let positional = 1.0 - (idx as f64 / total);
        let semantic = hit.sim.map(sim_to_relevance).unwrap_or(0.0);
        let relevance = positional.max(semantic);
        let recency = recency_decay(&hit.created_at);
        let usage = (((hit.hit_count + 1) as f64).ln() / 6.0).min(1.0);
        hit.score = 0.60 * relevance + 0.25 * recency + 0.15 * usage;
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits
}

fn recency_decay(created_at: &str) -> f64 {
    let Ok(ts) = chrono::NaiveDateTime::parse_from_str(created_at, "%Y-%m-%d %H:%M:%S") else {
        return 0.5;
    };
    let days = (chrono::Local::now().naive_local() - ts).num_days().max(0) as f64;
    (-days * std::f64::consts::LN_2 / RECENCY_HALF_LIFE_DAYS).exp()
}

/// 记录命中，用于后续「常用记忆优先 / 冷记忆降级」的遗忘策略。
pub fn mark_hits(conn: &Connection, ids: &[i64]) -> rusqlite::Result<()> {
    for id in ids {
        let _ = conn.execute(
            "UPDATE mem_events SET hit_count=hit_count+1, last_hit_at=CURRENT_TIMESTAMP WHERE id=?1",
            params![id],
        );
    }
    Ok(())
}

// ── 渲染 ─────────────────────────────────────────────────────────────────────

/// 把召回结果渲染成注进 system prompt 的文本块（总长受 `max_chars` 约束）。
/// 逐条原文渲染（保留给测试与未来的「纯原文」注入模式；
/// 现行注入走 [`render_recall`]，冷记忆会被降级成情景卡）。
#[allow(dead_code)]
pub fn render(hits: &[SeaHit], max_chars: usize) -> String {
    render_with(hits, max_chars, 220)
}

/// 与 [`render`] 相同，但可指定单条片段长度（工具回包用更长的片段）。
pub fn render_with(hits: &[SeaHit], max_chars: usize, snippet_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;

    for hit in hits {
        let snippet = normalize_snippet(&hit.content, snippet_chars);
        if snippet.is_empty() {
            continue;
        }
        let who = match hit.role.as_str() {
            "user" => "你",
            "assistant" => "我",
            other => other,
        };
        let line = format!(
            "[记忆][原文] {} · {}：{}",
            relative_time(&hit.created_at),
            who,
            snippet
        );
        let cost = line.chars().count() + 1;
        if used + cost > max_chars && !lines.is_empty() {
            break;
        }
        used += cost;
        lines.push(line);
    }

    lines.join("\n")
}

fn normalize_snippet(content: &str, max_chars: usize) -> String {
    let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        return flat.to_string();
    }
    let kept: String = flat.chars().take(max_chars).collect();
    format!("{}…", kept.trim_end())
}

fn relative_time(created_at: &str) -> String {
    let Ok(ts) = chrono::NaiveDateTime::parse_from_str(created_at, "%Y-%m-%d %H:%M:%S") else {
        return "旧记录".into();
    };
    let days = (chrono::Local::now().naive_local() - ts).num_days();
    match days {
        // 当天只写「今天」看不出先后，主动回忆里几条「今天」排在一起会误导模型
        d if d <= 0 => format!("今天 {}", ts.format("%H:%M")),
        1 => "昨天".into(),
        d if d < 14 => format!("{} 天前", d),
        d if d < 60 => format!("{} 周前", d / 7),
        d if d < 730 => format!("{} 个月前", (d / 30).max(1)),
        d => format!("{} 年前", d / 365),
    }
}

/// 时间线渲染：`MM-DD HH:MM 你/我：片段`，从早到晚。
pub fn render_timeline(hits: &[SeaHit], max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;

    for hit in hits {
        let snippet = normalize_snippet(&hit.content, 120);
        if snippet.is_empty() {
            continue;
        }
        let who = match hit.role.as_str() {
            "user" => "你",
            "assistant" => "我",
            other => other,
        };
        let stamp = chrono::NaiveDateTime::parse_from_str(&hit.created_at, "%Y-%m-%d %H:%M:%S")
            .map(|dt| dt.format("%m-%d %H:%M").to_string())
            .unwrap_or_else(|_| "??-?? ??:??".into());
        let line = format!("{} {}：{}", stamp, who, snippet);
        let cost = line.chars().count() + 1;
        if used + cost > max_chars && !lines.is_empty() {
            break;
        }
        used += cost;
        lines.push(line);
    }

    lines.join("\n")
}

// ── query 预处理 ─────────────────────────────────────────────────────────────

/// 把用户原话转成 FTS5 MATCH 表达式；返回 `None` 表示没有可用检索词（调用方走 LIKE）。
pub fn build_fts_query(query: &str) -> Option<String> {
    let segmented = segment_text(query);
    let mut terms: Vec<String> = Vec::new();

    for token in segmented.split_whitespace() {
        let chars: Vec<char> = token.chars().collect();
        // 单字太泛（「我」「的」），只留 2 字以上的词/双字。
        if chars.len() < 2 {
            continue;
        }
        // 超长英文串（base64 等）截断，避免夸张的查询词。
        let term: String = chars.iter().take(24).collect();
        if !terms.contains(&term) {
            terms.push(term);
        }
        if terms.len() >= MAX_TERMS {
            break;
        }
    }

    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .iter()
            .map(|t| format!("\"{}\"", t))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

fn tokenize(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// LIKE 兜底模式：取最长的 token（去掉通配符），长度不足 2 视为无效查询。
/// LIKE 兜底的候选模式，按优先级排列。
///
/// 单靠「最长 token」不够：用户/模型常常只给一个字（`拆`），或者给一个
/// 实际不存在的组合（`拆什么` 对不上原文的 `拆了`）。所以再补一档
/// 「查询里的第一个汉字」做近似前缀匹配——只在短查询（≤8 字）下启用，
/// 长句退化成搜「我」「的」这种高频字毫无意义。
fn like_patterns(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |raw: &str, out: &mut Vec<String>| {
        let cleaned: String = raw
            .chars()
            .filter(|c| *c != '%' && *c != '_')
            .take(40)
            .collect();
        if cleaned.is_empty() {
            return;
        }
        let pattern = format!("%{}%", cleaned);
        if !out.contains(&pattern) {
            out.push(pattern);
        }
    };

    if let Some(token) = tokenize(query)
        .into_iter()
        .max_by_key(|t| t.chars().count())
    {
        push(&token, &mut out);
    }
    if query.chars().count() <= 8 {
        if let Some(ch) = query.chars().find(|c| is_cjk(*c)) {
            push(&ch.to_string(), &mut out);
        }
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
        | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

// ── 历史回灌 ─────────────────────────────────────────────────────────────────

/// 从 `chat_history.db` 一次性回灌历史消息到原文层，可断点续传。
///
/// - 进度记录在 `mem_meta.backfill_until_id`，重复启动不会重复灌。
/// - 每批 500 条一个事务，批间 sleep 30ms，避免把 CPU 打满。
/// - 返回本次灌入的条数。
pub fn backfill_from_chat_history(
    sea: &Connection,
    chat_db_path: &str,
    limit: usize,
) -> rusqlite::Result<usize> {
    use rusqlite::OpenFlags;

    if !std::path::Path::new(chat_db_path).exists() {
        return Ok(0);
    }

    let src = Connection::open_with_flags(chat_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let since: i64 = get_meta(sea, "backfill_until_id")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut stmt = src.prepare(
        "SELECT id, peer_id, role, content, created_at FROM chat_history
         WHERE id > ?1 AND peer_id IS NOT NULL AND peer_id <> ''
         ORDER BY id ASC LIMIT ?2",
    )?;

    let rows: Vec<(i64, String, String, String, String)> = stmt
        .query_map(params![since, limit as i64], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();

    let mut imported = 0usize;
    let mut max_id = since;

    for chunk in rows.chunks(500) {
        let tx = sea.unchecked_transaction()?;
        for (id, peer_id, role, content, created_at) in chunk {
            // 跨平台别名：历史也落到主身份下。不归一化的话，每次增量同步
            // 都会把旧身份那部分记忆重新灌回来，迁移等于白做。
            let canonical = resolve_peer(&tx, peer_id);
            if index_message_at(&tx, &canonical, role, content, Some(created_at)).unwrap_or(false) {
                imported += 1;
            }
            max_id = max_id.max(*id);
        }
        tx.commit()?;
        std::thread::sleep(std::time::Duration::from_millis(30));
    }

    if max_id > since {
        set_meta(sea, "backfill_until_id", &max_id.to_string())?;
    }
    Ok(imported)
}

// ── 身份别名（跨平台同一人）────────────────────────────────────────────────
//
// 同一个人在 telegram / android / 微信各有各的 peer_id。记忆海按 peer 严格隔离，
// 于是「六月在 Telegram 说过的话」和「今天在手机上说的话」彼此看不见——
// 人格是同一个人，记忆却成了两份。
//
// 做法：把「别名 peer → 主身份 peer」的映射显式写下来（环境变量配置，
// 刻意不交给 LLM 判断：模型没有能力分清「用户换了个号」和「来了个陌生人」，
// 一旦认错就是把别人的记忆并进主人）。归一化发生在读写两侧：
// - 写入：新消息 / 回灌历史 / 抽取结果一律落到主身份下；
// - 读取：召回、快照、工具按主身份检索，别名身份自然读到全部记忆。
// 历史数据做一次性迁移（`merge_peer`），迁完别名下就没有行了，再跑是空操作。

/// 解析 `MEMORY_PEER_ALIASES`：`alias1=canonical1,alias2=canonical2`。
///
/// 逗号、分号、换行都认，空白忽略；格式不对的条目跳过——配置写错不该拖垮启动。
pub fn parse_aliases(raw: &str) -> Vec<(String, String)> {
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

/// 写入别名表并迁移历史数据。返回搬迁的原文条数。
pub fn sync_aliases(conn: &Connection, pairs: &[(String, String)]) -> rusqlite::Result<usize> {
    let mut moved = 0usize;
    for (alias, canonical) in pairs {
        conn.execute(
            "INSERT INTO mem_peer_aliases (alias, canonical) VALUES (?1, ?2)
             ON CONFLICT(alias) DO UPDATE SET canonical=excluded.canonical",
            params![alias, canonical],
        )?;
        moved += merge_peer(conn, alias, canonical).unwrap_or(0);
    }
    Ok(moved)
}

/// 把 `alias` 名下的记忆并到 `canonical` 名下，返回搬迁的原文条数。
///
/// - 原话：两边有同一句时以主身份那份为准（`UNIQUE(peer_id, content_hash)`），
///   别名那份连 FTS 行一起删掉，避免倒排表留孤儿。
/// - 事实：按 fact 文本去重，重的删别名那份。
/// - 实体/边：**累加**（提及次数和共现权重合并才有意义），时间取最早/最晚。
/// - 情景卡/线索：纯派生，直接清掉让后台按合并后的原文重建。
///
/// 幂等：别名下没行时几乎不花代价，可以每次启动都跑。
pub fn merge_peer(conn: &Connection, alias: &str, canonical: &str) -> rusqlite::Result<usize> {
    let (alias, canonical) = (alias.trim(), canonical.trim());
    if alias.is_empty() || canonical.is_empty() || alias == canonical {
        return Ok(0);
    }

    let tx = conn.unchecked_transaction()?;

    // 1) 原话：主身份已有的同内容行，别名那份删掉（含 FTS）
    let dup_ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM mem_events
             WHERE peer_id=?1 AND content_hash IN
                   (SELECT content_hash FROM mem_events WHERE peer_id=?2)",
        )?;
        let rows = stmt.query_map(params![alias, canonical], |r| r.get::<_, i64>(0))?;
        rows.filter_map(|r| r.ok()).collect()
    };
    for id in &dup_ids {
        tx.execute("DELETE FROM mem_events WHERE id=?1", params![id])?;
        tx.execute(
            &format!("DELETE FROM {} WHERE rowid=?1", FTS_TABLE),
            params![id],
        )?;
    }
    let moved = tx.execute(
        "UPDATE mem_events SET peer_id=?1 WHERE peer_id=?2",
        params![canonical, alias],
    )?;

    // 2) 事实（memories 表由 lib.rs 维护，这里只搬 peer_id）
    let dup_facts: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM memories
             WHERE peer_id=?1 AND fact IN (SELECT fact FROM memories WHERE peer_id=?2)",
        )?;
        let rows = stmt.query_map(params![alias, canonical], |r| r.get::<_, i64>(0))?;
        rows.filter_map(|r| r.ok()).collect()
    };
    for id in &dup_facts {
        tx.execute("DELETE FROM memories WHERE id=?1", params![id])?;
    }
    let facts_moved = tx
        .execute(
            "UPDATE memories SET peer_id=?1 WHERE peer_id=?2",
            params![canonical, alias],
        )
        .unwrap_or(0);

    // 3) 实体：提及次数累加，首末时间取包络
    let alias_entities: Vec<(String, String, i64, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT name, kind, mentions, first_at, last_at FROM mem_entities WHERE peer_id=?1",
        )?;
        let rows = stmt.query_map(params![alias], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.filter_map(|r| r.ok()).collect()
    };
    for (name, kind, mentions, first_at, last_at) in &alias_entities {
        tx.execute(
            "INSERT INTO mem_entities (peer_id, name, kind, mentions, first_at, last_at)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(peer_id, name) DO UPDATE SET
                 mentions = mentions + excluded.mentions,
                 first_at = MIN(first_at, excluded.first_at),
                 last_at  = MAX(last_at,  excluded.last_at)",
            params![canonical, name, kind, mentions, first_at, last_at],
        )?;
    }
    tx.execute("DELETE FROM mem_entities WHERE peer_id=?1", params![alias])?;

    // 4) 共现边：权重累加
    let alias_edges: Vec<(String, String, i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT a, b, weight, last_at FROM mem_entity_edges WHERE peer_id=?1",
        )?;
        let rows = stmt.query_map(params![alias], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.filter_map(|r| r.ok()).collect()
    };
    for (a, b, weight, last_at) in &alias_edges {
        tx.execute(
            "INSERT INTO mem_entity_edges (peer_id, a, b, weight, last_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(peer_id, a, b) DO UPDATE SET
                 weight = weight + excluded.weight,
                 last_at = MAX(last_at, excluded.last_at)",
            params![canonical, a, b, weight, last_at],
        )?;
    }
    tx.execute("DELETE FROM mem_entity_edges WHERE peer_id=?1", params![alias])?;

    // 5) 派生数据：有搬迁就清掉两侧的卡/线索，后台会按合并后的原文重建
    if moved > 0 || facts_moved > 0 {
        for peer in [canonical, alias] {
            tx.execute("DELETE FROM mem_thread_scenes WHERE peer_id=?1", params![peer])?;
            tx.execute("DELETE FROM mem_threads WHERE peer_id=?1", params![peer])?;
            tx.execute("DELETE FROM mem_scenes WHERE peer_id=?1", params![peer])?;
            tx.execute("DELETE FROM mem_meta WHERE key=?1", params![format!("scene_sig:{}", peer)])?;
            tx.execute("DELETE FROM mem_meta WHERE key=?1", params![format!("thread_sig:{}", peer)])?;
        }
    }

    tx.commit()?;
    Ok(moved)
}

/// peer 归一化：别名 → 主身份。最多跟 4 跳（防配置成环）。
pub fn resolve_peer(conn: &Connection, peer_id: &str) -> String {
    let mut cur = peer_id.trim().to_string();
    for _ in 0..4 {
        let next: Option<String> = conn
            .query_row(
                "SELECT canonical FROM mem_peer_aliases WHERE alias=?1",
                params![cur],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        match next {
            Some(n) if !n.trim().is_empty() && n != cur => cur = n.trim().to_string(),
            _ => break,
        }
    }
    cur
}

// ── 向量层（语义召回）───────────────────────────────────────────────────────
//
// 字面匹配的死角是近义表达：「毯子」搜不到「毛毯」，「拆机」搜不到「拆开」。
// 这里用外部小模型（默认本地 bge-small-zh-v1.5，512 维）+ 暴力余弦补上这条路：
// 语料是个人对话（万级），全量扫描比建 ANN 索引更简单也更快，还不引入新依赖。
//
// 三个原则：
// 1. 向量层永远是**可选增强**：服务没起 / 超时 / 报错，一律退回纯字面召回，不影响对话。
// 2. 补算是后台线程干的活，绝不阻塞消息进海。
// 3. query 向量在拿锁之前算好，避免持锁期间做 HTTP。

/// 向量服务地址与超时。
#[derive(Debug, Clone)]
pub struct EmbedConfig {
    pub url: String,
    pub timeout_ms: u64,
}

/// 语义命中的最低余弦。
///
/// 实测 bge-small-zh 对中文短句整体偏高（无关内容也有 0.4 左右），
/// 0.45 会把「我不忙」判成和「我不太舒服」很像；配合下面的长度门槛一起收紧到 0.55。
const SEMANTIC_MIN_SIM: f32 = 0.55;
/// 进向量层的最短原文（字符数）。
///
/// 几个字的短句（「我不忙」「嗯嗯」）语义向量几乎同向，余弦虚高且没有信息量，
/// 这类内容本来字面 LIKE 就能命中，不必占用向量表。
const MIN_EMBED_CHARS: i64 = 8;
/// 余弦到「相关度」的映射区间（bge 中文：无关 ~0.37，同义 ~0.7，近重复 ~0.9）。
const SIM_FLOOR: f32 = 0.40;
const SIM_CEIL: f32 = 0.92;

fn sim_to_relevance(sim: f32) -> f64 {
    (((sim - SIM_FLOOR) / (SIM_CEIL - SIM_FLOOR)).clamp(0.0, 1.0)) as f64
}

/// 复用一个 Agent（内部就是 std::net 连接池），每次请求单独设超时。
///
/// 注意这里**不能用 `reqwest::blocking`**：它内部持有 tokio runtime，
/// 在 actix 线程（async 上下文）里被 drop 时会 panic：
/// `Cannot drop a runtime in a context where blocking is not allowed`。
/// ureq 是纯 std::net 实现，没有 runtime，任何线程都能安全调用。
static EMBED_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();

fn embed_agent() -> &'static ureq::Agent {
    EMBED_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_millis(300))
            // 本地服务不该走系统代理（HTTP_PROXY 会把 127.0.0.1 也代理掉）
            .try_proxy_from_env(false)
            .build()
    })
}

/// 调外部服务算向量（OpenAI 兼容 `/v1/embeddings`）。
///
/// 返回值已由服务端归一化，直接点积即余弦。
pub fn embed_texts(cfg: &EmbedConfig, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("{}/v1/embeddings", cfg.url.trim_end_matches('/'));
    let body = serde_json::json!({ "input": texts });

    let resp = embed_agent()
        .post(&url)
        .timeout(std::time::Duration::from_millis(cfg.timeout_ms.max(200)))
        .send_json(&body)
        .map_err(|e| format!("embed request failed: {e}"))?;

    let payload: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("embed decode: {e}"))?;
    let data = payload["data"]
        .as_array()
        .ok_or_else(|| "embed response missing data".to_string())?;

    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let arr = item["embedding"]
            .as_array()
            .ok_or_else(|| "embed item missing embedding".to_string())?;
        let vec: Vec<f32> = arr.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect();
        out.push(vec);
    }
    Ok(out)
}

/// 还没算向量的原文（新的优先）。
pub fn pending_vectors(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.content FROM mem_events e
         LEFT JOIN mem_vectors v ON v.event_id = e.id
         WHERE v.event_id IS NULL
           AND length(trim(e.content)) >= ?2
         ORDER BY e.id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit.max(1) as i64, MIN_EMBED_CHARS], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 写入向量（幂等覆盖）。
pub fn save_vectors(conn: &Connection, items: &[(i64, Vec<f32>)]) -> rusqlite::Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut saved = 0usize;
    for (event_id, vec) in items {
        if vec.is_empty() {
            continue;
        }
        let bytes = f32_blob(vec);
        saved += tx.execute(
            "INSERT OR REPLACE INTO mem_vectors (event_id, dim, vec) VALUES (?1, ?2, ?3)",
            params![event_id, vec.len() as i64, bytes],
        )?;
    }
    tx.commit()?;
    Ok(saved)
}

fn f32_blob(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for v in vec {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn blob_f32(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

pub fn vector_count(conn: &Connection) -> usize {
    conn.query_row("SELECT count(*) FROM mem_vectors", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0) as usize
}

/// 按 query 向量召回该 peer 的原文（全量余弦，取 top-N）。
pub fn search_semantic(
    conn: &Connection,
    peer_id: &str,
    query_vec: &[f32],
    role: Option<&str>,
    since: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<SeaHit>> {
    if query_vec.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        &format!(
            "SELECT e.id, e.role, e.content, e.created_at, e.hit_count, v.vec
         FROM mem_vectors v
         JOIN mem_events e ON e.id = v.event_id
         WHERE e.peer_id = ?1
           AND length(trim(e.content)) >= ?4
           AND (?2 IS NULL OR e.role = ?2)
           AND (?3 IS NULL OR e.created_at >= datetime('now', ?3))
           AND {refusal}",
            refusal = NOT_REFUSAL_SQL_E
        ),
    )?;

    let mut scored: Vec<(f32, SeaHit)> = Vec::new();
    let rows = stmt.query_map(params![peer_id, role, since, MIN_EMBED_CHARS], |row| {
        let blob: Vec<u8> = row.get(5)?;
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            blob,
        ))
    })?;

    for row in rows.filter_map(|r| r.ok()) {
        let (id, role, content, created_at, hit_count, blob) = row;
        let vec = blob_f32(&blob);
        let sim = cosine(query_vec, &vec);
        if sim < SEMANTIC_MIN_SIM {
            continue;
        }
        scored.push((
            sim,
            SeaHit {
                id,
                role,
                content,
                created_at,
                hit_count,
                score: 0.0,
                sim: Some(sim),
            },
        ));
    }

    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit.max(1));
    Ok(scored.into_iter().map(|(_, hit)| hit).collect())
}

/// 混合召回：字面命中为主，语义命中只在「字面不够用」时补位。
///
/// 为什么不是简单并集：实测 bge-small-zh 对口语短句区分度有限
/// （「我不太舒服」→「我不卡」能有 0.65），并集会让这类噪声挤掉真正相关的原文。
/// 所以语义只在字面命中数不足 `limit` 时补进来，且相似度打 0.92 折，
/// 保证它永远排在字面强命中之后——是补位，不是抢位。
///
/// `query_vec` 为 `None` 时等价于纯字面召回（向量层不可用时的降级路径）。
pub fn search_hybrid(
    conn: &Connection,
    peer_id: &str,
    spec: &SeaQuerySpec,
    query_vec: Option<&[f32]>,
    limit: usize,
    allow_entity_hop: bool,
) -> rusqlite::Result<Vec<SeaHit>> {
    let limit = limit.clamp(1, 50);
    let fetch = (limit * 4).min(60);

    // 先多取一些字面命中，留给融合与去冗余
    let mut wide = spec.clone();
    wide.limit = fetch;
    let lexical = search_spec(conn, peer_id, &wide)?;

    let mut merged = lexical;
    if let Some(qv) = query_vec {
        // 字面已经够用就不引入语义噪声
        if merged.len() < limit {
            if let Ok(semantic) = search_semantic(
                conn,
                peer_id,
                qv,
                spec.role.as_deref(),
                spec.since_days
                    .map(|d| format!("-{} days", d.max(0)))
                    .as_deref(),
                fetch,
            ) {
                for mut cand in semantic {
                    if let Some(existing) = merged.iter_mut().find(|h| h.id == cand.id) {
                        // 两条路都命中：留语义分让 rank 取较大值（此时已有字面名次兜底）
                        existing.sim = cand.sim;
                        continue;
                    }
                    cand.sim = cand.sim.map(|s| s * 0.92);
                    merged.push(cand);
                }
            }
        }
    }

    // 第三顺位：实体一跳。字面、语义都没给够时，顺着 query 里的实体
    // 找它常一起出现的东西再检索一轮——补的是「他说那家店不错」这种指代省略的场景。
    if allow_entity_hop && merged.len() < limit {
        if let Ok(terms) = entity_expansions(conn, peer_id, &spec.text, 3) {
            for term in terms {
                if merged.len() >= fetch {
                    break;
                }
                let mut sub = spec.clone();
                sub.text = term;
                sub.limit = limit;
                for mut hit in search_spec(conn, peer_id, &sub).unwrap_or_default() {
                    if merged.iter().any(|m| m.id == hit.id) {
                        continue;
                    }
                    hit.sim = None;
                    merged.push(hit);
                }
            }
        }
    }

    Ok(mmr_diversify(rank(merged), limit, MMR_LAMBDA))
}

// ── 情景卡（mem_scenes）──────────────────────────────────────────────────────
//
// 原文层是无界的，但「无限上下文」不能靠无限注入原文：老记忆该压缩成一张卡。
// 卡片 = 一段时间内连续对话的话题 + 几句代表原话，
// 召回时若命中超过 `scene_older_days` 天的原文，就用它所属的卡替代逐条原文，
// `memory_timeline` 也先给卡再给明细。
//
// 切分规则故意做得笨而稳：按时间间隔聚类（默认 45 分钟不聊就换场景），
// 不依赖 LLM，因此后台线程跑得起、也不需要额外成本。

/// 一张情景卡。
///
/// 部分字段（关键词、起止 event id）暂未参与渲染，留给后续「按卡检索 / 按卡回溯」用。
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Scene {
    pub id: i64,
    pub title: String,
    pub summary: String,
    pub keywords: String,
    pub start_at: String,
    pub end_at: String,
    pub start_event_id: i64,
    pub end_event_id: i64,
    pub event_count: i64,
}

/// 关键词候选里要剔除的高频虚词（bigram 只要沾上一个就丢）。
const SCENE_STOP_CHARS: &[char] = &[
    '我', '你', '他', '她', '它', '的', '了', '是', '在', '也', '就', '不', '有', '和', '吗',
    '吧', '啊', '呀', '呢', '这', '那', '嗯', '哦', '着', '们', '很', '都', '要', '会', '说',
    '个', '么', '什', '怎', '现', '还', '给', '被', '把', '对', '上', '下', '来', '去', '过',
];

fn parse_ts(raw: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").ok()
}

/// 系统注入的控制文本（跳蛋参数、定时提醒等），不是「聊过的内容」，
/// 拿来当话题/摘要会把卡片弄成噪音。
pub fn is_control_text(text: &str) -> bool {
    let t = text.trim_start();
    // `[系统]` / `[系统·自主主动]` / `[系统·定时提醒]` 都是宿主注入的临时指令，
    // 不是用户真说的话。它们既不该建卡，也不该当成检索 query。
    t.starts_with("[系统")
        || t.starts_with("[SCHEDULE:")
        || t.starts_with("[主动]")
}

/// 不能当话题的占位文本：图片/语音提示、纯占位符。
fn is_placeholder(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("（对方") || t.starts_with('【')
        || t.starts_with("[图片]")
        || t.starts_with("[语音]")
        || t.starts_with("[视频]")
        || is_control_text(t)
}

/// 够不够「说得像正事」：至少 6 个字，且不是占位/控制文本。
fn is_topic_worthy(role: &str, text: &str) -> bool {
    role == "user" && !is_placeholder(text) && text.trim().chars().count() >= 6
}

fn stamp_md_hm(raw: &str) -> String {
    parse_ts(raw)
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "??-?? ??:??".into())
}

/// `11-12 20:14→21:40` / 跨天时 `11-12 23:10→11-13 01:20`。
fn span_label(start: &str, end: &str) -> String {
    let (Some(a), Some(b)) = (parse_ts(start), parse_ts(end)) else {
        return stamp_md_hm(start);
    };
    if a.date() == b.date() {
        format!("{}→{}", a.format("%m-%d %H:%M"), b.format("%H:%M"))
    } else {
        format!("{}→{}", a.format("%m-%d %H:%M"), b.format("%m-%d %H:%M"))
    }
}

/// 从一段文本里挑 top-N 高频 bigram 当关键词（只是给卡片做个标签，不进索引）。
fn top_bigrams(text: &str, top: usize) -> Vec<String> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for token in segment_text(text).split_whitespace() {
        let chars: Vec<char> = token.chars().collect();
        if chars.len() != 2 {
            continue;
        }
        if chars.iter().any(|c| SCENE_STOP_CHARS.contains(c)) || !chars.iter().all(|c| is_cjk(*c)) {
            continue;
        }
        *counts.entry(token.to_string()).or_insert(0) += 1;
    }
    let mut items: Vec<(String, usize)> = counts.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items.into_iter().take(top).map(|(k, _)| k).collect()
}

fn flat_line(raw: &str) -> String {
    // 宿主会把视觉/系统标记塞进原文（`【你通过摄像头看到的画面…】`）。
    // 那不是「聊过的内容」，混进话题和摘要会让卡片变成噪音，整段剥掉。
    let mut kept = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '【' => depth += 1,
            '】' => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ => kept.push(ch),
        }
    }
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 卡片摘要：挑几句「用户说的、够具体」的原话，去重后拼起来。
fn scene_summary(events: &[(i64, String, String, String)], max_lines: usize) -> String {
    let mut picked: Vec<String> = Vec::new();
    let mut picked_grams: Vec<std::collections::HashSet<String>> = Vec::new();

    let mut candidates: Vec<&(i64, String, String, String)> = events
        .iter()
        .filter(|e| e.1 == "user" && !is_placeholder(&e.2))
        .collect();
    if candidates.is_empty() {
        candidates = events.iter().filter(|e| !is_placeholder(&e.2)).collect();
    }

    for ev in candidates {
        let text = flat_line(&ev.2);
        let len = text.chars().count();
        if len < 6 {
            continue;
        }
        let snippet: String = if len > 70 {
            format!("{}…", text.chars().take(70).collect::<String>().trim_end())
        } else {
            text
        };
        let grams = trigram_set(&snippet);
        // 和自己已经挑过的太像就跳过（一句「嗯」后面跟十个「嗯」的情况）
        if picked_grams.iter().any(|g| jaccard(g, &grams) > 0.55) {
            continue;
        }
        picked.push(snippet);
        picked_grams.push(grams);
        if picked.len() >= max_lines {
            break;
        }
    }

    picked.join(" ｜ ")
}

fn row_to_scene(row: &rusqlite::Row<'_>) -> rusqlite::Result<Scene> {
    Ok(Scene {
        id: row.get(0)?,
        title: row.get(1)?,
        summary: row.get(2)?,
        keywords: row.get(3)?,
        start_at: row.get(4)?,
        end_at: row.get(5)?,
        start_event_id: row.get(6)?,
        end_event_id: row.get(7)?,
        event_count: row.get(8)?,
    })
}

const SCENE_COLUMNS: &str = "id, title, summary, keywords, start_at, end_at, start_event_id, end_event_id, event_count";

/// 给某个 peer 重建情景卡。
///
/// 卡片是纯派生数据，所以只在「原文有变化」时整段重算：按 `created_at` 聚类，
/// 边界永远和数据一致，不会因为半路插进来一条旧消息就裂出两张半截卡
/// （`mem_events.id` 只是写入顺序，回灌历史时会出现 id 早于时间的情况）。
/// 尾部「还在聊」的簇先不封口，等它沉下来（超过 gap 分钟没新消息）再建卡。
///
/// 返回本次建出的卡片数（0 = 没变化，没动）。
pub fn build_scenes(
    conn: &Connection,
    peer_id: &str,
    gap_minutes: i64,
    max_events: usize,
) -> rusqlite::Result<usize> {
    let gap = gap_minutes.max(5);
    let per_scene = max_events.clamp(10, 500);

    let (count, max_id): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM mem_events WHERE peer_id=?1",
        params![peer_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // 指纹带算法版本：改了建卡逻辑（比如关键词的取词范围）就要让旧卡重算一次，
    // 否则「原文没变」会一直挡住新算法生效。
    // v3：建卡时跳过安全审查的拒绝模板（旧卡可能把它烤进摘要，必须重算一次）。
    let sig = format!("v3:{}-{}", count, max_id);
    let sig_key = format!("scene_sig:{}", peer_id);
    if get_meta(conn, &sig_key).as_deref() == Some(sig.as_str()) {
        return Ok(0);
    }
    let rows: Vec<(i64, String, String, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, role, content, created_at FROM mem_events
             WHERE peer_id=?1 AND content NOT LIKE '[系统]%'
               AND {refusal}
             ORDER BY created_at ASC, id ASC",
            refusal = NOT_REFUSAL_SQL
        ))?;
        let iter = stmt.query_map(params![peer_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        iter.filter_map(|r| r.ok()).collect()
    };

    if rows.is_empty() {
        conn.execute("DELETE FROM mem_scenes WHERE peer_id=?1", params![peer_id])?;
        set_meta(conn, &sig_key, &sig)?;
        return Ok(0);
    }

    let mut clusters: Vec<Vec<(i64, String, String, String)>> = Vec::new();
    let mut cur: Vec<(i64, String, String, String)> = Vec::new();
    let mut last_ts: Option<chrono::NaiveDateTime> = None;

    for row in rows {
        let ts = parse_ts(&row.3);
        let split = match (last_ts, ts) {
            (Some(prev), Some(t)) => (t - prev).num_minutes() > gap || cur.len() >= per_scene,
            _ => cur.len() >= per_scene,
        };
        if split && !cur.is_empty() {
            clusters.push(std::mem::take(&mut cur));
        }
        if ts.is_some() {
            last_ts = ts;
        }
        cur.push(row);
    }

    // 尾簇：还在聊就先不封口，等它沉下来再建卡。
    if !cur.is_empty() {
        let still_open = last_ts
            .map(|t| (chrono::Local::now().naive_local() - t).num_minutes() < gap)
            .unwrap_or(false);
        if !still_open {
            clusters.push(cur);
        }
    }

    // 全量重建：先清旧卡，避免边界移动后留下重复的半截卡。
    conn.execute("DELETE FROM mem_scenes WHERE peer_id=?1", params![peer_id])?;

    let mut built = 0usize;
    for cluster in &clusters {
        // 纯寒暄 / 只有系统消息 / 孤零零一句的一段，不值得占一张卡。
        let said_something = cluster.iter().any(|e| is_topic_worthy(&e.1, &e.2));
        let had_exchange = cluster.len() >= 3
            || (cluster.len() >= 2
                && cluster.iter().any(|e| e.1 == "user")
                && cluster.iter().any(|e| e.1 == "assistant"));
        if !(said_something && had_exchange) {
            continue;
        }

        let (first, last) = (&cluster[0], &cluster[cluster.len() - 1]);
        let start_at = first.3.clone();
        let end_at = last.3.clone();

        // 话题取首条「说得像正事」的用户消息（人一般开局就说事），
        // 退而求其次取首条非控制文本，再不行才用第一条。
        let topic_src = cluster
            .iter()
            .find(|e| is_topic_worthy(&e.1, &e.2))
            .or_else(|| cluster.iter().find(|e| !is_placeholder(&e.2)))
            .map(|e| e.2.clone())
            .unwrap_or_else(|| first.2.clone());
        let topic = flat_line(&topic_src);
        let topic: String = if topic.chars().count() > 16 {
            format!("{}…", topic.chars().take(16).collect::<String>().trim_end())
        } else {
            topic
        };

        // 关键词从「过滤后的对话内容」里取：占位文本（[图片]/[语音] 等）和
        // 视觉注入段不参与，否则「图片」「语音」这种词会成为卡的关键词，
        // 后续按关键词聚线索时把不相关的卡串到一起。
        let joined: String = cluster
            .iter()
            .filter(|e| !is_placeholder(&e.2))
            .map(|e| flat_line(&e.2))
            .collect::<Vec<_>>()
            .join(" ");
        let keywords = top_bigrams(&joined, 6).join("/");
        let summary = scene_summary(cluster, 3);
        let title = format!("{} · {}", span_label(&start_at, &end_at), topic);

        built += conn.execute(
            "INSERT OR IGNORE INTO mem_scenes
             (peer_id, title, summary, keywords, start_event_id, end_event_id, start_at, end_at, event_count)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                peer_id,
                title,
                summary,
                keywords,
                first.0,
                last.0,
                start_at,
                end_at,
                cluster.len() as i64
            ],
        )?;
    }

    set_meta(conn, &sig_key, &sig)?;
    Ok(built)
}

/// 给所有有原文的 peer 增量建卡（后台同步线程调用）。
pub fn build_all_scenes(
    conn: &Connection,
    gap_minutes: i64,
    max_events: usize,
) -> rusqlite::Result<usize> {
    let peers: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT peer_id FROM mem_events")?;
        let iter = stmt.query_map([], |row| row.get(0))?;
        iter.filter_map(|r| r.ok()).collect()
    };

    let mut total = 0usize;
    for peer in peers {
        total += build_scenes(conn, &peer, gap_minutes, max_events).unwrap_or(0);
    }
    Ok(total)
}

/// 某条原文落在哪张卡里。
pub fn scene_for_event(conn: &Connection, peer_id: &str, event_id: i64) -> Option<Scene> {
    conn.query_row(
        &format!(
            "SELECT {} FROM mem_scenes
             WHERE peer_id=?1 AND start_event_id<=?2 AND end_event_id>=?2
             ORDER BY id DESC LIMIT 1",
            SCENE_COLUMNS
        ),
        params![peer_id, event_id],
        row_to_scene,
    )
    .optional()
    .ok()
    .flatten()
}

/// 时间回看用：最近 N 天的卡片，从早到晚。
pub fn scenes_since(
    conn: &Connection,
    peer_id: &str,
    days: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Scene>> {
    let since = days.map(|d| format!("-{} days", d.max(0)));
    let limit = limit.clamp(1, 100);
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM mem_scenes
         WHERE peer_id=?1 AND (?2 IS NULL OR end_at >= datetime('now', ?2))
         ORDER BY start_event_id DESC LIMIT ?3",
        SCENE_COLUMNS
    ))?;
    let mut scenes: Vec<Scene> = stmt
        .query_map(params![peer_id, since, limit as i64], row_to_scene)?
        .filter_map(|r| r.ok())
        .collect();
    scenes.reverse();
    Ok(scenes)
}

/// 卡片渲染：`[记忆][情景] 11-12 20:14→21:40（37 条）话题：摘要`。
pub fn render_scenes(scenes: &[Scene], max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    for scene in scenes {
        let body = if scene.summary.trim().is_empty() {
            scene.title.clone()
        } else {
            format!("{}：{}", scene.title, scene.summary)
        };
        let line = format!("[记忆][情景] {}", body);
        let cost = line.chars().count() + 1;
        if used + cost > max_chars && !lines.is_empty() {
            break;
        }
        used += cost;
        lines.push(line);
    }
    lines.join("\n")
}

fn age_days(created_at: &str) -> i64 {
    parse_ts(created_at)
        .map(|t| (chrono::Local::now().naive_local() - t).num_days())
        .unwrap_or(i64::MAX / 4)
}

/// 冷热分层的召回渲染：超过 `scene_older_days` 天的命中，用它所属情景卡替代逐条原文；
/// 同一张卡只出现一次，省下的预算留给近期原文。
pub fn render_recall(
    conn: &Connection,
    peer_id: &str,
    hits: &[SeaHit],
    max_chars: usize,
    snippet_chars: usize,
    scene_older_days: i64,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut used_scenes: Vec<i64> = Vec::new();

    for hit in hits {
        let cold = age_days(&hit.created_at) >= scene_older_days;
        let (label, body) = if cold {
            match scene_for_event(conn, peer_id, hit.id) {
                Some(scene) if !used_scenes.contains(&scene.id) => {
                    used_scenes.push(scene.id);
                    let body = if scene.summary.trim().is_empty() {
                        scene.title.clone()
                    } else {
                        format!("{}：{}", scene.title, scene.summary)
                    };
                    ("情景", body)
                }
                Some(_) => continue, // 这张卡已经出现过了
                None => {
                    let snippet = normalize_snippet(&hit.content, snippet_chars);
                    if snippet.is_empty() {
                        continue;
                    }
                    ("原文", format!("{}：{}", who_label(&hit.role), snippet))
                }
            }
        } else {
            let snippet = normalize_snippet(&hit.content, snippet_chars);
            if snippet.is_empty() {
                continue;
            }
            (
                "原文",
                format!(
                    "{} · {}：{}",
                    relative_time(&hit.created_at),
                    who_label(&hit.role),
                    snippet
                ),
            )
        };

        let line = format!("[记忆][{}] {}", label, body);
        let cost = line.chars().count() + 1;
        if used + cost > max_chars && !lines.is_empty() {
            break;
        }
        used += cost;
        lines.push(line);
    }

    lines.join("\n")
}

// ── 实体层（mem_entities / mem_entity_edges）────────────────────────────────
//
// 只解决一个具体问题：原文里的指代常被省略（「他说那家店不错」「她后来没去」），
// 字面检索永远够不着；实体边能把「小美」和「星巴克」连起来，
// 于是问「小美说的那家店」时能顺着边把只提到「星巴克」的原文捞回来。
//
// 抽取交给 LLM，和事实抽取合并成一次调用——不用正则猜中文专名：
// 规则版召回率低、噪声高，抽出来一半是垃圾，不如不做。
// 边只记共现，不推断关系（「一起被提到」是事实，「是什么关系」得让模型自己判）。

#[derive(Debug, Clone)]
pub struct Entity {
    pub name: String,
    pub kind: String,
    /// 被提到的次数。排序已经在 SQL 里做完了，渲染时不展示，
    /// 留着是为了排查「这个词为什么排第一」时有据可查。
    #[allow(dead_code)]
    pub mentions: i64,
}

/// 写入一批实体，并给同一批里出现的实体两两建边。返回写入条数。
pub fn upsert_entities(
    conn: &Connection,
    peer_id: &str,
    items: &[(String, String)],
) -> rusqlite::Result<usize> {
    let mut names: Vec<String> = Vec::new();
    let mut written = 0usize;

    for (name, kind) in items {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 24 {
            continue;
        }
        let kind = {
            let k = kind.trim();
            if k.is_empty() {
                "other"
            } else {
                k
            }
        };
        conn.execute(
            "INSERT INTO mem_entities (peer_id, name, kind, mentions)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(peer_id, name) DO UPDATE SET
                 mentions = mentions + 1,
                 last_at = CURRENT_TIMESTAMP",
            params![peer_id, name, kind],
        )?;
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
        written += 1;
    }

    // 无向边存两份：查询只走 (peer_id, a) 索引，省一次 OR。
    for i in 0..names.len() {
        for j in 0..names.len() {
            if i == j {
                continue;
            }
            conn.execute(
                "INSERT INTO mem_entity_edges (peer_id, a, b, weight)
                 VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT(peer_id, a, b) DO UPDATE SET
                     weight = weight + 1,
                     last_at = CURRENT_TIMESTAMP",
                params![peer_id, names[i], names[j]],
            )?;
        }
    }

    Ok(written)
}

/// query 里出现了哪些已知实体（长名优先，避免「小明」先于「小明的妈妈」命中）。
pub fn match_entities(
    conn: &Connection,
    peer_id: &str,
    query: &str,
) -> rusqlite::Result<Vec<String>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT name FROM mem_entities WHERE peer_id=?1")?;
    let mut hits: Vec<String> = stmt
        .query_map(params![peer_id], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .filter(|n| n.chars().count() >= 2 && q.contains(n.as_str()))
        .collect();
    hits.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
    Ok(hits)
}

/// 与给定实体一跳关联的实体（按共现权重降序）。
pub fn related_entities(
    conn: &Connection,
    peer_id: &str,
    names: &[String],
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT b, SUM(weight) AS w FROM mem_entity_edges
         WHERE peer_id=?1 AND a=?2 AND b<>?2
         GROUP BY b ORDER BY w DESC LIMIT ?3",
    )?;

    let mut out: Vec<(String, i64)> = Vec::new();
    for name in names {
        let rows = stmt.query_map(params![peer_id, name, limit.max(1) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for (b, w) in rows.flatten() {
            match out.iter_mut().find(|(n, _)| *n == b) {
                Some(slot) => slot.1 += w,
                None => out.push((b, w)),
            }
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out.truncate(limit);
    Ok(out)
}

/// 实体扩写：query 里的实体 → 它常一起出现的其他实体名。
///
/// 返回「可以再检索一轮的补充词」而不是原文：这样不用维护「原文↔实体」倒排，
/// 按词再检索一次等价，还顺便让字面/语义两路都能用上。
pub fn entity_expansions(
    conn: &Connection,
    peer_id: &str,
    query: &str,
    max_terms: usize,
) -> rusqlite::Result<Vec<String>> {
    let matched = match_entities(conn, peer_id, query)?;
    if matched.is_empty() {
        return Ok(Vec::new());
    }
    let related = related_entities(conn, peer_id, &matched, max_terms)?;
    Ok(related
        .into_iter()
        .filter(|(n, _)| !matched.iter().any(|m| m == n))
        .map(|(n, _)| n)
        .take(max_terms)
        .collect())
}

/// 最近最常提到的实体（主动回忆用：开口前知道「最近聊的是谁/什么」）。
pub fn top_entities(
    conn: &Connection,
    peer_id: &str,
    recent_days: i64,
    limit: usize,
) -> rusqlite::Result<Vec<Entity>> {
    let mut stmt = conn.prepare(
        "SELECT name, kind, mentions FROM mem_entities
         WHERE peer_id=?1 AND last_at >= datetime('now', ?2)
         ORDER BY mentions DESC, last_at DESC LIMIT ?3",
    )?;
    let since = format!("-{} days", recent_days.max(1));
    let rows = stmt.query_map(params![peer_id, since, limit.clamp(1, 30) as i64], |r| {
        Ok(Entity {
            name: r.get(0)?,
            kind: r.get(1)?,
            mentions: r.get(2)?,
        })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 实体速览一行：`[记忆][常提到] 小美（人）、星巴克（地点）`。
pub fn render_entities(items: &[Entity]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = items
        .iter()
        .map(|e| {
            let kind = match e.kind.as_str() {
                "person" | "人" => "人",
                "place" | "地点" => "地点",
                "thing" | "物" => "物",
                "org" | "组织" => "组织",
                "work" | "作品" => "作品",
                _ => "",
            };
            if kind.is_empty() {
                e.name.clone()
            } else {
                format!("{}（{}）", e.name, kind)
            }
        })
        .collect();
    format!("[记忆][常提到] {}", parts.join("、"))
}

// ── 主题线索（mem_threads）──────────────────────────────────────────────────
//
// 情景卡按时间切，同一件事隔几天再聊就散在多张卡里——
// 「雅思」周一问了一次、周四出分、周日又聊到，三张卡各自完整，
// 但「它们其实是一条线」这件事没人记下来。主题线索干的就是这个：
// 把共享显著词（卡关键词 / 卡里提到的实体）的卡用并查集串起来，
// 跨天的碎片并成一条线索。
//
// 和情景卡一样是纯派生数据：指纹（卡数量 + 最大 id）不变就跳过，变了全量重算。
// 不用 LLM、不用向量——卡的 keywords 已经是显著 bigram，实体表已经有人名地名，
// 共享一个词就连一条边，连通分量就是线索。笨，但可解释、可复算、跑得起。

/// 一条主题线索。
///
/// `event_count` 目前不参与渲染（线索按「聊起几次」而不是按条数展示），
/// 留着是为了排查「这条线为什么这么大」和后续按规模排序。
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Thread {
    pub id: i64,
    pub label: String,
    pub summary: String,
    pub start_at: String,
    pub end_at: String,
    pub scene_count: i64,
    pub event_count: i64,
}

/// 一张卡参与聚类的词数上限（防脏数据把哈希表撑大，正常卡只有 6 个关键词）。
const THREAD_MAX_TERMS_PER_SCENE: usize = 24;
/// 一条线索摘要最多收多少张卡的进展。
const THREAD_MAX_PROGRESS: usize = 6;

/// 不能拿来「连线索」的虚词 bigram。
///
/// `SCENE_STOP_CHARS` 只挡单字虚词，挡不住「到底」「一声」「听到」这类
/// 口语里到处都是的双字词——它们在真实语料里 DF 很高，一放开就会把
/// 几十张不相关的卡并成一条假线索（实测 39 张卡里 13 张被「到底/一声/听到」串成一团）。
/// 这里只收纯话语标记/泛用量词，不收可能成为真话题的词（吃、睡、饭这些留着）。
const THREAD_STOP_BIGRAMS: &[&str] = &[
    "到底", "一声", "一句", "一下", "一点", "一分", "一些", "一边", "一直", "一起", "一样",
    "已经", "以后", "以前", "现在", "刚才", "马上", "立刻", "听到", "听见", "看到", "看过",
    "觉得", "知道", "可能", "应该", "需要", "可以", "不行", "没有", "不是", "不要", "不会",
    "这样", "那样", "这些", "那些", "这个", "那个", "这种", "那种", "什么", "怎么",
    "为什么", "是不是", "有没有", "怎么样", "多少", "很多", "有点", "就是", "还是",
    "但是", "因为", "所以", "如果", "而且", "或者", "不过", "然后", "其实", "真的",
    "好像", "感觉", "时候", "东西", "事情", "地方", "意思", "问题", "样子", "声音",
    "自己", "别人", "大家", "我们", "你们", "他们", "她们", "咱们", "人家",
    "分钟", "小时", "今天", "昨天", "明天", "晚上", "早上", "中午", "下午",
    "宝宝", "宝贝", "亲爱的", "视频", "图片", "语音", "照片", "文件",
];

/// 给某个 peer 重建主题线索。返回建出的线索数（0 = 没变化 / 不够条件）。
pub fn build_threads(conn: &Connection, peer_id: &str) -> rusqlite::Result<usize> {
    // 线索完全由情景卡派生，卡没变就不用重算。
    let (count, max_id): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM mem_scenes WHERE peer_id=?1",
        params![peer_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let sig = format!("v1:{}-{}", count, max_id);
    let sig_key = format!("thread_sig:{}", peer_id);
    if get_meta(conn, &sig_key).as_deref() == Some(sig.as_str()) {
        return Ok(0);
    }

    // 全量重建：先清旧线索与链接，避免边界移动后留下半截线。
    conn.execute(
        "DELETE FROM mem_thread_scenes WHERE peer_id=?1",
        params![peer_id],
    )?;
    conn.execute("DELETE FROM mem_threads WHERE peer_id=?1", params![peer_id])?;

    let scenes: Vec<Scene> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM mem_scenes WHERE peer_id=?1 ORDER BY start_at ASC, id ASC",
            SCENE_COLUMNS
        ))?;
        let rows = stmt.query_map(params![peer_id], row_to_scene)?;
        rows.filter_map(|r| r.ok()).collect()
    };

    if scenes.len() < 2 {
        set_meta(conn, &sig_key, &sig)?;
        return Ok(0);
    }

    // 每张卡的词表 = 卡关键词 + 标题/摘要里提到的已知实体名。
    let entity_names: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT name FROM mem_entities WHERE peer_id=?1 AND length(name) >= 2",
        )?;
        let rows = stmt.query_map(params![peer_id], |r| r.get::<_, String>(0))?;
        rows.filter_map(|r| r.ok()).collect()
    };
    let mut term_sets: Vec<std::collections::HashSet<String>> = Vec::with_capacity(scenes.len());
    for scene in &scenes {
        let mut set: std::collections::HashSet<String> = scene
            .keywords
            .split('/')
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(|k| k.to_string())
            .collect();
        let hay = format!("{} {}", scene.title, scene.summary);
        for name in &entity_names {
            if hay.contains(name.as_str()) {
                set.insert(name.clone());
            }
        }
        // 关键词 6 个 + 少量实体，正常远不到上限；这是脏数据保险丝。
        if set.len() > THREAD_MAX_TERMS_PER_SCENE {
            let mut kept: Vec<String> = set.into_iter().collect();
            kept.sort();
            kept.truncate(THREAD_MAX_TERMS_PER_SCENE);
            set = kept.into_iter().collect();
        }
        term_sets.push(set);
    }

    // DF：至少出现在两张卡、但不至于到处都有的词才算「显著」。
    // 到处都有的词（高频 bigram）会把所有卡并成一团，必须截掉。
    // 实体（人名地名）区分度天生高，放宽一档：一个贯穿大半对话的人
    // 是货真价实的主线，不能因为他「太常被提到」反而断线。
    let entity_set: std::collections::HashSet<&str> =
        entity_names.iter().map(|s| s.as_str()).collect();
    let mut df: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for set in &term_sets {
        for term in set {
            *df.entry(term.clone()).or_insert(0) += 1;
        }
    }
    let n_scenes = scenes.len();
    // 上限收到 1/3：口语语料里 DF 高的 bigram 基本都是虚词，
    // 放宽到 2/3 等于没挡（实测把一半的卡并成一条线）。
    let bigram_cap = (n_scenes / 3).max(3);
    let entity_cap = (n_scenes * 2 / 3).max(4);
    let salient: std::collections::HashSet<String> = df
        .into_iter()
        .filter(|(term, n)| {
            let cap = if entity_set.contains(term.as_str()) {
                entity_cap
            } else {
                if THREAD_STOP_BIGRAMS.contains(&term.as_str()) {
                    return false;
                }
                bigram_cap
            };
            *n >= 2 && *n <= cap
        })
        .map(|(t, _)| t)
        .collect();

    // 并查集：共享显著词就连边，连通分量即线索。
    let mut parent: Vec<usize> = (0..scenes.len()).collect();
    fn find(parent: &mut Vec<usize>, x: usize) -> usize {
        let mut root = x;
        while parent[root] != root {
            root = parent[root];
        }
        let mut cur = x;
        while parent[cur] != root {
            let next = parent[cur];
            parent[cur] = root;
            cur = next;
        }
        root
    }
    let mut first_seen: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, set) in term_sets.iter().enumerate() {
        for term in set.iter().filter(|t| salient.contains(*t)) {
            match first_seen.get(term) {
                Some(&j) => {
                    let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                    if a != b {
                        parent[a] = b;
                    }
                }
                None => {
                    first_seen.insert(term.clone(), i);
                }
            }
        }
    }

    let mut comps: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    for i in 0..scenes.len() {
        let root = find(&mut parent, i);
        comps.entry(root).or_default().push(i);
    }

    let mut built = 0usize;
    for (_, mut members) in comps {
        // 孤零零一张卡不是「线索」，只是普通的一幕。
        if members.len() < 2 {
            continue;
        }
        // 吞掉大半个海的连通分量不是线索，是「什么词都能连」——宁可不出。
        if members.len() > (n_scenes * 2 / 3).max(6) {
            continue;
        }
        members.sort_by_key(|&i| scenes[i].start_at.clone());

        // 组内 DF ≥2 的共享词做标签。排序依次看：
        // ① 有几张**卡标题**含这个词——标题是用户自己的开场白，比摘要里
        //    助理的措辞更能代表「这件事是什么」；② 组内频次；③ 是不是实体（可读性好）；④ 长度。
        let mut inner_df: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for &i in &members {
            for term in term_sets[i].iter().filter(|t| salient.contains(*t)) {
                *inner_df.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let title_hits = |term: &str| -> usize {
            members
                .iter()
                .filter(|&&i| scenes[i].title.contains(term))
                .count()
        };
        let mut label_terms: Vec<(String, usize, usize)> = inner_df
            .into_iter()
            .filter(|(_, n)| *n >= 2)
            .map(|(t, n)| {
                let th = title_hits(&t);
                (t, n, th)
            })
            .collect();
        label_terms.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| {
                    let ea = entity_set.contains(a.0.as_str());
                    let eb = entity_set.contains(b.0.as_str());
                    eb.cmp(&ea)
                })
                .then_with(|| b.0.chars().count().cmp(&a.0.chars().count()))
                .then_with(|| a.0.cmp(&b.0))
        });
        let label = label_terms
            .iter()
            .take(3)
            .map(|(t, _, _)| t.clone())
            .collect::<Vec<_>>()
            .join("/");
        if label.is_empty() {
            continue;
        }

        // 进展摘要：按时间每张卡取第一句代表原话，让人一眼看到「这事怎么发展的」。
        let mut progress: Vec<String> = Vec::new();
        for &i in members.iter().take(THREAD_MAX_PROGRESS) {
            let scene = &scenes[i];
            let first_line = scene
                .summary
                .split(" ｜ ")
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if first_line.is_empty() {
                continue;
            }
            let date = parse_ts(&scene.start_at)
                .map(|dt| dt.format("%m-%d").to_string())
                .unwrap_or_else(|| "??-??".into());
            let snippet: String = if first_line.chars().count() > 36 {
                format!(
                    "{}…",
                    first_line.chars().take(36).collect::<String>().trim_end()
                )
            } else {
                first_line
            };
            progress.push(format!("{} {}", date, snippet));
        }
        let summary = progress.join(" → ");

        let (first, last) = (&scenes[members[0]], &scenes[members[members.len() - 1]]);
        let event_count: i64 = members.iter().map(|&i| scenes[i].event_count).sum();

        conn.execute(
            "INSERT INTO mem_threads (peer_id, label, summary, start_at, end_at, scene_count, event_count)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                peer_id,
                label,
                summary,
                first.start_at,
                last.end_at,
                members.len() as i64,
                event_count
            ],
        )?;
        let thread_id = conn.last_insert_rowid();
        for &i in &members {
            conn.execute(
                "INSERT OR IGNORE INTO mem_thread_scenes (peer_id, thread_id, scene_id)
                 VALUES (?1,?2,?3)",
                params![peer_id, thread_id, scenes[i].id],
            )?;
        }
        built += 1;
    }

    set_meta(conn, &sig_key, &sig)?;
    Ok(built)
}

/// 给所有有情景卡的 peer 重建线索（后台同步线程调用）。
pub fn build_all_threads(conn: &Connection) -> rusqlite::Result<usize> {
    let peers: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT peer_id FROM mem_scenes")?;
        let iter = stmt.query_map([], |row| row.get(0))?;
        iter.filter_map(|r| r.ok()).collect()
    };

    let mut total = 0usize;
    for peer in peers {
        total += build_threads(conn, &peer).unwrap_or(0);
    }
    Ok(total)
}

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<Thread> {
    Ok(Thread {
        id: row.get(0)?,
        label: row.get(1)?,
        summary: row.get(2)?,
        start_at: row.get(3)?,
        end_at: row.get(4)?,
        scene_count: row.get(5)?,
        event_count: row.get(6)?,
    })
}

const THREAD_COLUMNS: &str =
    "id, label, summary, start_at, end_at, scene_count, event_count";

/// 一批情景卡各属于哪些线索（按命中的卡数降序）。
pub fn threads_for_scenes(
    conn: &Connection,
    peer_id: &str,
    scene_ids: &[i64],
    limit: usize,
) -> rusqlite::Result<Vec<Thread>> {
    if scene_ids.is_empty() {
        return Ok(Vec::new());
    }
    // 数每条线索被命中了几张卡，命中多的排前——它更可能是这次对话的主线。
    let mut hit_count: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT thread_id FROM mem_thread_scenes WHERE peer_id=?1 AND scene_id=?2",
        )?;
        for sid in scene_ids {
            let rows = stmt.query_map(params![peer_id, sid], |r| r.get::<_, i64>(0))?;
            for tid in rows.flatten() {
                *hit_count.entry(tid).or_insert(0) += 1;
            }
        }
    }
    if hit_count.is_empty() {
        return Ok(Vec::new());
    }
    let mut ranked: Vec<(i64, usize)> = hit_count.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    ranked.truncate(limit.clamp(1, 10));

    let mut out: Vec<Thread> = Vec::new();
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM mem_threads WHERE peer_id=?1 AND id=?2",
        THREAD_COLUMNS
    ))?;
    for (tid, _) in ranked {
        if let Ok(Some(thread)) = stmt
            .query_row(params![peer_id, tid], row_to_thread)
            .optional()
        {
            out.push(thread);
        }
    }
    Ok(out)
}

/// 一批原文事件落在哪些线索上（召回注入用：命中原文 → 卡 → 线索）。
pub fn threads_for_events(
    conn: &Connection,
    peer_id: &str,
    event_ids: &[i64],
    limit: usize,
) -> rusqlite::Result<Vec<Thread>> {
    let mut scene_ids: Vec<i64> = Vec::new();
    for id in event_ids {
        if let Some(scene) = scene_for_event(conn, peer_id, *id) {
            if !scene_ids.contains(&scene.id) {
                scene_ids.push(scene.id);
            }
        }
    }
    threads_for_scenes(conn, peer_id, &scene_ids, limit)
}

/// 最近还活跃的线索（主动回忆用）：`days` 天内还有过进展的，按结束时间倒序。
pub fn recent_threads(
    conn: &Connection,
    peer_id: &str,
    days: i64,
    limit: usize,
) -> rusqlite::Result<Vec<Thread>> {
    let since = format!("-{} days", days.max(1));
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM mem_threads
         WHERE peer_id=?1 AND end_at >= datetime('now', ?2)
         ORDER BY end_at DESC LIMIT ?3",
        THREAD_COLUMNS
    ))?;
    let rows = stmt.query_map(
        params![peer_id, since, limit.clamp(1, 20) as i64],
        row_to_thread,
    )?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 线索渲染：`[记忆][线索] 雅思/考试（11-03→11-12，4 次聊起）：11-03 … → 11-12 …`。
pub fn render_threads(threads: &[Thread], max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    for thread in threads {
        let span = span_label(&thread.start_at, &thread.end_at);
        let body = if thread.summary.trim().is_empty() {
            format!(
                "{}（{}，{} 次聊起）",
                thread.label, span, thread.scene_count
            )
        } else {
            format!(
                "{}（{}，{} 次聊起）：{}",
                thread.label, span, thread.scene_count, thread.summary
            )
        };
        let line = format!("[记忆][线索] {}", body);
        let cost = line.chars().count() + 1;
        if used + cost > max_chars && !lines.is_empty() {
            break;
        }
        used += cost;
        lines.push(line);
    }
    lines.join("\n")
}

// ── 主动回忆（proactive 联动）────────────────────────────────────────────────
//
// 主动触发时并没有用户输入：宿主给的只是一句「用户沉默约 1800 秒，你可以开口了」。
// 拿这句话去检索，只会召回字面匹配「系统」「沉默」的垃圾；
// 而主动开口真正需要的是「最近聊到哪儿了、有没有没接住的话头」。
// 所以走这条独立路径：最近几天的话题卡 + 最后一次交流的原话尾巴。

/// 最后几条真实对话（按时间正序返回）。
fn recent_tail(
    conn: &Connection,
    peer_id: &str,
    limit: usize,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut stmt = conn.prepare(
        &format!(
            "SELECT role, content, created_at FROM mem_events
         WHERE peer_id=?1
           AND content NOT LIKE '[系统%'
           AND length(trim(content)) >= 2
           AND {refusal}
         ORDER BY created_at DESC, id DESC LIMIT ?2",
            refusal = NOT_REFUSAL_SQL
        ),
    )?;
    let mut rows: Vec<(String, String, String)> = stmt
        .query_map(params![peer_id, limit.clamp(1, 20) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .filter_map(|r| r.ok())
        .collect();
    rows.reverse();
    Ok(rows)
}

/// 主动开口前的速览：最近 `days` 天的话题骨架 + 持续线索 + 对话末尾的原话。
///
/// 三段缺一不可：卡片给「聊过什么」，线索给「哪件事还在持续」，
/// 尾巴给「怎么结束的」——后者决定这次该接着问、该安慰，还是该干脆别开口。
pub fn recent_digest(
    conn: &Connection,
    peer_id: &str,
    days: i64,
    max_chars: usize,
) -> rusqlite::Result<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;

    // 1) 对话尾巴（先取，后面的卡片要靠它去重）
    let mut tail = recent_tail(conn, peer_id, 10)?;

    // 主动消息发出后用户没回，它会作为 assistant 消息留在海里。
    // 原样喂回来的话，下一次开口就会顺着自己上次那句往下说，越走越偏。
    // 规则：尾部连续多条 assistant 只留最早那条——那条才是对用户的真实回复。
    while tail.len() >= 2
        && tail[tail.len() - 1].0 == "assistant"
        && tail[tail.len() - 2].0 == "assistant"
    {
        tail.pop();
    }

    // 2) 话题骨架：倒序（主动开口关心「最近」而不是「最早」），
    //    并跳过尾巴已经覆盖的时段——同一段内容不该占两份预算。
    let tail_start = tail.first().map(|t| t.2.clone()).unwrap_or_default();
    let mut scenes: Vec<Scene> = scenes_since(conn, peer_id, Some(days), 6)?
        .into_iter()
        .filter(|s| tail_start.is_empty() || s.end_at.as_str() < tail_start.as_str())
        .collect();
    scenes.reverse();
    if !scenes.is_empty() {
        let text = render_scenes(&scenes, max_chars.saturating_mul(6) / 10);
        used += text.chars().count() + 1;
        lines.push(text);
    }

    // 2.5) 还在持续的线索：单张卡各自独立，看不出「这件事已经聊了好几回」。
    //      主动开口接「上次那件事」比凭空找话题自然得多。
    if let Ok(threads) = recent_threads(conn, peer_id, days, 3) {
        let text = render_threads(&threads, max_chars.saturating_mul(2) / 10);
        if !text.is_empty() {
            used += text.chars().count() + 1;
            lines.push(text);
        }
    }

    let tail_text: Vec<String> = tail
        .iter()
        .filter_map(|(role, content, at)| {
            let snippet = normalize_snippet(content, 120);
            if snippet.is_empty() {
                return None;
            }
            Some(format!(
                "[记忆][最近] {} · {}：{}",
                relative_time(at),
                who_label(role),
                snippet
            ))
        })
        .collect();

    if !tail_text.is_empty() {
        let joined = tail_text.join("\n");
        let cost = joined.chars().count();
        if used + cost <= max_chars || lines.is_empty() {
            lines.push(joined);
        } else {
            // 预算不够就只留最后两条，别整段砍掉
            let keep: Vec<String> = tail_text.iter().rev().take(2).rev().cloned().collect();
            lines.push(keep.join("\n"));
        }
    }

    // 3) 最近常提到的人/物：主动开口时知道「最近聊的是谁」，
    //    比让模型从摘要里自己猜要稳。
    if let Ok(items) = top_entities(conn, peer_id, days.min(30), 6) {
        let line = render_entities(&items);
        if !line.is_empty() && used + line.chars().count() <= max_chars {
            lines.push(line);
        }
    }

    Ok(lines.join("\n"))
}

fn who_label(role: &str) -> &str {
    match role {
        "user" => "你",
        "assistant" => "我",
        other => other,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sea() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        // 事实表由 lib.rs 建，但合并身份时要连它一起搬，单测补个最小版本。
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
        )
        .unwrap();
        conn
    }

    #[test]
    fn safety_refusal_never_enters_or_leaves_the_sea() {
        let conn = sea();
        let refusal =
            "抱歉，系统检测到您当前输入的信息存在敏感内容，我无法响应您的请求，请检查后重新输入。";
        // 写入侧：拒绝模板不入海。
        assert!(!index_message(&conn, "android:1", "assistant", refusal).unwrap());

        // 读取侧：即便老库里已经躺着这条（本次回归的真实来源），也不能被召回、
        // 回看或「最近尾巴」带出来再喂给模型。
        conn.execute(
            "INSERT INTO mem_events (peer_id, role, content, content_hash)
             VALUES (?1, 'assistant', ?2, 'legacy-refusal')",
            params!["android:1", refusal],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            &format!("INSERT INTO {}(rowid, body) VALUES (?1, ?2)", FTS_TABLE),
            params![id, segment_text(refusal)],
        )
        .unwrap();

        assert!(search(&conn, "android:1", "敏感内容", 5).unwrap().is_empty());
        assert!(search(&conn, "android:1", "系统检测", 5).unwrap().is_empty());
        assert!(timeline(&conn, "android:1", None, 10).unwrap().is_empty());
        assert!(recent_tail(&conn, "android:1", 10).unwrap().is_empty());
    }

    #[test]
    fn chinese_query_expands_to_bigrams() {
        let expr = build_fts_query("冰岛极光").unwrap();
        assert!(expr.contains("\"冰岛\""));
        assert!(expr.contains("\"极光\""));
        assert!(expr.contains(" OR "));
        // 每个检索词都带引号，避免 FTS5 语法注入
        assert!(expr.starts_with('"'));
    }

    #[test]
    fn two_char_word_matches_without_like_fallback() {
        assert_eq!(build_fts_query("键盘").unwrap(), "\"键盘\"");
        // 单字进不了 bigram 索引，交给 LIKE 兜底（单字也要能用，否则
        // 模型搜「拆」这种关键词会一条都拿不到）
        assert!(build_fts_query("键").is_none());
        assert_eq!(like_patterns("键"), vec!["%键%".to_string()]);
        assert!(like_patterns("!!").is_empty());
    }

    #[test]
    fn like_fallback_covers_mismatched_short_query() {
        // 「拆什么」对不上原文的「拆了」：先试 "%拆什%"，再退到 "%拆%"
        let patterns = like_patterns("拆什么");
        assert_eq!(patterns.first().map(String::as_str), Some("%拆什么%"));
        assert!(patterns.contains(&"%拆%".to_string()));

        let conn = sea();
        index_message(&conn, "tg:1", "user", "我把那台旧笔记本拆了").unwrap();
        let hits = search(&conn, "tg:1", "拆什么", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].content.contains("拆了"));
    }

    #[test]
    fn single_char_query_hits_via_like() {
        let conn = sea();
        index_message(&conn, "tg:1", "user", "风扇积灰厚得吓人").unwrap();
        let hits = search(&conn, "tg:1", "灰", 5).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn segmentation_keeps_english_and_splits_cjk() {
        assert_eq!(segment_text("去冰岛看极光"), "去冰 冰岛 岛看 看极 极光");
        assert_eq!(segment_text("用 LiveKit 通话"), "用 LiveKit 通话");
        assert_eq!(segment_text("a"), "a");
    }

    #[test]
    fn cross_word_query_hits_spread_out_words() {
        // 真实召回场景：「冰岛极光」要能命中「去冰岛看极光」
        let conn = sea();
        index_message(&conn, "tg:1", "user", "我打算明年去冰岛看极光").unwrap();
        let hits = search(&conn, "tg:1", "冰岛极光", 5).unwrap();
        assert!(!hits.is_empty(), "bigram 召回应能跨词命中");
    }

    #[test]
    fn punctuation_is_not_injected_into_match_expr() {
        let expr = build_fts_query("机械键盘 OR * -- 推荐").unwrap();
        assert!(!expr.contains("--"));
        assert_eq!(expr.matches('"').count() % 2, 0);
    }

    #[test]
    fn index_and_search_round_trip() {
        let conn = sea();
        assert!(index_message(&conn, "telegram:1", "user", "我想买个机械键盘，预算八百").unwrap());
        assert!(index_message(&conn, "telegram:1", "assistant", "好的，推荐你看看国产轴").unwrap());

        let hits = search(&conn, "telegram:1", "机械键盘买哪个", 5).unwrap();
        assert!(!hits.is_empty(), "应该能召回键盘那条");
        assert!(hits[0].content.contains("键盘"));

        // 不同 peer 之间互不可见
        let other = search(&conn, "telegram:2", "机械键盘买哪个", 5).unwrap();
        assert!(other.is_empty());
    }

    #[test]
    fn duplicate_content_is_indexed_once() {
        let conn = sea();
        assert!(index_message(&conn, "tg:1", "user", "重复的话重复说").unwrap());
        assert!(!index_message(&conn, "tg:1", "user", "重复的话重复说").unwrap());
    }

    #[test]
    fn render_respects_char_budget() {
        let hits: Vec<SeaHit> = (0..5)
            .map(|i| SeaHit {
                id: i,
                role: "user".into(),
                content: "这是一段比较长的历史内容".repeat(10),
                created_at: "2026-11-01 10:00:00".into(),
                hit_count: 0,
                score: 1.0,
                sim: None,
})
            .collect();
        let text = render(&hits, 300);
        assert!(text.chars().count() <= 400);
        assert!(text.starts_with("[记忆][原文]"));
    }

    #[test]
    fn search_filters_by_role() {
        let conn = sea();
        index_message(&conn, "tg:1", "user", "我打算明年去冰岛看极光").unwrap();
        index_message(&conn, "tg:1", "assistant", "冰岛极光最好的季节是九月到三月").unwrap();

        let only_user = search_spec(
            &conn,
            "tg:1",
            &SeaQuerySpec {
                text: "冰岛极光".into(),
                limit: 5,
                role: Some("user".into()),
                since_days: None,
            },
        )
        .unwrap();
        assert!(!only_user.is_empty());
        assert!(only_user.iter().all(|h| h.role == "user"));
    }

    #[test]
    fn mmr_drops_near_duplicates() {
        let mk = |id: i64, content: &str, score: f64| SeaHit {
            id,
            role: "user".into(),
            content: content.into(),
            created_at: "2026-11-01 10:00:00".into(),
            hit_count: 0,
            score,
            sim: None,
};
        let hits = vec![
            mk(1, "我想买个机械键盘，预算八百左右", 0.9),
            mk(2, "我想买个机械键盘，预算八百左右。", 0.88),
            mk(3, "冰岛极光最好的季节是九月", 0.6),
        ];
        let picked = mmr_diversify(hits, 2, 0.75);
        assert_eq!(picked.len(), 2);
        // 第二条应该被多样性挑走，而不是重复的键盘条目
        assert!(picked[1].content.contains("冰岛"));
    }

    #[test]
    fn timeline_is_chronological() {
        let conn = sea();
        let d3 = days_ago(3, "09:00");
        let d2 = days_ago(2, "09:00");
        let d1 = days_ago(1, "09:00");
        index_message_at(&conn, "tg:1", "user", "第一条消息", Some(&d3)).unwrap();
        index_message_at(&conn, "tg:1", "user", "第二条消息", Some(&d2)).unwrap();
        index_message_at(&conn, "tg:1", "user", "第三条消息", Some(&d1)).unwrap();

        let hits = timeline(&conn, "tg:1", Some(30), 10).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits[0].content.contains("第一条"));
        assert!(hits[2].content.contains("第三条"));
    }

    #[test]
    fn render_timeline_has_stamp_and_speaker() {
        let hits = vec![SeaHit {
            id: 1,
            role: "assistant".into(),
            content: "今天想聊点什么".into(),
            created_at: "2026-11-13 08:30:00".into(),
            hit_count: 0,
            score: 1.0,
            sim: None,
}];
        let text = render_timeline(&hits, 500);
        assert!(text.starts_with("11-13 08:30 我："));
    }

    #[test]
    fn control_and_greeting_noise_does_not_become_card() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 09:00:00", "user", "[系统] 跳蛋参数已调整：小穴，40%"),
                ("2026-11-01 09:01:00", "assistant", "好的"),
                ("2026-11-01 11:00:00", "user", "你好"),
                ("2026-11-01 11:01:00", "assistant", "你好呀"),
            ],
        );
        assert_eq!(build_scenes(&conn, "tg:1", 45, 80).unwrap(), 0);
        assert!(scenes_since(&conn, "tg:1", None, 10).unwrap().is_empty());
        // 扫过一轮就有指纹，原文没变时下一轮直接跳过
        assert!(get_meta(&conn, "scene_sig:tg:1").is_some());
        assert_eq!(build_scenes(&conn, "tg:1", 45, 80).unwrap(), 0);
    }

    #[test]
    fn control_line_is_not_used_as_topic() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 09:00:00", "user", "[系统] 参数已调整，请自然继续"),
                ("2026-11-01 09:02:00", "user", "今天想去把车保养一下"),
                ("2026-11-01 09:05:00", "assistant", "记得让他们查一下刹车片"),
            ],
        );
        assert_eq!(build_scenes(&conn, "tg:1", 45, 80).unwrap(), 1);
        let scenes = scenes_since(&conn, "tg:1", None, 10).unwrap();
        assert!(scenes[0].title.contains("保养"), "{}", scenes[0].title);
        assert!(!scenes[0].summary.contains("[系统]"), "{}", scenes[0].summary);
    }

    // ── 向量层 ───────────────────────────────────────────────────────────────

    #[test]
    fn cosine_handles_basics() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0, "维度不一致直接当不相关");
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn vectors_round_trip_and_pending() {
        let conn = sea();
        seed(&conn, &[("2026-11-01 10:00:00", "user", "我把毛毯收进柜子了")]);
        let id: i64 = conn
            .query_row("SELECT id FROM mem_events LIMIT 1", [], |r| r.get(0))
            .unwrap();

        let pending = pending_vectors(&conn, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, id);

        assert_eq!(save_vectors(&conn, &[(id, vec![0.6, 0.8])]).unwrap(), 1);
        assert!(pending_vectors(&conn, 10).unwrap().is_empty(), "补过就不该再排队");
        assert_eq!(vector_count(&conn), 1);

        // 幂等覆盖
        save_vectors(&conn, &[(id, vec![1.0, 0.0])]).unwrap();
        assert_eq!(vector_count(&conn), 1);
    }

    #[test]
    fn semantic_recall_finds_synonym_without_literal_match() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 10:00:00", "user", "被子叠好放床尾了"),
                ("2026-11-01 10:01:00", "user", "冰箱里还有半盒牛奶"),
            ],
        );
        let ids: Vec<i64> = {
            let mut stmt = conn.prepare("SELECT id FROM mem_events ORDER BY id").unwrap();
            let v = stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            v
        };
        // 手工构造向量：第一条和 query 同向，第二条正交
        save_vectors(&conn, &[(ids[0], vec![1.0, 0.0]), (ids[1], vec![0.0, 1.0])]).unwrap();

        // 「毛毯」和原文「被子」没有公共字/词，字面两路（FTS + LIKE）都命中不了
        assert!(search(&conn, "tg:1", "毛毯", 5).unwrap().is_empty());

        let qv = vec![1.0f32, 0.0];
        let hits = search_semantic(&conn, "tg:1", &qv, None, None, 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].content.contains("被子"));
        assert!(hits[0].sim.unwrap() > 0.9);

        // 混合召回：字面零命中 + 语义命中 → 结果里应该有它
        let spec = SeaQuerySpec {
            text: "毛毯".into(),
            limit: 5,
            role: None,
            since_days: None,
        };
        let merged = search_hybrid(&conn, "tg:1", &spec, Some(&qv), 5, false).unwrap();
        assert_eq!(merged.len(), 1);
        assert!(merged[0].content.contains("被子"));
        // 语义分要能换算成像样的相关度（否则会被新鲜度/命中率权重压掉）
        assert!(merged[0].score > 0.5, "score={}", merged[0].score);
    }

    #[test]
    fn hybrid_without_query_vector_matches_lexical_path() {
        let conn = sea();
        seed(&conn, &[("2026-11-01 10:00:00", "user", "风扇积灰厚得吓人")]);
        let spec = SeaQuerySpec {
            text: "风扇".into(),
            limit: 5,
            role: None,
            since_days: None,
        };
        let a = search_spec(&conn, "tg:1", &spec).unwrap();
        let b = search_hybrid(&conn, "tg:1", &spec, None, 5, false).unwrap();
        assert_eq!(a.len(), b.len());
        assert_eq!(a[0].id, b[0].id);
    }

    /// 真实链路冒烟：在 actix/tokio 线程里同步调用 blocking client 不能 panic。
    /// 需要本地向量服务（8191）在跑，默认忽略。
    #[test]
    #[ignore = "需要本地向量服务 8191"]
    fn embed_client_works_inside_actix_runtime() {
        let sys = actix::System::new();
        let result = sys.block_on(async {
            let cfg = EmbedConfig {
                url: "http://127.0.0.1:8191".into(),
                timeout_ms: 800,
            };
            embed_texts(&cfg, &["测试一下向量服务".to_string()])
        });
        match result {
            Ok(vectors) => {
                assert_eq!(vectors.len(), 1);
                assert_eq!(vectors[0].len(), 512, "bge-small-zh 应为 512 维");
            }
            Err(e) => panic!("向量服务未就绪：{e}"),
        }
    }

    #[test]
    fn semantic_miss_stays_below_threshold() {
        let conn = sea();
        seed(&conn, &[("2026-11-01 10:00:00", "user", "冰箱里还有半盒牛奶")]);
        let id: i64 = conn
            .query_row("SELECT id FROM mem_events LIMIT 1", [], |r| r.get(0))
            .unwrap();
        // 与 query 正交 → 相似度 0，不该被召回
        save_vectors(&conn, &[(id, vec![0.0, 1.0])]).unwrap();
        let hits = search_semantic(&conn, "tg:1", &[1.0f32, 0.0], None, None, 5).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn empty_query_returns_nothing() {
        let conn = sea();
        assert!(search(&conn, "tg:1", "！？。", 5).unwrap().is_empty());
    }

    // ── 情景卡 ───────────────────────────────────────────────────────────────

    fn seed(conn: &Connection, rows: &[(&str, &str, &str)]) {
        for (ts, role, text) in rows {
            index_message_at(conn, "tg:1", role, text, Some(ts)).unwrap();
        }
    }

    /// 相对今天生成时间戳：固定日期遇上「最近 N 天」的窗口，过一次就集体失败。
    fn days_ago(days: i64, hm: &str) -> String {
        format!(
            "{} {}:00",
            (chrono::Local::now() - chrono::Duration::days(days)).format("%Y-%m-%d"),
            hm
        )
    }

    fn mmdd(ts: &str) -> &str {
        &ts[5..10]
    }

    #[test]
    fn entities_upsert_and_edges_merge() {
        let conn = sea();
        let batch = vec![
            ("小美".to_string(), "person".to_string()),
            ("星巴克".to_string(), "place".to_string()),
        ];
        assert_eq!(upsert_entities(&conn, "tg:1", &batch).unwrap(), 2);
        // 第二次提到同样两个实体：mentions 累加，边权也累加
        upsert_entities(&conn, "tg:1", &batch).unwrap();

        let top = top_entities(&conn, "tg:1", 3650, 10).unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].mentions, 2);

        let matched = match_entities(&conn, "tg:1", "小美说的那家店").unwrap();
        assert_eq!(matched, vec!["小美".to_string()]);

        let related = related_entities(&conn, "tg:1", &matched, 5).unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].0, "星巴克");
        assert_eq!(related[0].1, 2, "共现两次，边权应为 2");
    }

    #[test]
    fn entity_hop_recalls_where_literal_misses() {
        let conn = sea();
        seed(
            &conn,
            &[(
                "2026-11-12 10:00:00",
                "user",
                "星巴克我把地址存在手机备忘录里了",
            )],
        );
        // 「小美」和「星巴克」共现过（现实中来自同一批抽取）
        upsert_entities(
            &conn,
            "tg:1",
            &[
                ("小美".to_string(), "person".to_string()),
                ("星巴克".to_string(), "place".to_string()),
            ],
        )
        .unwrap();

        let spec = SeaQuerySpec {
            text: "小美说的那家店在哪儿".into(),
            limit: 5,
            role: None,
            since_days: None,
        };
        // 字面完全不沾：先用纯字面路径确认搜不到
        assert!(search_spec(&conn, "tg:1", &spec).unwrap().is_empty());

        let hits = search_hybrid(&conn, "tg:1", &spec, None, 5, true).unwrap();
        assert_eq!(hits.len(), 1, "实体一跳应该把只提到星巴克的原文捞回来");
        assert!(hits[0].content.contains("星巴克"));
    }

    #[test]
    fn entity_line_renders_kind_in_chinese() {
        let items = vec![
            Entity {
                name: "小美".into(),
                kind: "person".into(),
                mentions: 3,
            },
            Entity {
                name: "星巴克".into(),
                kind: "place".into(),
                mentions: 1,
            },
            Entity {
                name: "阿莫西林".into(),
                kind: "thing".into(),
                mentions: 1,
            },
        ];
        let line = render_entities(&items);
        assert!(line.contains("小美（人）"), "{line}");
        assert!(line.contains("星巴克（地点）"), "{line}");
        assert!(line.contains("阿莫西林（物）"), "{line}");
    }

    /// 真实库探针：手动 `cargo test -p memory-plugin -- --ignored --nocapture probe_real_digest`
    /// 看主动回忆的实际输出（只读，init_schema 只会补建空表）。
    #[test]
    #[ignore = "读真实库，手动跑"]
    fn probe_real_digest() {
        let path = std::env::var("MEMORY_DB_PATH")
            .unwrap_or_else(|_| "E:/BN_agent/data/yueyue/memories.db".into());
        let conn = Connection::open(path).unwrap();
        init_schema(&conn).unwrap();
        let peer = "android:yueyue";
        let digest = recent_digest(&conn, peer, 3, 1600).unwrap();
        println!("=== 主动回忆 digest（{} 字）===\n{}\n", digest.chars().count(), digest);
        let ents = top_entities(&conn, peer, 30, 10).unwrap();
        println!("=== 实体 {} 个 ===", ents.len());
        for e in &ents {
            println!("  {} ({}) x{}", e.name, e.kind, e.mentions);
        }
    }

    /// 真实库探针：手动 `cargo test -p memory-plugin -- --ignored --nocapture probe_real_threads`
    /// 看线索的建法与召回注入效果（只读）。
    #[test]
    #[ignore = "读真实库，手动跑"]
    fn probe_real_threads() {
        let path = std::env::var("MEMORY_DB_PATH")
            .unwrap_or_else(|_| "E:/BN_agent/data/yueyue/memories.db".into());
        let conn = Connection::open(path).unwrap();
        init_schema(&conn).unwrap();
        let peer = "android:yueyue";

        // 建线（真实库通常已由后台线程建好，这里只是确保表可用）
        let built = build_threads(&conn, peer).unwrap();
        println!("=== 本次建线 {} 条 ===", built);

        let threads = recent_threads(&conn, peer, 365, 20).unwrap();
        println!("=== 全部线索 {} 条 ===", threads.len());
        for t in &threads {
            println!(
                "  [{}] {} 张卡 / {} 条消息 / {} → {}",
                t.label, t.scene_count, t.event_count, t.start_at, t.end_at
            );
        }
        println!("\n=== 渲染（召回注入的样子）===\n{}", render_threads(&threads, 800));

        // 模拟一次真实召回：拿「跳蛋」这个词去搜，看命中的原文能翻出哪条线索
        if let Ok(hits) = search(&conn, peer, "跳蛋", 5) {
            let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
            let related = threads_for_events(&conn, peer, &ids, 3).unwrap_or_default();
            println!(
                "\n=== 召回「跳蛋」{} 条原文 → {} 条线索 ===\n{}",
                hits.len(),
                related.len(),
                render_threads(&related, 400)
            );
        }
    }

    #[test]
    fn vision_marker_is_stripped_from_topic() {
        let cleaned = flat_line("你看到吗？ 【你通过摄像头看到的画面（用户知道你在看）】画面全黑");
        assert!(!cleaned.contains("摄像头"), "{cleaned}");
        assert!(cleaned.contains("你看到吗"), "{cleaned}");
    }

    #[test]
    fn digest_ignores_my_own_unanswered_proactive_tail() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-13 10:00:00", "user", "我明天要去体检，得早点睡"),
                ("2026-11-13 10:01:00", "assistant", "那今晚别熬夜了，体检要空腹"),
                // 下面两条是主动发出的、用户没回的独白
                ("2026-11-13 10:30:00", "assistant", "喂？你在忙吗？"),
                ("2026-11-13 11:10:00", "assistant", "你是不是睡着了"),
            ],
        );

        let digest = recent_digest(&conn, "tg:1", 30, 2000).unwrap();
        // 真实回复要留着
        assert!(digest.contains("别熬夜"), "{digest}");
        // 没人理的独白要丢掉，否则下次开口会顺着自己那句往下说
        assert!(!digest.contains("你在忙吗"), "{digest}");
        assert!(!digest.contains("睡着了"), "{digest}");
    }

    #[test]
    fn control_prompt_is_recognized() {
        // 主动触发注入的是 `[系统·自主主动]`，不是 `[系统]`——只匹配前者会漏
        assert!(is_control_text("[系统] 你好"));
        assert!(is_control_text("[系统·自主主动] 用户已经沉默约 1800 秒"));
        assert!(is_control_text("[系统·定时提醒] 备注：叫他起床"));
        assert!(!is_control_text("他刚才说系统是不是坏了"));
    }

    #[test]
    fn recent_digest_gives_topics_and_tail() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-10 10:00:00", "user", "我昨天把旧笔记本拆了清理风扇"),
                ("2026-11-10 10:05:00", "assistant", "风扇积灰是不是厚得吓人"),
                ("2026-11-10 10:06:00", "user", "对，不过装回去之后开机有点慢"),
                ("2026-11-10 10:08:00", "assistant", "可能是散热硅脂没涂好"),
                ("2026-11-10 10:09:00", "user", "[系统·自主主动] 用户已经沉默约 60 秒"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();

        // 用很大的回看窗口，避免断言随真实日期腐坏
        let digest = recent_digest(&conn, "tg:1", 3650, 2000).unwrap();
        assert!(digest.contains("[记忆][最近]"), "{digest}");
        // 尾巴最后一条是真实对话，不是系统注入
        let last = digest.lines().last().unwrap();
        assert!(last.contains("硅脂"), "{last}");
        assert!(!last.contains("[系统"), "{last}");
        // 卡与尾巴不该重复给同一段内容（同一份预算不花两次）
        for line in digest.lines().filter(|l| l.starts_with("[记忆][情景]")) {
            assert!(!line.contains("硅脂"), "卡里重复了尾巴的内容: {line}");
        }
    }

    #[test]
    fn scenes_split_by_time_gap() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 10:00:00", "user", "我昨天把旧笔记本拆了清理风扇"),
                ("2026-11-01 10:05:00", "assistant", "风扇积灰是不是厚得吓人"),
                ("2026-11-01 12:30:00", "user", "下午想去超市买点牛奶和面包"),
                ("2026-11-01 12:33:00", "assistant", "记得买你爱喝的那个牌子"),
            ],
        );

        let built = build_scenes(&conn, "tg:1", 45, 80).unwrap();
        assert_eq!(built, 2, "隔了 2 小时的两段应该切成两张卡");

        let scenes = scenes_since(&conn, "tg:1", None, 10).unwrap();
        assert_eq!(scenes.len(), 2);
        assert_eq!(scenes[0].event_count, 2);
        assert!(scenes[0].title.contains("10:00→10:05"), "{}", scenes[0].title);
        // 话题取首条用户原话
        assert!(scenes[0].title.contains("旧笔记本"), "{}", scenes[0].title);
        // 摘要里得有权且具体的原话
        assert!(!scenes[0].summary.is_empty());
        assert!(scenes[0].summary.contains("旧笔记本"));
    }

    #[test]
    fn open_scene_waits_for_gap() {
        let conn = sea();
        let recent = (chrono::Local::now() - chrono::Duration::minutes(5))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        seed(
            &conn,
            &[(recent.as_str(), "user", "刚聊到一半的话题别急着封卡")],
        );
        assert_eq!(build_scenes(&conn, "tg:1", 45, 80).unwrap(), 0);
    }

    #[test]
    fn scene_for_event_maps_back_to_card() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 10:00:00", "user", "我把旧笔记本拆了清灰"),
                ("2026-11-01 10:03:00", "assistant", "风扇那边积灰最厉害"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();

        let event_id: i64 = conn
            .query_row(
                "SELECT id FROM mem_events WHERE content LIKE '%风扇那边%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let scene = scene_for_event(&conn, "tg:1", event_id).expect("应该能找到所属情景卡");
        assert!(scene.summary.contains("旧笔记本"));
        // 别人的 id 查不到卡
        assert!(scene_for_event(&conn, "tg:2", event_id).is_none());
    }

    #[test]
    fn cold_recall_collapses_into_scene_card() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-09-01 10:00:00", "user", "我把那台旧笔记本拆了清灰"),
                ("2026-09-01 10:02:00", "assistant", "风扇积灰厚得像棉被"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();

        let hits = search(&conn, "tg:1", "笔记本", 5).unwrap();
        assert!(!hits.is_empty());

        let text = render_recall(&conn, "tg:1", &hits, 600, 220, 7);
        assert!(text.contains("[记忆][情景]"), "{}", text);
        assert!(!text.contains("[记忆][原文]"), "冷记忆不该再逐条给原文：{}", text);
    }

    #[test]
    fn hot_recall_stays_raw() {
        let conn = sea();
        let ts = (chrono::Local::now() - chrono::Duration::hours(30))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        seed(&conn, &[(ts.as_str(), "user", "明天记得帮我看一下路由器")]);
        build_scenes(&conn, "tg:1", 45, 80).unwrap();

        let hits = search(&conn, "tg:1", "路由器", 5).unwrap();
        let text = render_recall(&conn, "tg:1", &hits, 600, 220, 7);
        assert!(text.contains("[记忆][原文]"), "{}", text);
        assert!(text.contains("路由器"));
    }

    /// 五段对话：三天都在聊「雅思」，中间夹着两次别的话题。
    /// 线索应该把三张雅思卡串起来，别的不许进来。
    ///
    /// 日期相对今天生成（返回第一天/最后一天/追加句所在天的时间戳）：
    /// 固定日期配 `recent_threads(30 天)` 窗口，过一个月这组测试就整片腐烂。
    fn seed_thread_corpus(conn: &Connection) -> (String, String, String) {
        let d16 = days_ago(16, "10:00");
        let d16b = days_ago(16, "10:02");
        let d15 = days_ago(15, "09:00");
        let d15b = days_ago(15, "09:01");
        let d14 = days_ago(14, "20:00");
        let d14b = days_ago(14, "20:03");
        let d13 = days_ago(13, "09:30");
        let d13b = days_ago(13, "09:32");
        let d12 = days_ago(12, "21:00");
        let d12b = days_ago(12, "21:05");
        let late = days_ago(10, "19:00");
        seed(
            conn,
            &[
                (d16.as_str(), "user", "我打算明年一月考雅思，现在开始准备"),
                (d16b.as_str(), "assistant", "雅思词汇先背起来，每天五十个"),
                (d15.as_str(), "user", "楼下超市的鲜牛奶今天打折"),
                (d15b.as_str(), "assistant", "顺手买一袋全麦面包"),
                (d14.as_str(), "user", "雅思听力好难，真题错一半"),
                (d14b.as_str(), "assistant", "听力要精听，一句一句来"),
                (d13.as_str(), "user", "家里路由器又断流了"),
                (d13b.as_str(), "assistant", "先重启试试，不行换信道"),
                (d12.as_str(), "user", "雅思成绩出来了，总分七点五"),
                (d12b.as_str(), "assistant", "太棒了，这次稳了"),
            ],
        );
        build_scenes(conn, "tg:1", 45, 80).unwrap();
        upsert_entities(conn, "tg:1", &[("雅思".to_string(), "thing".to_string())]).unwrap();
        (d16, d12, late)
    }

    #[test]
    fn threads_merge_cross_day_scenes() {
        let conn = sea();
        let (first, last, _) = seed_thread_corpus(&conn);

        let built = build_threads(&conn, "tg:1").unwrap();
        assert_eq!(built, 1, "只有「雅思」跨了三天，应该只出一条线索");

        let threads = recent_threads(&conn, "tg:1", 30, 10).unwrap();
        assert_eq!(threads.len(), 1);
        let thread = &threads[0];
        assert_eq!(thread.scene_count, 3, "{}", thread.label);
        assert_eq!(thread.event_count, 6);
        assert!(thread.label.contains("雅思"), "{}", thread.label);
        // 进展摘要按时间串起来：头尾日期都在
        assert!(thread.summary.contains(mmdd(&first)), "{}", thread.summary);
        assert!(thread.summary.contains(mmdd(&last)), "{}", thread.summary);
        assert!(thread.summary.contains('→'), "{}", thread.summary);

        // 别人没有这片海，也就没有这条线
        assert!(recent_threads(&conn, "tg:2", 30, 10).unwrap().is_empty());
    }

    #[test]
    fn threads_for_events_maps_back_through_scenes() {
        let conn = sea();
        let (first, _, _) = seed_thread_corpus(&conn);
        build_threads(&conn, "tg:1").unwrap();

        // 模拟召回命中：搜「听力」命中 11-03 那条，应该能翻出整条雅思线索
        let hits = search(&conn, "tg:1", "听力", 5).unwrap();
        assert!(!hits.is_empty());
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        let threads = threads_for_events(&conn, "tg:1", &ids, 2).unwrap();
        assert_eq!(threads.len(), 1);
        assert!(threads[0].label.contains("雅思"));

        // 渲染带标签、跨度与次数
        let text = render_threads(&threads, 400);
        assert!(text.starts_with("[记忆][线索]"), "{}", text);
        assert!(text.contains("3 次聊起"), "{}", text);
        assert!(text.contains(mmdd(&first)), "{}", text);
    }

    #[test]
    fn threads_fingerprint_skips_rebuild() {
        let conn = sea();
        let (_, _, late) = seed_thread_corpus(&conn);
        assert_eq!(build_threads(&conn, "tg:1").unwrap(), 1);
        // 卡没变，第二次不动
        assert_eq!(build_threads(&conn, "tg:1").unwrap(), 0);

        // 新聊了一场雅思 → 重新建卡 → 线索重算，把新卡也串进来
        let late2 = late.replace("19:00:00", "19:02:00");
        seed(
            &conn,
            &[
                (late.as_str(), "user", "雅思口语预约成功了"),
                (late2.as_str(), "assistant", "考前多练自我介绍"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();
        let rebuilt = build_threads(&conn, "tg:1").unwrap();
        assert!(rebuilt >= 1);
        let threads = recent_threads(&conn, "tg:1", 30, 10).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].scene_count, 4, "新卡应该并入同一条线索");
        assert!(
            threads[0].summary.contains(mmdd(&late)),
            "{}",
            threads[0].summary
        );
    }

    #[test]
    fn render_threads_respects_budget() {
        let conn = sea();
        seed_thread_corpus(&conn);
        build_threads(&conn, "tg:1").unwrap();
        let threads = recent_threads(&conn, "tg:1", 30, 10).unwrap();
        // 预算再小也至少给出第一条（宁缺勿滥：后面塞不下就截断）
        let text = render_threads(&threads, 30);
        assert!(text.starts_with("[记忆][线索]"), "{}", text);
        assert!(!text.contains('\n'), "预算只够一条时不该有第二条: {}", text);
    }

    #[test]
    fn alias_config_parses_tolerantly() {
        let pairs = parse_aliases("telegram:1=android:yy, wechat:2 = android:yy ;bad;  =x");
        assert_eq!(pairs.len(), 2, "{pairs:?}");
        assert_eq!(pairs[0], ("telegram:1".into(), "android:yy".into()));
        // 自指/空值一律丢掉，别把配置错误变成数据事故
        assert!(parse_aliases("a=a").is_empty());
    }

    #[test]
    fn merge_peer_moves_events_and_dedups() {
        let conn = sea();
        index_message(&conn, "tg:1", "user", "六月说过的话：想去冰岛看极光").unwrap();
        index_message(&conn, "tg:1", "user", "只有 telegram 才有的这句").unwrap();
        // 主身份也有同一句（两边同步过），合并时该去重
        index_message(&conn, "android:1", "user", "六月说过的话：想去冰岛看极光").unwrap();
        index_message(&conn, "android:1", "user", "手机上说的新话").unwrap();

        assert_eq!(merge_peer(&conn, "tg:1", "android:1").unwrap(), 1, "只搬不重复的那条");

        let under_canonical: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mem_events WHERE peer_id='android:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(under_canonical, 3, "去重后主身份下是三条");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM mem_events WHERE peer_id='tg:1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 0, "别名身份下不该有残留");

        // 倒排表也跟着走：用主身份能搜到只有 telegram 才说过的话
        assert!(!search(&conn, "android:1", "冰岛极光", 5).unwrap().is_empty());
        assert!(!search(&conn, "android:1", "telegram", 5).unwrap().is_empty());
        // 删重复行时 FTS 行要一起删，否则会留孤儿
        let (events, fts) = index_row_count(&conn).unwrap();
        assert_eq!(events, fts, "原文与倒排行数应一致");
    }

    #[test]
    fn merge_peer_is_idempotent_and_clears_derived() {
        let conn = sea();
        seed(
            &conn,
            &[
                ("2026-11-01 10:00:00", "user", "我昨天把旧笔记本拆了清理风扇"),
                ("2026-11-01 10:05:00", "assistant", "风扇积灰是不是厚得吓人"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();
        assert!(!scenes_since(&conn, "tg:1", None, 10).unwrap().is_empty());

        sync_aliases(&conn, &[("tg:1".into(), "android:1".into())]).unwrap();
        // 派生卡被清掉，等后台按合并后的原文重建
        let scenes: i64 = conn
            .query_row("SELECT COUNT(*) FROM mem_scenes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(scenes, 0);

        // 再跑一次是空操作（幂等，可以每次启动都调）
        assert_eq!(merge_peer(&conn, "tg:1", "android:1").unwrap(), 0);

        build_scenes(&conn, "android:1", 45, 80).unwrap();
        let rebuilt = scenes_since(&conn, "android:1", None, 10).unwrap();
        assert_eq!(rebuilt.len(), 1);
        assert!(rebuilt[0].summary.contains("笔记本"));
    }

    #[test]
    fn merge_accumulates_entities_and_edges() {
        let conn = sea();
        upsert_entities(&conn, "tg:1", &[("小美".into(), "person".into())]).unwrap();
        upsert_entities(
            &conn,
            "android:1",
            &[
                ("小美".into(), "person".into()),
                ("星巴克".into(), "place".into()),
            ],
        )
        .unwrap();

        merge_peer(&conn, "tg:1", "android:1").unwrap();

        let mentions: i64 = conn
            .query_row(
                "SELECT mentions FROM mem_entities WHERE peer_id='android:1' AND name='小美'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mentions, 2, "提及次数要累加而不是覆盖");
        let related = related_entities(&conn, "android:1", &["小美".to_string()], 5).unwrap();
        assert!(related.iter().any(|(n, _)| n == "星巴克"), "{related:?}");
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mem_entities WHERE peer_id='tg:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn resolve_peer_follows_chains_and_cycles() {
        let conn = sea();
        sync_aliases(
            &conn,
            &[("a".into(), "b".into()), ("b".into(), "c".into())],
        )
        .unwrap();
        assert_eq!(resolve_peer(&conn, "a"), "c");
        assert_eq!(resolve_peer(&conn, "c"), "c");
        assert_eq!(resolve_peer(&conn, "none"), "none");

        // 配成环也不能死循环
        sync_aliases(&conn, &[("x".into(), "y".into()), ("y".into(), "x".into())]).unwrap();
        let out = resolve_peer(&conn, "x");
        assert!(out == "x" || out == "y", "{out}");
    }

    #[test]
    fn backfill_writes_under_canonical_peer() {
        let conn = sea();
        sync_aliases(&conn, &[("tg:1".into(), "android:1".into())]).unwrap();

        // 造一个最小的 chat_history 库
        let path = std::env::temp_dir().join(format!(
            "bn_alias_backfill_{}_{}.db",
            std::process::id(),
            "a1"
        ));
        let _ = std::fs::remove_file(&path);
        {
            let src = Connection::open(&path).unwrap();
            src.execute_batch(
                "CREATE TABLE chat_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    role TEXT, content TEXT, peer_id TEXT,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
                );",
            )
            .unwrap();
            src.execute(
                "INSERT INTO chat_history (role, content, peer_id, created_at)
                 VALUES ('user', '六月的旧话也要归到主身份', 'tg:1', '2026-06-20 10:00:00')",
                [],
            )
            .unwrap();
        }

        let n = backfill_from_chat_history(&conn, path.to_str().unwrap(), 100).unwrap();
        assert_eq!(n, 1);

        let under_canonical: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mem_events WHERE peer_id='android:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(under_canonical, 1, "回灌也要走别名归一化，否则每次同步都复活旧身份");
        let under_alias: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mem_events WHERE peer_id='tg:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(under_alias, 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn generic_bigrams_do_not_link_unrelated_scenes() {
        let conn = sea();
        // 两段毫无关系的话，只有在「到底」这种虚词上重合。
        // 不做虚词黑名单的话，真实语料里 39 张卡有 13 张会这样被串成一条假线索。
        seed(
            &conn,
            &[
                ("2026-11-01 10:00:00", "user", "到底为什么总是这么晚才回我消息"),
                ("2026-11-01 10:02:00", "assistant", "刚才在忙别的事"),
                ("2026-11-02 10:00:00", "user", "到底该买哪个牌子的洗衣机好"),
                ("2026-11-02 10:02:00", "assistant", "先看你家阳台放不放得下"),
            ],
        );
        build_scenes(&conn, "tg:1", 45, 80).unwrap();
        assert_eq!(
            build_threads(&conn, "tg:1").unwrap(),
            0,
            "只共享「到底」这类虚词不该连线"
        );
    }
}

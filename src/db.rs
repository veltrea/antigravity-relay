use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::Path;

pub fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // 複数プロセスが同時起動した場合の BUSY 対策: 最大 5 秒待ってリトライ
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
    Ok(conn)
}

pub fn init(conn: &Connection) -> Result<()> {
    // 基本スキーマ（client カラムなしの旧DBでも通る）
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS raw_entries (
            id INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            date TEXT NOT NULL,
            time TEXT NOT NULL,
            type TEXT NOT NULL,
            tool_name TEXT,
            content TEXT NOT NULL,
            cwd TEXT,
            git_branch TEXT,
            created_at TEXT DEFAULT (datetime('now'))
        );

        CREATE INDEX IF NOT EXISTS idx_raw_session ON raw_entries(session_id);
        CREATE INDEX IF NOT EXISTS idx_raw_timestamp ON raw_entries(timestamp);
        CREATE INDEX IF NOT EXISTS idx_raw_date ON raw_entries(date);
        CREATE INDEX IF NOT EXISTS idx_raw_type ON raw_entries(type);

        CREATE VIRTUAL TABLE IF NOT EXISTS raw_entries_fts USING fts5(
            content, tool_name, session_id
        );

        CREATE TABLE IF NOT EXISTS sync_state (
            file_path TEXT PRIMARY KEY,
            last_offset INTEGER DEFAULT 0
        );
        ",
    )?;

    // マイグレーション: client カラムが存在しなければ追加（失敗は無視）
    let _ = conn.execute(
        "ALTER TABLE raw_entries ADD COLUMN client TEXT NOT NULL DEFAULT 'antigravity'",
        [],
    );

    // client カラム確定後にインデックスを作成
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_raw_client ON raw_entries(client)",
        [],
    );

    // workspace_map テーブル: session.json から得た conversation_id → workspace の対応
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS workspace_map (
            conversation_id TEXT PRIMARY KEY,
            workspace TEXT NOT NULL,
            started_at TEXT
        );
        ",
    )?;

    Ok(())
}

/// workspace_map に upsert する
pub fn upsert_workspace_map(
    conn: &Connection,
    conversation_id: &str,
    workspace: &str,
    started_at: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO workspace_map (conversation_id, workspace, started_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(conversation_id) DO UPDATE SET workspace=excluded.workspace, started_at=excluded.started_at",
        params![conversation_id, workspace, started_at],
    )?;
    Ok(())
}

/// workspace_map を使って raw_entries の cwd が NULL のものを一括補完する
pub fn apply_workspace_cwd(conn: &Connection) -> Result<u64> {
    let updated = conn.execute(
        "UPDATE raw_entries
         SET cwd = (SELECT workspace FROM workspace_map WHERE conversation_id = raw_entries.session_id)
         WHERE cwd IS NULL
           AND session_id IN (SELECT conversation_id FROM workspace_map)",
        [],
    )?;
    Ok(updated as u64)
}

pub fn reset(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        DROP TABLE IF EXISTS raw_entries_fts;
        DROP TABLE IF EXISTS raw_entries;
        DROP TABLE IF EXISTS sync_state;
        DROP TABLE IF EXISTS workspace_map;
        ",
    )?;
    init(conn)?;
    Ok(())
}

/// FTS インデックスを安全に再構築する（delete-all + rebuild）
pub fn rebuild_fts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        INSERT INTO raw_entries_fts(raw_entries_fts) VALUES('delete-all');
        INSERT INTO raw_entries_fts(rowid, content, tool_name, session_id)
            SELECT id, content, tool_name, session_id FROM raw_entries;
        ",
    )?;
    Ok(())
}

#[derive(Debug)]
pub struct RawEntry {
    pub id: i64,
    pub session_id: String,
    pub timestamp: String,
    pub date: String,
    pub time: String,
    pub entry_type: String,
    pub tool_name: Option<String>,
    pub content: String,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub client: String,
}

pub fn insert_entry(
    conn: &Connection,
    session_id: &str,
    timestamp: &str,
    date: &str,
    time: &str,
    entry_type: &str,
    tool_name: Option<&str>,
    content: &str,
    cwd: Option<&str>,
    git_branch: Option<&str>,
    client: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO raw_entries (session_id, timestamp, date, time, type, tool_name, content, cwd, git_branch, client)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            session_id, timestamp, date, time, entry_type, tool_name, content, cwd, git_branch, client
        ],
    )?;
    let id = conn.last_insert_rowid();

    // FTS に同期
    conn.execute(
        "INSERT INTO raw_entries_fts (rowid, content, tool_name, session_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![id, content, tool_name, session_id],
    )?;

    Ok(id)
}

pub fn get_sync_offset(conn: &Connection, file_path: &str) -> Result<i64> {
    let offset = conn
        .query_row(
            "SELECT last_offset FROM sync_state WHERE file_path = ?1",
            params![file_path],
            |row| row.get(0),
        )
        .unwrap_or(0i64);
    Ok(offset)
}

pub fn set_sync_offset(conn: &Connection, file_path: &str, offset: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_state (file_path, last_offset) VALUES (?1, ?2)
         ON CONFLICT(file_path) DO UPDATE SET last_offset = ?2",
        params![file_path, offset],
    )?;
    Ok(())
}

pub fn stats(conn: &Connection) -> Result<String> {
    let entry_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM raw_entries", [], |row| row.get(0))?;
    let session_count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT session_id) FROM raw_entries",
        [],
        |row| row.get(0),
    )?;
    let date_range: (Option<String>, Option<String>) = conn.query_row(
        "SELECT MIN(date), MAX(date) FROM raw_entries",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let sync_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM sync_state", [], |row| row.get(0))?;
    let min_date = date_range.0.unwrap_or_else(|| "(none)".to_string());
    let max_date = date_range.1.unwrap_or_else(|| "(none)".to_string());

    Ok(format!(
        "Entries:    {entry_count}\n\
         Sessions:   {session_count}\n\
         Date range: {min_date} .. {max_date}\n\
         Tracked files: {sync_count}"
    ))
}

/// FTS5クエリを正規化する。
/// ハイフンはFTS5で否定演算子として解釈されるため、単語間のハイフンをスペースに置き換える。
/// ユーザーが明示的にクォートした部分はそのまま通す。
pub(crate) fn normalize_fts_query(query: &str) -> String {
    // クォートされていない部分のハイフンをスペースに置き換える
    let mut result = String::with_capacity(query.len());
    let mut in_quote = false;
    let chars: Vec<char> = query.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '"' => {
                in_quote = !in_quote;
                result.push(c);
            }
            '-' if !in_quote => {
                // 単語の先頭の - (NOT演算子) は残す。単語間は空白に変換する
                let prev_is_word = i > 0 && chars[i - 1].is_alphanumeric();
                if prev_is_word {
                    result.push(' ');
                } else {
                    result.push(c);
                }
            }
            _ => result.push(c),
        }
    }
    result
}

pub fn search(
    conn: &Connection,
    query: &str,
    date: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
    entry_type: Option<&str>,
    session_id: Option<&str>,
    limit: i64,
    workspace: Option<&str>,
) -> Result<Vec<RawEntry>> {
    let trimmed = query.trim();
    let use_fts = !trimmed.is_empty() && trimmed != "*";

    let mut sql;
    let mut param_idx;
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    let mut conditions = Vec::new();

    if use_fts {
        sql = String::from(
            "SELECT r.id, r.session_id, r.timestamp, r.date, r.time, r.type,
                    r.tool_name, snippet(raw_entries_fts, 0, '>>','<<', '...', 40) as content,
                    r.cwd, r.git_branch, r.client
             FROM raw_entries_fts f
             JOIN raw_entries r ON r.id = f.rowid
             WHERE raw_entries_fts MATCH ?1",
        );
        // FTS5はハイフンを否定演算子として扱うため、単語間のハイフンをスペースに正規化する
        let fts_query = normalize_fts_query(trimmed);
        param_values.push(Box::new(fts_query));
        param_idx = 2;
    } else {
        sql = String::from(
            "SELECT id, session_id, timestamp, date, time, type,
                    tool_name, substr(content, 1, 200) as content,
                    cwd, git_branch, client
             FROM raw_entries
             WHERE 1=1",
        );
        param_idx = 1;
    }

    let col = |name: &str| -> String {
        if use_fts { format!("r.{name}") } else { name.to_string() }
    };

    if let Some(d) = date {
        conditions.push(format!("{} = ?{param_idx}", col("date")));
        param_values.push(Box::new(d.to_string()));
        param_idx += 1;
    }
    if let Some(df) = date_from {
        conditions.push(format!("{} >= ?{param_idx}", col("date")));
        param_values.push(Box::new(df.to_string()));
        param_idx += 1;
    }
    if let Some(dt) = date_to {
        conditions.push(format!("{} <= ?{param_idx}", col("date")));
        param_values.push(Box::new(dt.to_string()));
        param_idx += 1;
    }
    if let Some(t) = entry_type {
        conditions.push(format!("{} = ?{param_idx}", col("type")));
        param_values.push(Box::new(t.to_string()));
        param_idx += 1;
    }
    if let Some(s) = session_id {
        conditions.push(format!("{} = ?{param_idx}", col("session_id")));
        param_values.push(Box::new(s.to_string()));
        param_idx += 1;
    }
    if let Some(ws) = workspace {
        let escaped = ws.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        // cwd IS NULL のエントリも含める（BUG-009修正）
        // NULL LIKE anything は SQL では NULL（偽）になるため、明示的に OR cwd IS NULL を追加
        let cwd_col = col("cwd");
        conditions.push(format!(
            "({cwd_col} LIKE ?{param_idx} ESCAPE '\\' OR {cwd_col} IS NULL)"
        ));
        param_values.push(Box::new(format!("{escaped}%")));
        param_idx += 1;
    }

    for c in &conditions {
        sql.push_str(" AND ");
        sql.push_str(c);
    }
    sql.push_str(&format!(" ORDER BY {} DESC LIMIT ?{param_idx}", col("timestamp")));
    param_values.push(Box::new(limit));

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|b| b.as_ref()).collect();

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_ref.as_slice(), |row| {
        Ok(RawEntry {
            id: row.get(0)?,
            session_id: row.get(1)?,
            timestamp: row.get(2)?,
            date: row.get(3)?,
            time: row.get(4)?,
            entry_type: row.get(5)?,
            tool_name: row.get(6)?,
            content: row.get(7)?,
            cwd: row.get(8)?,
            git_branch: row.get(9)?,
            client: row.get::<_, Option<String>>(10)?.unwrap_or_else(|| "antigravity".to_string()),
        })
    })?;

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

// ============================================================
// Unit Tests
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup() -> Connection {
        let conn = Connection::open(":memory:").unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        init(&conn).unwrap();
        conn
    }

    fn insert_test(
        conn: &Connection,
        session_id: &str,
        date: &str,
        entry_type: &str,
        content: &str,
        cwd: Option<&str>,
    ) -> i64 {
        let timestamp = format!("{date}T00:00:00Z");
        insert_entry(
            conn, session_id, &timestamp, date, "00:00:00",
            entry_type, Some("test.resolved"), content, cwd, None, "antigravity",
        )
        .unwrap()
    }

    // --- normalize_fts_query ---

    #[test]
    fn test_fts_normalize_hyphen_between_words() {
        assert_eq!(normalize_fts_query("claude-code"), "claude code");
        assert_eq!(normalize_fts_query("foo-bar-baz"), "foo bar baz");
    }

    #[test]
    fn test_fts_normalize_not_operator_preserved() {
        assert_eq!(normalize_fts_query("-foo"), "-foo");
        assert_eq!(normalize_fts_query("bar -foo"), "bar -foo");
    }

    #[test]
    fn test_fts_normalize_quoted_hyphen_preserved() {
        assert_eq!(normalize_fts_query("\"claude-code\""), "\"claude-code\"");
    }

    // --- insert / get_entry ---

    #[test]
    fn test_insert_and_get_entry() {
        let conn = setup();
        let id = insert_test(&conn, "sess1", "2025-01-01", "artifact", "hello world", None);
        let e = get_entry(&conn, id).unwrap().unwrap();
        assert_eq!(e.content, "hello world");
        assert_eq!(e.session_id, "sess1");
        assert_eq!(e.client, "antigravity");
    }

    #[test]
    fn test_get_entry_not_found() {
        let conn = setup();
        assert!(get_entry(&conn, 99999).unwrap().is_none());
    }

    // --- search: FTS ---

    #[test]
    fn test_search_fts_hit() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "rust programming", None);
        insert_test(&conn, "s2", "2025-01-01", "artifact", "python scripting", None);
        let r = search(&conn, "rust", None, None, None, None, None, 10, None).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].session_id, "s1");
    }

    #[test]
    fn test_search_empty_query_returns_all() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "aaa", None);
        insert_test(&conn, "s2", "2025-01-01", "artifact", "bbb", None);
        assert_eq!(search(&conn, "", None, None, None, None, None, 100, None).unwrap().len(), 2);
    }

    #[test]
    fn test_search_wildcard_returns_all() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "aaa", None);
        insert_test(&conn, "s2", "2025-01-01", "artifact", "bbb", None);
        assert_eq!(search(&conn, "*", None, None, None, None, None, 100, None).unwrap().len(), 2);
    }

    // ハイフンが正規化されてFTS検索できること
    #[test]
    fn test_search_fts_hyphen_normalized() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "claude code editor", None);
        let r = search(&conn, "claude-code", None, None, None, None, None, 10, None).unwrap();
        assert_eq!(r.len(), 1, "ハイフン正規化後にFTSヒットすること");
    }

    // --- workspace filter (BUG-009) ---

    #[test]
    fn test_workspace_filter_match() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "x", Some("/proj"));
        let r = search(&conn, "", None, None, None, None, None, 10, Some("/proj")).unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn test_workspace_filter_no_match() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "x", Some("/other"));
        let r = search(&conn, "", None, None, None, None, None, 10, Some("/proj")).unwrap();
        assert_eq!(r.len(), 0);
    }

    // cwd=NULLはworkspaceフィルター時にも含まれる
    #[test]
    fn test_workspace_filter_null_cwd_included() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "null cwd", None);
        let r = search(&conn, "", None, None, None, None, None, 10, Some("/proj")).unwrap();
        assert_eq!(r.len(), 1, "cwd=NULLはworkspaceフィルターを通過すること");
    }

    // --- date filters ---

    #[test]
    fn test_search_date_exact() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "a", None);
        insert_test(&conn, "s2", "2025-01-02", "artifact", "b", None);
        let r = search(&conn, "", Some("2025-01-01"), None, None, None, None, 10, None).unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn test_search_date_range() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "a", None);
        insert_test(&conn, "s2", "2025-01-05", "artifact", "b", None);
        insert_test(&conn, "s3", "2025-01-10", "artifact", "c", None);
        let r = search(&conn, "", None, Some("2025-01-03"), Some("2025-01-07"), None, None, 10, None).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].date, "2025-01-05");
    }

    // --- type filter / limit ---

    #[test]
    fn test_search_type_filter() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "a", None);
        insert_test(&conn, "s1", "2025-01-01", "summary",  "b", None);
        let r = search(&conn, "", None, None, None, Some("summary"), None, 10, None).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].entry_type, "summary");
    }

    #[test]
    fn test_search_limit() {
        let conn = setup();
        for i in 0..5 {
            insert_test(&conn, &format!("s{i}"), "2025-01-01", "artifact", &i.to_string(), None);
        }
        assert_eq!(search(&conn, "", None, None, None, None, None, 3, None).unwrap().len(), 3);
    }

    // --- sync_state ---

    #[test]
    fn test_sync_offset_default_zero() {
        let conn = setup();
        assert_eq!(get_sync_offset(&conn, "/none").unwrap(), 0);
    }

    #[test]
    fn test_sync_offset_upsert() {
        let conn = setup();
        set_sync_offset(&conn, "/f", 1000).unwrap();
        assert_eq!(get_sync_offset(&conn, "/f").unwrap(), 1000);
        set_sync_offset(&conn, "/f", 2000).unwrap();
        assert_eq!(get_sync_offset(&conn, "/f").unwrap(), 2000);
    }

    // --- list_sessions ---

    #[test]
    fn test_list_sessions_grouping() {
        let conn = setup();
        insert_test(&conn, "A", "2025-01-01", "artifact", "1", None);
        insert_test(&conn, "A", "2025-01-01", "artifact", "2", None);
        insert_test(&conn, "B", "2025-01-01", "artifact", "3", None);
        let sessions = list_sessions(&conn, None, 10, None).unwrap();
        assert_eq!(sessions.len(), 2);
        let a = sessions.iter().find(|(s, ..)| s == "A").unwrap();
        assert_eq!(a.4, 2);
    }

    #[test]
    fn test_list_sessions_workspace_filter() {
        let conn = setup();
        insert_test(&conn, "A", "2025-01-01", "artifact", "a", Some("/proj/foo"));
        insert_test(&conn, "B", "2025-01-01", "artifact", "b", Some("/proj/bar"));
        let s = list_sessions(&conn, None, 10, Some("/proj/foo")).unwrap();
        assert!(s.iter().all(|(sid, ..)| sid != "B"));
    }

    // --- get_session_entries ---

    #[test]
    fn test_session_entries_default_user_assistant_only() {
        let conn = setup();
        insert_test(&conn, "sess", "2025-01-01", "user",     "u", None);
        insert_test(&conn, "sess", "2025-01-01", "assistant","a", None);
        insert_test(&conn, "sess", "2025-01-01", "artifact", "x", None);
        let e = get_session_entries(&conn, "sess", None, 100).unwrap();
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn test_session_entries_explicit_type() {
        let conn = setup();
        insert_test(&conn, "sess", "2025-01-01", "user",    "u", None);
        insert_test(&conn, "sess", "2025-01-01", "artifact","a", None);
        let e = get_session_entries(&conn, "sess", Some("artifact"), 100).unwrap();
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn test_session_entries_multi_type() {
        let conn = setup();
        insert_test(&conn, "sess", "2025-01-01", "user",    "u", None);
        insert_test(&conn, "sess", "2025-01-01", "summary", "s", None);
        insert_test(&conn, "sess", "2025-01-01", "artifact","a", None);
        let e = get_session_entries(&conn, "sess", Some("user,summary"), 100).unwrap();
        assert_eq!(e.len(), 2);
    }

    // --- stats / reset ---

    #[test]
    fn test_stats_counts() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "a", None);
        insert_test(&conn, "s1", "2025-01-02", "artifact", "b", None);
        insert_test(&conn, "s2", "2025-01-03", "artifact", "c", None);
        let s = stats(&conn).unwrap();
        assert!(s.contains("Entries:    3"), "エントリ数3");
        assert!(s.contains("Sessions:   2"), "セッション数2");
        assert!(s.contains("2025-01-01 .. 2025-01-03"), "日付範囲");
    }

    #[test]
    fn test_reset_clears_all() {
        let conn = setup();
        insert_test(&conn, "s1", "2025-01-01", "artifact", "data", None);
        set_sync_offset(&conn, "/f.resolved", 100).unwrap();
        reset(&conn).unwrap();
        let c: i64 = conn.query_row("SELECT COUNT(*) FROM raw_entries", [], |r| r.get(0)).unwrap();
        assert_eq!(c, 0);
        assert_eq!(get_sync_offset(&conn, "/f.resolved").unwrap(), 0);
    }
}

pub fn get_entry(conn: &Connection, id: i64) -> Result<Option<RawEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, timestamp, date, time, type, tool_name, content, cwd, git_branch, client
         FROM raw_entries WHERE id = ?1",
    )?;
    let entry = stmt
        .query_row(params![id], |row| {
            Ok(RawEntry {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                date: row.get(3)?,
                time: row.get(4)?,
                entry_type: row.get(5)?,
                tool_name: row.get(6)?,
                content: row.get(7)?,
                cwd: row.get(8)?,
                git_branch: row.get(9)?,
                client: row.get::<_, Option<String>>(10)?.unwrap_or_else(|| "antigravity".to_string()),
            })
        })
        .ok();
    Ok(entry)
}

pub fn list_sessions(
    conn: &Connection,
    date: Option<&str>,
    limit: i64,
    workspace: Option<&str>,
) -> Result<Vec<(String, String, String, String, i64)>> {
    let mut conditions: Vec<String> = Vec::new();
    let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    let mut idx = 1usize;

    if let Some(d) = date {
        conditions.push(format!("date = ?{idx}"));
        params_vec.push(Box::new(d.to_string()));
        idx += 1;
    }
    if let Some(ws) = workspace {
        let escaped = ws.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        // cwd IS NULL のエントリも含める（BUG-009修正）
        conditions.push(format!("(cwd LIKE ?{idx} ESCAPE '\\' OR cwd IS NULL)"));
        params_vec.push(Box::new(format!("{escaped}%")));
        idx += 1;
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };

    let sql = format!(
        "SELECT session_id, MIN(timestamp), MAX(timestamp), date, COUNT(*)
         FROM raw_entries {where_clause}
         GROUP BY session_id ORDER BY MIN(timestamp) DESC LIMIT ?{idx}"
    );
    params_vec.push(Box::new(limit));

    let (sql, params_vec) = (sql, params_vec);

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = params_vec.iter().map(|b| b.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_ref.as_slice(), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;

    let mut sessions = Vec::new();
    for row in rows {
        sessions.push(row?);
    }
    Ok(sessions)
}

pub fn get_session_entries(
    conn: &Connection,
    session_id: &str,
    entry_type: Option<&str>,
    limit: i64,
) -> Result<Vec<RawEntry>> {
    let (sql, params_vec): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = if let Some(t) = entry_type {
        let types: Vec<&str> = t.split(',').collect();
        let placeholders: Vec<String> = (0..types.len()).map(|i| format!("?{}", i + 2)).collect();
        let mut pv: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(session_id.to_string())];
        for ty in &types {
            pv.push(Box::new(ty.trim().to_string()));
        }
        let limit_idx = pv.len() + 1;
        pv.push(Box::new(limit));
        (
            format!(
                "SELECT id, session_id, timestamp, date, time, type, tool_name,
                        substr(content, 1, 200) as content, cwd, git_branch, client
                 FROM raw_entries WHERE session_id = ?1 AND type IN ({})
                 ORDER BY timestamp ASC LIMIT ?{limit_idx}",
                placeholders.join(", ")
            ),
            pv,
        )
    } else {
        (
            "SELECT id, session_id, timestamp, date, time, type, tool_name,
                    substr(content, 1, 200) as content, cwd, git_branch, client
             FROM raw_entries WHERE session_id = ?1 AND type IN ('user', 'assistant')
             ORDER BY timestamp ASC LIMIT ?2"
                .to_string(),
            vec![Box::new(session_id.to_string()), Box::new(limit)],
        )
    };

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = params_vec.iter().map(|b| b.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_ref.as_slice(), |row| {
        Ok(RawEntry {
            id: row.get(0)?,
            session_id: row.get(1)?,
            timestamp: row.get(2)?,
            date: row.get(3)?,
            time: row.get(4)?,
            entry_type: row.get(5)?,
            tool_name: row.get(6)?,
            content: row.get(7)?,
            cwd: row.get(8)?,
            git_branch: row.get(9)?,
            client: row.get::<_, Option<String>>(10)?.unwrap_or_else(|| "antigravity".to_string()),
        })
    })?;

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

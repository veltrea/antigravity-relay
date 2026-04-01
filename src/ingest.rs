use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;
use walkdir::WalkDir;

use crate::db;

/// ワークスペース内の .antigravity-relay/session.json を読んで workspace_map に登録する
/// walkdir を使って最大 5 段まで探索し、~/Library 等のシステムディレクトリは除外する
pub fn load_workspace_sessions(conn: &Connection, workspace_roots: &[String]) -> Result<u64> {
    let mut count = 0u64;

    // システムディレクトリのスキップリスト（macOS のホームディレクトリ直下など）
    let skip_dirs: &[&str] = &["Library", ".Trash", "Applications", "Music", "Pictures", "Movies",
                                "node_modules", ".git", "target", "__pycache__", ".venv"];

    for root in workspace_roots {
        let expanded = shellexpand::tilde(root);
        let root_path = std::path::PathBuf::from(expanded.as_ref());

        if !root_path.exists() {
            continue;
        }

        for entry in WalkDir::new(&root_path)
            .max_depth(5)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| {
                // ファイルはすべて通す（次のブロックで session.json だけ処理）
                if !e.file_type().is_dir() {
                    return true;
                }
                // ルート（depth=0）は必ず通す
                if e.depth() == 0 {
                    return true;
                }
                if let Some(name) = e.file_name().to_str() {
                    // 明示的スキップリスト
                    if skip_dirs.contains(&name) {
                        return false;
                    }
                    // .antigravity-relay 以外の隠しディレクトリは depth>=2 からスキップ
                    // depth=1 はワークスペース直下なのでスキップしない
                    if e.depth() >= 2 && name.starts_with('.') && name != ".antigravity-relay" {
                        return false;
                    }
                }
                true
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            // session.json のみ対象
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.file_name() != "session.json" {
                continue;
            }
            // 親ディレクトリが .antigravity-relay であること
            let is_in_ar_dir = entry.path().parent()
                .and_then(|p| p.file_name())
                .map(|n| n == ".antigravity-relay")
                .unwrap_or(false);
            if !is_in_ar_dir {
                continue;
            }

            let content = match std::fs::read_to_string(entry.path()) {
                Ok(s) => s,
                Err(_) => continue,
            };

            let json: serde_json::Value = match serde_json::from_str(&content) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let conversation_id = match json.get("conversation_id").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };

            let workspace = match json.get("workspace").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };

            let started_at = json.get("started_at").and_then(|v| v.as_str()).map(|s| s.to_string());

            eprintln!("antigravity-relay: found session.json={} conv={conversation_id}", entry.path().display());
            db::upsert_workspace_map(conn, &conversation_id, &workspace, started_at.as_deref())?;
            count += 1;
        }
    }

    Ok(count)
}

/// content の最大保存サイズ (bytes)
const MAX_CONTENT_SIZE: usize = 50_000;

/// ディレクトリ配下の .resolved アーティファクトを全部取り込み
pub fn ingest_dir(conn: &mut Connection, dir: &Path) -> Result<u64> {
    let mut total = 0u64;

    // .resolved アーティファクトの取り込み
    let resolved_pattern = format!("{}/**/*.resolved*", dir.to_string_lossy());
    for entry in glob::glob(&resolved_pattern)? {
        let path = entry?;
        let count = ingest_artifact_file(conn, &path, Some(dir))?;
        if count > 0 {
            eprintln!("  {} (artifact updated)", path.display());
        }
        total += count;
    }

    Ok(total)
}

/// 全プロジェクトを取り込み
pub fn sync_all(conn: &mut Connection, workspace_roots: &[String]) -> Result<u64> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?;
    let mut total = 0;

    // 1. session.json を走査して workspace_map を更新
    let ws_count = load_workspace_sessions(conn, workspace_roots)?;
    if ws_count > 0 {
        eprintln!("  {} workspace session(s) loaded", ws_count);
    }

    // 2. .resolved アーティファクトを取り込み
    let gemini_dir = home.join(".gemini").join("antigravity").join("brain");
    if gemini_dir.exists() {
        total += ingest_dir(conn, &gemini_dir)?;
    }

    // 3. cwd が NULL のエントリを workspace_map で補完
    let updated = db::apply_workspace_cwd(conn)?;
    if updated > 0 {
        eprintln!("  {} entries updated with workspace cwd", updated);
    }

    Ok(total)
}

/// アーティファクト (.resolved) ファイルを取り込み
/// base_dir: brain/ のルートディレクトリ。指定時は brain/<UUID>/... の UUID を session_id に使う
pub fn ingest_artifact_file(conn: &mut Connection, path: &Path, base_dir: Option<&Path>) -> Result<u64> {
    let path_str = path.to_string_lossy().to_string();
    let last_mtime = db::get_sync_offset(conn, &path_str)?;

    let metadata = std::fs::metadata(path)?;
    let current_mtime = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;

    if current_mtime <= last_mtime {
        return Ok(0);
    }

    let content = std::fs::read_to_string(path)?;
    let content = if content.len() > MAX_CONTENT_SIZE {
        let safe_end = truncate_at_char_boundary(&content, MAX_CONTENT_SIZE);
        format!("{}... [truncated, {} bytes]", &content[..safe_end], content.len())
    } else {
        content
    };

    if content.trim().is_empty() {
        return Ok(0);
    }

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown").to_string();

    // base_dir が指定されている場合は brain/<UUID>/... の UUID を session_id として使う
    // 例: brain/abc-123/artifacts/task.md.resolved → "abc-123"
    //     brain/abc-123/task.md.resolved           → "abc-123"
    let session_id = if let Some(base) = base_dir {
        path.strip_prefix(base)
            .ok()
            .and_then(|rel| rel.components().next())
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("unknown")
            .to_string()
    } else {
        path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("unknown").to_string()
    };

    let now = chrono::Utc::now();
    let timestamp = now.to_rfc3339();
    let date = now.format("%Y-%m-%d").to_string();
    let time = now.format("%H:%M:%S").to_string();

    let tx = conn.transaction()?;
    db::insert_entry(
        &tx,
        &session_id,
        &timestamp,
        &date,
        &time,
        "artifact",
        Some(&file_name),
        &content,
        None,
        None,
        "antigravity",
    )?;
    db::set_sync_offset(&tx, &path_str, current_mtime)?;
    tx.commit()?;

    Ok(1)
}



/// マルチバイト文字の境界を壊さないように切り詰め位置を返す
fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}



/// sync_state の状態表示
pub fn sync_status(conn: &Connection) -> Result<String> {
    let mut stmt = conn.prepare("SELECT file_path, last_offset FROM sync_state ORDER BY file_path")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;

    let mut output = String::from("Tracked files:\n");
    for row in rows {
        let (path, last_mtime) = row?;
        // ファイルの現在のmtimeを取得して比較する（サイズではなく時刻で判定）
        let current_mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(-1);
        let status = if current_mtime < 0 {
            "file missing".to_string()
        } else if current_mtime <= last_mtime {
            "up to date".to_string()
        } else {
            "modified (pending ingest)".to_string()  // 変更あり＝次回インジェストが必要
        };
        output.push_str(&format!("  {path}\n    last_mtime: {last_mtime}, {status}\n"));
    }
    Ok(output)
}

/// sync_state リセット
pub fn sync_reset(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM sync_state", [])?;
    Ok(())
}

// ============================================================
// Unit Tests
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::Connection;
    use std::io::Write;

    fn setup_db() -> Connection {
        let conn = Connection::open(":memory:").unwrap();
        db::init(&conn).unwrap();
        conn
    }

    // テスト用の一時ファイルを作成して(path, mtime)を返すヘルパー
    fn make_temp_file(content: &str) -> (tempfile::NamedTempFile, i64) {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(f, "{content}").unwrap();
        f.flush().unwrap();
        let mtime = std::fs::metadata(f.path())
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        (f, mtime)
    }

    // ----------------------------------------------------------------
    // truncate_at_char_boundary
    // ----------------------------------------------------------------

    // ASCII文字は境界がずれない
    #[test]
    fn test_truncate_ascii() {
        let s = "hello world";
        assert_eq!(truncate_at_char_boundary(s, 5), 5);
    }

    // max_bytes >= len はlenを返す
    #[test]
    fn test_truncate_larger_than_string() {
        let s = "abc";
        assert_eq!(truncate_at_char_boundary(s, 100), 3);
    }

    // マルチバイト文字(日本語)の境界を壊さない
    #[test]
    fn test_truncate_multibyte_boundary_safe() {
        let s = "あいうえお"; // 各文字3バイト, 計15バイト
        // 4バイト目はUTF-8境界外 → 3まで戻る
        let end = truncate_at_char_boundary(s, 4);
        assert!(s.is_char_boundary(end), "切り詰め位置がchar境界上にあること");
        assert_eq!(&s[..end], "あ");
    }

    // ----------------------------------------------------------------
    // ingest_artifact_file
    // ----------------------------------------------------------------

    // 新規ファイルは取り込まれる
    #[test]
    fn test_ingest_new_file() {
        let mut conn = setup_db();
        let (f, _mtime) = make_temp_file("some artifact content");
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 1, "新規ファイルは1件取り込まれること");
    }

    // 同一mtimeなら再取り込みしない（冪等性）
    #[test]
    fn test_ingest_idempotent_same_mtime() {
        let mut conn = setup_db();
        let (f, mtime) = make_temp_file("artifact content");
        // 先にsync_offsetをmtimeに設定して「取り込み済み」にする
        db::set_sync_offset(&conn, &f.path().to_string_lossy(), mtime).unwrap();
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 0, "同一mtimeは再取り込みしないこと");
    }

    // sync_offsetが古い(mtime-1)なら再取り込みされる
    #[test]
    fn test_ingest_old_offset_reingest() {
        let mut conn = setup_db();
        let (f, mtime) = make_temp_file("artifact content");
        // 過去のmtimeをoffsetとして設定
        db::set_sync_offset(&conn, &f.path().to_string_lossy(), mtime - 1).unwrap();
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 1, "古いoffsetのファイルは再取り込みされること");
    }

    // 空ファイルは取り込まない
    #[test]
    fn test_ingest_empty_file_skipped() {
        let mut conn = setup_db();
        let (f, _) = make_temp_file("");
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 0, "空ファイルは取り込まないこと");
    }

    // 空白のみのファイルは取り込まない
    #[test]
    fn test_ingest_whitespace_only_skipped() {
        let mut conn = setup_db();
        let (f, _) = make_temp_file("   \n\t  ");
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 0, "空白のみのファイルは取り込まないこと");
    }

    // 50000バイト超はtruncateされること
    #[test]
    fn test_ingest_large_file_truncated() {
        let mut conn = setup_db();
        let big_content = "x".repeat(60_000);
        let (f, _) = make_temp_file(&big_content);
        let count = ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        assert_eq!(count, 1);
        // search() は content を substr(200) で切るので get_entry() でフルコンテンツを確認する
        let entries = db::search(&conn, "", None, None, None, None, None, 1, None).unwrap();
        assert!(!entries.is_empty());
        let full = db::get_entry(&conn, entries[0].id).unwrap().unwrap();
        assert!(
            full.content.contains("[truncated,"),
            "大きいファイルは[truncated,...]を含むこと"
        );
    }

    // 取り込み後にsync_offsetが更新されること
    #[test]
    fn test_ingest_updates_sync_offset() {
        let mut conn = setup_db();
        let (f, mtime) = make_temp_file("content");
        ingest_artifact_file(&mut conn, f.path(), None).unwrap();
        let offset = db::get_sync_offset(&conn, &f.path().to_string_lossy()).unwrap();
        assert_eq!(offset, mtime, "取り込み後にsync_offsetがmtimeに更新されること");
    }

    // session_idは親ディレクトリ名から取得されること
    #[test]
    fn test_ingest_session_id_from_parent_dir() {
        let mut conn = setup_db();
        // 一時ディレクトリ内にファイルを作る
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.resolved");
        std::fs::write(&file_path, "artifact data").unwrap();
        ingest_artifact_file(&mut conn, &file_path, None).unwrap();
        let entries = db::search(&conn, "", None, None, None, None, None, 1, None).unwrap();
        assert!(!entries.is_empty());
        // session_idはdirの名前（tempdir名）になること
        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(entries[0].session_id, dir_name);
    }

    // ----------------------------------------------------------------
    // sync_status
    // ----------------------------------------------------------------

    // 取り込み済み(up to date)の表示
    #[test]
    fn test_sync_status_up_to_date() {
        let mut conn = setup_db();
        let (f, mtime) = make_temp_file("x");
        db::set_sync_offset(&conn, &f.path().to_string_lossy(), mtime).unwrap();
        let status = sync_status(&conn).unwrap();
        assert!(status.contains("up to date"), "up to dateが表示されること: {status}");
    }

    // 変更あり(pending)の表示
    #[test]
    fn test_sync_status_modified() {
        let mut conn = setup_db();
        let (f, mtime) = make_temp_file("x");
        // mtimeより古いoffsetを登録
        db::set_sync_offset(&conn, &f.path().to_string_lossy(), mtime - 100).unwrap();
        let status = sync_status(&conn).unwrap();
        assert!(status.contains("modified (pending ingest)"), "pendingが表示されること: {status}");
    }

    // ファイルが消えた場合の表示
    #[test]
    fn test_sync_status_file_missing() {
        let conn = setup_db();
        db::set_sync_offset(&conn, "/nonexistent/ghost.resolved", 1000).unwrap();
        let status = sync_status(&conn).unwrap();
        assert!(status.contains("file missing"), "file missingが表示されること: {status}");
    }

    // ----------------------------------------------------------------
    // load_workspace_sessions
    // ----------------------------------------------------------------

    // session.json を含む一時ディレクトリ構造を作り、workspace_map に取り込めること
    #[test]
    fn test_load_workspace_sessions_finds_session_json() {
        let conn = setup_db();
        // tmp/ws1/.antigravity-relay/session.json を作成
        let tmp = tempfile::tempdir().unwrap();
        let ws1 = tmp.path().join("ws1");
        let ar_dir = ws1.join(".antigravity-relay");
        std::fs::create_dir_all(&ar_dir).unwrap();
        let session_json = ar_dir.join("session.json");
        std::fs::write(&session_json, r#"{"conversation_id":"test-conv-1","workspace":"/tmp/ws1","started_at":"2026-01-01T00:00:00Z"}"#).unwrap();
        println!("tmpdir: {}", tmp.path().display());
        println!("session_json: {}", session_json.display());
        println!("exists: {}", session_json.exists());

        let roots = vec![tmp.path().to_string_lossy().to_string()];
        println!("roots: {roots:?}");
        let count = load_workspace_sessions(&conn, &roots).unwrap();
        assert_eq!(count, 1, "1件のsession.jsonが取り込まれること: count={count}");

        // workspace_map に登録されていること
        let mut stmt = conn.prepare("SELECT conversation_id, workspace FROM workspace_map WHERE conversation_id = 'test-conv-1'").unwrap();
        let rows: Vec<(String, String)> = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
            .filter_map(|r| r.ok()).collect();
        assert_eq!(rows.len(), 1, "workspace_mapに1件登録されていること");
        assert_eq!(rows[0].0, "test-conv-1");
        assert_eq!(rows[0].1, "/tmp/ws1");
    }

    // last_mtimeの値が表示される（バイトオフセットでないこと）
    #[test]
    fn test_sync_status_shows_mtime_not_bytes() {
        let conn = setup_db();
        db::set_sync_offset(&conn, "/nonexistent/ghost.resolved", 1748000000).unwrap();
        let status = sync_status(&conn).unwrap();
        // "bytes pending" が含まれないこと（旧バグの再発防止）
        assert!(!status.contains("bytes pending"), "バイト計算の誤表示が出ないこと: {status}");
        // "last_mtime:" が含まれること
        assert!(status.contains("last_mtime:"), "last_mtimeラベルが表示されること: {status}");
    }
}

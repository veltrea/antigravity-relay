use anyhow::Result;
use axum::{extract::State, routing::{get, post}, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, atomic::{AtomicI32, Ordering}};
use tokio::sync::Mutex;

use crate::{client::DEFAULT_PORT, config::Config, db, ingest};

#[derive(Clone)]
struct AppState {
    conn: Arc<Mutex<rusqlite::Connection>>,
    /// 接続中の serve プロセス数
    client_count: Arc<AtomicI32>,
}

#[derive(Deserialize)]
struct ToolRequest {
    name: String,
    arguments: Value,
    workspace: Option<String>,
    client: Option<String>,
    cross_scope_allowed: Option<bool>,
}

#[derive(Serialize)]
struct ToolResponse {
    content: String,
    is_error: bool,
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    version: String,
    binary_mtime: u64,
    client_count: i32,
}

fn port_file_path() -> std::path::PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".antigravity-relay").join("server.port")
}

fn current_binary_mtime() -> u64 {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.metadata().ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn any_serve_alive() -> bool {
    // "serve" を引数に持つプロセスを検出。
    // "server" は "serve" を含むため pgrep -f では誤検出する。
    // ps の出力で行末または空白で終わる "serve" を正確に検索する。
    std::process::Command::new("sh")
        .args(["-c", "ps -eo args | grep -qE 'antigravity-relay.* serve( |$)'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[tokio::main]
pub async fn run() -> Result<()> {
    let port = DEFAULT_PORT;

    // すでに起動中なら終了
    if let Ok(resp) = reqwest::get(format!("http://127.0.0.1:{port}/health")).await {
        if resp.status().is_success() {
            eprintln!("antigravity-relay server: already running on port {port}, exiting.");
            return Ok(());
        }
    }

    let db_path = Config::db_path();
    let conn = db::open(&db_path)?;
    db::init(&conn)?;

    let cfg = Config::load().unwrap_or_default();
    let client_count = Arc::new(AtomicI32::new(0));

    let state = AppState {
        conn: Arc::new(Mutex::new(conn)),
        client_count: client_count.clone(),
    };

    // ポートファイルを書き出す（listenより前に書くことで serve 側のポーリングが成功する）
    let pf = port_file_path();
    std::fs::create_dir_all(pf.parent().unwrap()).ok();
    std::fs::write(&pf, port.to_string()).ok();

    eprintln!("antigravity-relay server: listening on 127.0.0.1:{port}");

    // バックグラウンド sync（30秒ごと）+ 起動直後に1回 + pgrep 安全網
    let bg_state = state.clone();
    let workspace_roots = cfg.workspace_roots.clone();
    tokio::spawn(async move {
        let mut idle_ticks = 0u32;
        let mut first_tick = true;
        loop {
            if first_tick {
                // 起動直後は少し待ってから初回 sync（ポートbind完了を待つ）
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                first_tick = false;
            } else {
                tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
            }

            // .resolved スキャン
            {
                let mut conn = bg_state.conn.lock().await;
                if let Err(e) = ingest::sync_all(&mut conn, &workspace_roots) {
                    eprintln!("antigravity-relay server: background sync error: {e}");
                }
            }

            // pgrep 安全網: serve プロセスの実態と client_count を同期させる
            let mut count = bg_state.client_count.load(Ordering::Relaxed);
            let serve_alive = any_serve_alive();

            if count > 0 && !serve_alive {
                // カウントが残っているのに serve がいない → リセット
                eprintln!("antigravity-relay server: no serve processes found by pgrep, resetting count");
                bg_state.client_count.store(0, Ordering::Relaxed);
                count = 0;
            }

            // 自動終了ロジック: serve が存在せずカウントも 0 なら idle カウントアップ
            // idle_ticks >= 2 = 約60秒（初回ティックは0.5秒後）で終了
            // 万一誤終了しても serve 側の call_tool が自動起動するので問題なし
            if count == 0 && !serve_alive {
                idle_ticks += 1;
                eprintln!(
                    "antigravity-relay server: idle ({idle_ticks}/2) client_count={count} serve_alive={serve_alive}"
                );
                if idle_ticks >= 2 {
                    eprintln!("antigravity-relay server: no clients for ~60s, shutting down");
                    std::fs::remove_file(port_file_path()).ok();
                    std::process::exit(0);
                }
            } else {
                idle_ticks = 0;
                eprintln!(
                    "antigravity-relay server: client_count={count} serve_alive={serve_alive}"
                );
            }
        }
    });

    let app = Router::new()
        .route("/health",     get(health_handler))
        .route("/register",   post(register_handler))
        .route("/deregister", post(deregister_handler))
        .route("/tool",       post(tool_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        binary_mtime: current_binary_mtime(),
        client_count: state.client_count.load(Ordering::Relaxed),
    })
}

async fn register_handler(State(state): State<AppState>) -> Json<Value> {
    let count = state.client_count.fetch_add(1, Ordering::Relaxed) + 1;
    eprintln!("antigravity-relay server: serve registered (count={count})");
    Json(json!({ "client_count": count }))
}

async fn deregister_handler(State(state): State<AppState>) -> Json<Value> {
    let count = state.client_count.fetch_sub(1, Ordering::Relaxed) - 1;
    let count = count.max(0);
    state.client_count.store(count, Ordering::Relaxed);
    eprintln!("antigravity-relay server: serve deregistered (count={count})");
    Json(json!({ "client_count": count }))
}

async fn tool_handler(
    State(state): State<AppState>,
    Json(req): Json<ToolRequest>,
) -> Json<ToolResponse> {
    let mut conn = state.conn.lock().await;

    let cfg = Config::load().unwrap_or_default();
    if let Err(e) = ingest::load_workspace_sessions(&conn, &cfg.workspace_roots) {
        eprintln!("antigravity-relay server: workspace sync error: {e}");
    }

    let result = handle_tool(
        &mut conn,
        &req.name,
        &req.arguments,
        req.workspace.as_deref(),
        req.client.as_deref().unwrap_or("unknown"),
        req.cross_scope_allowed.unwrap_or(false),
    );

    match result {
        Ok(content) => Json(ToolResponse { content, is_error: false }),
        Err(e) => Json(ToolResponse {
            content: format!("Error: {e}"),
            is_error: true,
        }),
    }
}

fn handle_tool(
    conn: &mut rusqlite::Connection,
    tool_name: &str,
    args: &Value,
    workspace: Option<&str>,
    client: &str,
    cross_scope_allowed: bool,
) -> Result<String> {
    let ws_filter = if cross_scope_allowed { None } else { workspace };

    match tool_name {
        "memory_search" => {
            let query = args.get("query").and_then(|q| q.as_str()).unwrap_or("");
            let date = args.get("date").and_then(|d| d.as_str());
            let date_from = args.get("date_from").and_then(|d| d.as_str());
            let date_to = args.get("date_to").and_then(|d| d.as_str());
            let entry_type = args.get("type").and_then(|t| t.as_str());
            let session_id = args.get("session_id").and_then(|s| s.as_str());
            let limit = args
                .get("limit")
                .and_then(|l| l.as_i64().or_else(|| l.as_f64().map(|f| f as i64)))
                .unwrap_or(20);

            let entries = db::search(
                conn, query, date, date_from, date_to, entry_type, session_id, limit, ws_filter,
            )?;
            Ok(serde_json::to_string_pretty(&format_entries(&entries))?)
        }

        "memory_get_entry" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(0);
            match db::get_entry(conn, id)? {
                Some(e) => Ok(serde_json::to_string_pretty(&json!({
                    "id": e.id, "session_id": e.session_id,
                    "timestamp": e.timestamp, "date": e.date, "time": e.time,
                    "type": e.entry_type, "tool_name": e.tool_name,
                    "content": e.content, "cwd": e.cwd,
                    "git_branch": e.git_branch, "client": e.client,
                }))?),
                None => Ok(format!("No entry found with id: {id}")),
            }
        }

        "memory_list_sessions" => {
            let date = args.get("date").and_then(|d| d.as_str());
            let limit = args
                .get("limit")
                .and_then(|l| l.as_i64().or_else(|| l.as_f64().map(|f| f as i64)))
                .unwrap_or(10);
            let sessions = db::list_sessions(conn, date, limit, ws_filter)?;
            let result: Vec<Value> = sessions
                .iter()
                .map(|(sid, first, last, date, count)| json!({
                    "session_id": sid, "first_timestamp": first,
                    "last_timestamp": last, "date": date, "entry_count": count,
                }))
                .collect();
            Ok(serde_json::to_string_pretty(&result)?)
        }

        "memory_get_session" => {
            let session_id = args.get("session_id").and_then(|s| s.as_str()).unwrap_or("");
            let entry_type = args.get("type").and_then(|t| t.as_str());
            let limit = args
                .get("limit")
                .and_then(|l| l.as_i64().or_else(|| l.as_f64().map(|f| f as i64)))
                .unwrap_or(50);
            let entries = db::get_session_entries(conn, session_id, entry_type, limit)?;
            let result: Vec<Value> = entries
                .iter()
                .map(|e| json!({
                    "id": e.id, "timestamp": e.timestamp, "time": e.time,
                    "type": e.entry_type, "tool_name": e.tool_name, "content": e.content,
                }))
                .collect();
            Ok(serde_json::to_string_pretty(&result)?)
        }

        "memory_record_summary" => {
            let summary = args.get("summary").and_then(|s| s.as_str()).unwrap_or("");
            if summary.is_empty() {
                anyhow::bail!("summary parameter is required");
            }
            let session_id = args
                .get("session_id")
                .and_then(|s| s.as_str())
                .unwrap_or("agent-summary");
            let tags = args.get("tags").and_then(|t| t.as_str()).unwrap_or("");

            if session_id != "agent-summary" {
                if let Some(ws) = workspace {
                    let now_iso = chrono::Utc::now().to_rfc3339();
                    db::upsert_workspace_map(conn, session_id, ws, Some(&now_iso))?;
                }
            }

            let content = if tags.is_empty() {
                summary.to_string()
            } else {
                format!("[Tags: {}]\n{}", tags, summary)
            };

            let now = chrono::Utc::now();
            let timestamp = now.to_rfc3339();
            let date = now.format("%Y-%m-%d").to_string();
            let time = now.format("%H:%M:%S").to_string();

            let tx = conn.transaction()?;
            let id = db::insert_entry(
                &tx, session_id, &timestamp, &date, &time,
                "summary", Some("skill_hook"), &content,
                None, None, client,
            )?;
            tx.commit()?;

            Ok(json!({
                "status": "success",
                "id": id,
                "message": format!("Successfully recorded summary with ID {}", id)
            }).to_string())
        }

        "memory_write_session" => {
            let conversation_id = args
                .get("conversation_id")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            if conversation_id.is_empty() {
                anyhow::bail!("conversation_id is required");
            }
            let ws_from_args = args.get("workspace").and_then(|s| s.as_str());
            let ws = ws_from_args
                .or(workspace)
                .ok_or_else(|| anyhow::anyhow!(
                    "workspace is required. Pass it as a tool argument: workspace=\"/your/workspace/path\""
                ))?;

            let now_iso = chrono::Utc::now().to_rfc3339();
            let started_at = args
                .get("started_at")
                .and_then(|s| s.as_str())
                .unwrap_or(&now_iso);

            db::upsert_workspace_map(conn, conversation_id, ws, Some(started_at))?;

            let dir = std::path::Path::new(ws).join(".antigravity-relay");
            let session_json = serde_json::to_string_pretty(&json!({
                "conversation_id": conversation_id,
                "workspace": ws,
                "started_at": started_at,
            }))?;
            if let Err(e) = std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(dir.join("session.json"), &session_json))
            {
                eprintln!("antigravity-relay server: session.json write skipped: {e}");
            }

            eprintln!("antigravity-relay server: session registered. id={conversation_id} workspace={ws}");

            Ok(json!({
                "status": "success",
                "conversation_id": conversation_id,
                "workspace": ws,
                "message": "Session registered and session.json written."
            }).to_string())
        }

        _ => anyhow::bail!("Unknown tool: {tool_name}"),
    }
}

fn format_entries(entries: &[db::RawEntry]) -> Vec<Value> {
    entries
        .iter()
        .map(|e| json!({
            "id": e.id, "session_id": e.session_id,
            "timestamp": e.timestamp, "date": e.date, "time": e.time,
            "type": e.entry_type, "tool_name": e.tool_name,
            "content": e.content, "cwd": e.cwd,
            "git_branch": e.git_branch, "client": e.client,
        }))
        .collect()
}

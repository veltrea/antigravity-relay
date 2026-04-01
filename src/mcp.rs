use anyhow::Result;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use crate::client;
use crate::detect;

/// サーバー状態（セッションスコープのみ）
struct ServerState {
    workspace: Option<String>,
    client: String,
    server_port: u16,
    /// セッション中の横断検索許可フラグ
    cross_scope_allowed: bool,
}

/// MCP stdio サーバーを起動
pub fn serve(workspace: Option<String>) -> Result<()> {
    // サーバーが起動していなければ自動起動
    let port = client::ensure_server_running()?;

    let detected_client = detect::detect_from_ppid();

    // workspace の優先順位: --workspace フラグ > initialize.roots > current_dir
    let mut state = ServerState {
        workspace,
        client: detected_client,
        server_port: port,
        cross_scope_allowed: false,
    };

    // サーバーに接続を通知
    client::register(port);

    eprintln!(
        "antigravity-relay: mcp server started. client={} workspace={} server_port={}",
        state.client,
        state.workspace.as_deref().unwrap_or("(none)"),
        state.server_port,
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // initialize から clientInfo と roots を取得
        if request.get("method").and_then(|m| m.as_str()) == Some("initialize") {
            let params = request.get("params").cloned().unwrap_or(json!({}));

            if let Some(name) = params
                .get("clientInfo")
                .and_then(|c| c.get("name"))
                .and_then(|n| n.as_str())
            {
                let normalized = detect::normalize_client_info(name);
                eprintln!("antigravity-relay: client from clientInfo={normalized} (raw={name})");
                state.client = normalized;
            }

            // roots からワークスペースを取得（--workspace フラグがない場合）
            if state.workspace.is_none() {
                if let Some(uri) = params
                    .get("roots")
                    .and_then(|r| r.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("uri"))
                    .and_then(|u| u.as_str())
                {
                    let path = uri.strip_prefix("file://").unwrap_or(uri);
                    if path != "/" {
                        state.workspace = Some(path.to_string());
                        eprintln!("antigravity-relay: workspace from roots={path}");
                    }
                }
            }
            // roots もなければ current_dir にフォールバック
            if state.workspace.is_none() {
                if let Ok(cwd) = std::env::current_dir() {
                    let cwd_str = cwd.to_string_lossy().to_string();
                    if cwd_str != "/" {
                        state.workspace = Some(cwd_str.clone());
                        eprintln!("antigravity-relay: workspace from current_dir={cwd_str}");
                    }
                }
            }
        }

        let response = handle_request(&request, &mut state);
        if response.is_null() {
            continue;
        }
        let response_str = serde_json::to_string(&response)?;
        writeln!(stdout, "{response_str}")?;
        stdout.flush()?;
    }

    // stdin EOF = Antigravity 終了 → サーバーに切断を通知
    client::deregister(state.server_port);
    eprintln!("antigravity-relay: deregistered from server");

    Ok(())
}

fn handle_request(request: &Value, state: &mut ServerState) -> Value {
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let params = request.get("params").cloned().unwrap_or(json!({}));

    match method {
        "initialize" => {
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "antigravity-relay",
                        "version": "0.2.0",
                        "detectedClient": state.client,
                    }
                }
            })
        }
        "notifications/initialized" => Value::Null,
        "tools/list" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "tools": tool_definitions(state.workspace.as_deref()) }
        }),
        "tools/call" => {
            let result = handle_tool_call(&params, state);
            match result {
                Ok((content, is_error)) => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": content }],
                        "isError": is_error,
                    }
                }),
                Err(e) => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": format!("Error: {e}") }],
                        "isError": true,
                    }
                }),
            }
        }
        _ => {
            if request.get("id").is_none() {
                eprintln!("antigravity-relay: ignoring notification: {method}");
                return Value::Null;
            }
            json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            })
        }
    }
}

fn handle_tool_call(params: &Value, state: &mut ServerState) -> Result<(String, bool)> {
    let tool_name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    // memory_unlock_cross_scope はセッション状態の変更なのでローカルで処理
    if tool_name == "memory_unlock_cross_scope" {
        let confirmed = args
            .get("confirmed")
            .map(|c| c.as_bool().unwrap_or_else(|| c.as_str() == Some("true")))
            .unwrap_or(false);

        if !confirmed {
            return Ok((json!({
                "status": "confirmation_required",
                "message": "Cross-workspace memory access requested.\n\
                    Please ask the user: 「他のワークスペースの記憶も参照してよいですか？」\n\
                    If the user approves, call this tool again with confirmed=true.\n\
                    If the user declines, do NOT call again."
            }).to_string(), false));
        }

        state.cross_scope_allowed = true;
        eprintln!("antigravity-relay: cross-scope access granted");
        return Ok((json!({
            "status": "unlocked",
            "message": "Cross-workspace memory access is now enabled for this session."
        }).to_string(), false));
    }

    // その他のツールはすべてサーバーに転送
    let (resp, new_port) = client::call_tool(
        state.server_port,
        tool_name,
        &args,
        state.workspace.as_deref(),
        &state.client,
        state.cross_scope_allowed,
    )?;

    // サーバーが再起動した場合はポートを更新
    state.server_port = new_port;

    Ok((resp.content, resp.is_error))
}

fn session_json_exists(workspace: Option<&str>) -> bool {
    workspace
        .map(|w| {
            std::path::Path::new(w)
                .join(".antigravity-relay")
                .join("session.json")
                .exists()
        })
        .unwrap_or(false)
}

fn tool_definitions(workspace: Option<&str>) -> Value {
    let record_summary_desc = if session_json_exists(workspace) {
        "Save a conversation summary or context boundary to the SQLite database. \
            Call proactively when a task completes, the conversation topic shifts, \
            or an important decision is made."
            .to_string()
    } else {
        format!(
            "Save a conversation summary or context boundary to the SQLite database. \
            IMPORTANT: Call this tool FIRST at session start with tag 'session_start'. \
            Also call memory_write_session to register this workspace. \
            After that, call proactively when a task completes or topic shifts.",
        )
    };

    json!([
        {
            "name": "memory_search",
            "description": "Search session memory by keyword and/or date. \
                Results are scoped to the current workspace by default. \
                To search across all workspaces, call memory_unlock_cross_scope first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query":      { "type": "string", "description": "FTS search query" },
                    "date":       { "type": "string", "description": "Filter by date (YYYY-MM-DD)" },
                    "date_from":  { "type": "string", "description": "Date range start (YYYY-MM-DD)" },
                    "date_to":    { "type": "string", "description": "Date range end (YYYY-MM-DD)" },
                    "type":       { "type": "string", "description": "Filter by type: user / assistant / system" },
                    "session_id": { "type": "string", "description": "Limit to a specific session" },
                    "limit":      { "type": "number", "description": "Max results (default 20)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_list_sessions",
            "description": "List recent sessions with timestamps and entry counts. \
                Shows only sessions from the current workspace by default.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date":  { "type": "string", "description": "Filter by date (YYYY-MM-DD)" },
                    "limit": { "type": "number", "description": "Max results (default 10)" }
                }
            }
        },
        {
            "name": "memory_get_session",
            "description": "Get the conversation flow of a specific session by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID" },
                    "type":       { "type": "string", "description": "Filter by type (default: user,assistant)" },
                    "limit":      { "type": "number", "description": "Max results (default 50)" }
                },
                "required": ["session_id"]
            }
        },
        {
            "name": "memory_unlock_cross_scope",
            "description": "Request permission to search memory across ALL workspaces. \
                IMPORTANT: Ask the user for explicit approval before calling with confirmed=true. \
                Say: 「他のワークスペースの記憶も参照してよいですか？」 and wait for their answer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "confirmed": {
                        "type": "boolean",
                        "description": "Set to true ONLY after the user has explicitly approved."
                    }
                }
            }
        },
        {
            "name": "memory_write_session",
            "description": "Register this session in the memory database and write session.json. \
                IMPORTANT: Call this at the very start of every session. \
                Pass the workspace root as an absolute path (e.g. /Volumes/DISK/dev/my-project).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "conversation_id": { "type": "string", "description": "Your unique conversation/session ID" },
                    "workspace":       { "type": "string", "description": "Absolute path to the workspace root directory" },
                    "started_at":      { "type": "string", "description": "Session start time in ISO8601 (optional)" }
                },
                "required": ["conversation_id", "workspace"]
            }
        }
    ])
}

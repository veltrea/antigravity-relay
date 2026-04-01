use anyhow::Result;
use serde_json::{json, Value};

pub const DEFAULT_PORT: u16 = 54321;

fn port_file_path() -> std::path::PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".antigravity-relay").join("server.port")
}

pub fn read_server_port() -> u16 {
    std::fs::read_to_string(port_file_path())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

fn health_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/health")
}

fn tool_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/tool")
}

/// 自分自身のバイナリの更新時刻（UNIX秒）
fn self_binary_mtime() -> u64 {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.metadata().ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// サーバーの health を取得。失敗時は None
fn get_health(port: u16) -> Option<Value> {
    reqwest::blocking::get(health_url(port))
        .ok()?
        .json::<Value>()
        .ok()
}

pub fn is_server_alive(port: u16) -> bool {
    get_health(port).is_some()
}

/// サーバーが古ければ停止して新バイナリで再起動する
fn restart_if_stale(port: u16) -> bool {
    let health = match get_health(port) {
        Some(h) => h,
        None => return false,
    };

    let server_mtime = health
        .get("binary_mtime")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let my_mtime = self_binary_mtime();

    if my_mtime > server_mtime {
        eprintln!("antigravity-relay: binary updated, restarting server...");
        // 古いサーバーを停止
        let _ = std::process::Command::new("pkill")
            .args(["-f", "antigravity-relay.*server"])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(500));
        return true; // 再起動が必要
    }
    false
}

/// サーバーが起動していなければ自動起動し、ポートを返す
pub fn ensure_server_running() -> Result<u16> {
    let port = read_server_port();

    // サーバーが動いていてバイナリも最新なら即返す
    if is_server_alive(port) && !restart_if_stale(port) {
        return Ok(port);
    }

    // サーバーをデタッチ起動
    let exe = std::env::current_exe()?;
    std::process::Command::new(&exe)
        .arg("server")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    eprintln!("antigravity-relay: starting server...");

    // 最大 5 秒待機
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let p = read_server_port();
        if is_server_alive(p) {
            eprintln!("antigravity-relay: server ready on port {p}");
            return Ok(p);
        }
    }

    anyhow::bail!("antigravity-relay server did not start within 5 seconds")
}

pub fn register(port: u16) {
    let _ = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{port}/register"))
        .send();
}

pub fn deregister(port: u16) {
    let _ = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{port}/deregister"))
        .send();
}

pub struct ToolResponse {
    pub content: String,
    pub is_error: bool,
}

fn do_call_tool(
    port: u16,
    name: &str,
    arguments: &Value,
    workspace: Option<&str>,
    client: &str,
    cross_scope_allowed: bool,
) -> Result<ToolResponse> {
    let body = json!({
        "name": name,
        "arguments": arguments,
        "workspace": workspace,
        "client": client,
        "cross_scope_allowed": cross_scope_allowed,
    });

    let resp = reqwest::blocking::Client::new()
        .post(tool_url(port))
        .json(&body)
        .timeout(std::time::Duration::from_secs(30))
        .send()?
        .json::<Value>()?;

    let content = resp
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let is_error = resp
        .get("is_error")
        .and_then(|e| e.as_bool())
        .unwrap_or(false);

    Ok(ToolResponse { content, is_error })
}

/// ツール呼び出しをサーバーに転送する。
/// 失敗時はサーバーを再起動して 1 回リトライする。
pub fn call_tool(
    port: u16,
    name: &str,
    arguments: &Value,
    workspace: Option<&str>,
    client: &str,
    cross_scope_allowed: bool,
) -> Result<(ToolResponse, u16)> {
    match do_call_tool(port, name, arguments, workspace, client, cross_scope_allowed) {
        Ok(resp) => Ok((resp, port)),
        Err(e) => {
            // サーバーが落ちていたら再起動して再試行
            eprintln!("antigravity-relay: server call failed ({e}), restarting server...");
            let new_port = ensure_server_running()?;
            register(new_port);
            let resp = do_call_tool(new_port, name, arguments, workspace, client, cross_scope_allowed)?;
            Ok((resp, new_port))
        }
    }
}

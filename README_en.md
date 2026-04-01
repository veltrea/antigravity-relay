# antigravity-relay

A Rust-based MCP server that accumulates session memory from Google Antigravity (a VS Code fork IDE) into SQLite, providing cross-session memory via MCP tools.

---

## Architecture

```
Antigravity (Multiple Workspaces)
  │
  ├── serve process (WS1) ─┐
  ├── serve process (WS2) ─┼─→ server process (localhost:54321)
  └── serve process (WS3) ─┘         │
                                   SQLite
                              (~/.antigravity-relay/memory.db)
```

- **server**: A resident process dedicated to writing to SQLite. It scans `.resolved` files every 30 seconds to accumulate memory. It starts automatically when `serve` is executed, if it is not already running.
- **serve**: An MCP stdio server. A thin proxy that simply forwards tool calls to the `server` via HTTP. It does not interact with the database directly.

### Why this architecture?

During testing with multiple workspaces open simultaneously, starting Antigravity caused a massive parallel launch of MCP `serve` processes. This led to a sudden surge of write requests to SQLite, repeatedly triggering BUSY errors.

The first instinct upon seeing the BUSY errors was to implement a fire-and-forget mechanism for write operations. Since `serve` runs as a subprocess of Antigravity, blocking to wait for database processing risked causing MCP timeouts on the Antigravity side, which we wanted to avoid.

However, moving the database operations to a single `server` process naturally eliminated the cascade of retries caused by BUSY errors, yielding sufficient response times without needing to implement fire-and-forget.

If Antigravity evolves to accelerate multi-agent operations, the frequency of concurrent write requests from multiple agents will increase, potentially resurfacing the issue. At that point, the architecture would need to transition so that the `server` immediately returns an acknowledgment and processes DB writes asynchronously via a queue. We acknowledge this as a potential future challenge, but the separation of `server`/`serve` already accommodates this structural flexibility.

---

## Installation

```bash
cargo build --release

# Copy to a directory in your PATH (optional)
cp target/release/antigravity-relay-dev /usr/local/bin/antigravity-relay
```

### Antigravity MCP Configuration

Add the following to `~/.gemini/antigravity/mcp_config.json`:

```json
{
  "mcpServers": {
    "antigravity-relay": {
      "command": "/usr/local/bin/antigravity-relay",
      "args": ["serve"]
    }
  }
}
```

### GEMINI.md Configuration

Add the following to `~/.gemini/GEMINI.md`. Antigravity will then automatically register the memory at the start of each session:

```markdown
## Utilizing antigravity-relay (Session Memory MCP)

### Mandatory First Step on Session Start (Highest Priority)

When a new conversation starts, call `memory_write_session` as the very first action:

memory_write_session(
  conversation_id: "<your conversation ID>",
  workspace: "<absolute path to current workspace>",
  started_at: "<current ISO8601 timestamp>"
)

### When to use

- **At the start of a conversation:** After `memory_write_session`, use `memory_search` to review the user's recent working context.
- **When the user says "last time," "previously," "earlier," or "continue":** Reference past sessions to restore context.
- **To understand project background:** Use `memory_search` with relevant keywords.

### Available Tools

- `memory_write_session`: Must be called at the start of a session (registers workspace).
- `memory_search`: Full-text search of past conversations by keyword (used most frequently).
- `memory_list_sessions`: Displays a list of recent sessions.
- `memory_get_session`: Retrieves the conversation flow of a specific session.
- `memory_unlock_cross_scope`: Requests permission to search across all workspaces (ask user first).
```

---

## MCP Tools

Tools exposed to the AI:

| Tool | Description |
|---|---|
| `memory_write_session` | Called at session start. Registers the workspace and writes `session.json` in one go. |
| `memory_search` | Full-text search of past conversations by keyword. Scoped to the current workspace by default. |
| `memory_list_sessions` | Displays a list of recent sessions. |
| `memory_get_session` | Retrieves the conversation flow of a specific session. |
| `memory_unlock_cross_scope` | Allows cross-workspace search upon user approval. |

---

## CLI Commands

### Database Management

```bash
antigravity-relay db stats          # Statistics (count, date range)
antigravity-relay db reset          # Delete all data and recreate (prompts for confirmation)
antigravity-relay db reset -y       # Skip confirmation (for scripts)
antigravity-relay db vacuum         # VACUUM (defragmentation)
antigravity-relay db rebuild-fts    # Rebuild full-text search index (if search breaks)
```

> Note: Running `db reset` while the server is active will result in an error. Stop it first using `pkill -f 'antigravity-relay.*server'`.

### Session & Entry Operations

```bash
antigravity-relay list --limit 20                # List sessions
antigravity-relay get <id>                       # Get full text of a single entry by ID
antigravity-relay export <session_id>            # Export session to Markdown
antigravity-relay export --date 2026-04-01       # Export by specific date
antigravity-relay record "Summary text" --session <id>  # Manually record a summary
```

### Sync & Ingestion

```bash
antigravity-relay sync run          # Scan and ingest .resolved files immediately
antigravity-relay sync status       # Display tracking status of files
antigravity-relay sync reset        # Reset sync offset (re-ingest all files)
antigravity-relay ingest <path>     # Manually ingest a file or directory
```

### Server Management

```bash
antigravity-relay server            # Start background server
                                    # (Usually unnecessary as `serve` starts it automatically)
```

### Debugging

```bash
# Test MCP tools directly from CLI
antigravity-relay tool memory_search --query "keyword"
antigravity-relay tool memory_list_sessions

# Raw SQL
antigravity-relay query "SELECT * FROM workspace_map"
antigravity-relay query "SELECT COUNT(*) FROM raw_entries"
```

---

## Configuration File

`~/.antigravity-relay/config.json`:

```json
{
  "retention_days": 30,
  "archive_dir": "~/.antigravity-relay/archive",
  "workspace_roots": ["~", "/Volumes/DISK/dev"]
}
```

| Key | Description | Default |
|---|---|---|
| `retention_days` | Entries older than this many days are archived. | 30 |
| `archive_dir` | Directory for archives. | `~/.antigravity-relay/archive` |
| `workspace_roots` | Root directories to search for `.resolved` and `session.json` files. | `["~"]` |

---

## Data Flow

```
Antigravity chat execution
  │
  └─→ .resolved files are written
        (~/.gemini/antigravity/brain/<UUID>/artifacts/)
              │
              ↓ (Scanned by server every 30 seconds)
           SQLite (raw_entries table)
              │
`memory_write_session` is called upon session start
  └─→ Registers UUID ↔ workspace path in workspace_map
              │
              ↓
`memory_search` → Returns results filtered by workspace
```

---

## Project Structure

```
src/
  main.rs      — CLI entry point, subcommand definitions
  server.rs    — HTTP server (SQLite owner, tool handler, 30s background sync)
  client.rs    — HTTP client (serve → server proxy, server auto-start)
  mcp.rs       — MCP stdio server (thin proxy)
  db.rs        — SQLite wrapper, FTS management
  ingest.rs    — .resolved file ingestion, session.json reading
  config.rs    — Configuration management
  export.rs    — Markdown export
  detect.rs    — Client auto-detection (identifies Antigravity from ppid)
```

---

## Troubleshooting

| Symptom | Cause | Solution |
|---|---|---|
| `server did not start within 5 seconds` | In older versions, `sync_all` executed before port binding. | Update to the latest binary and restart Antigravity. |
| `workspace is /` | An old binary remains holding steady as an orphan process. | Kill all processes with `pkill -f antigravity-relay` and restart. |
| `Cannot write session.json` | Workspace is on a read-only file system. | Memory search works fine as DB registration succeeds. |
| Full-text search breaks | FTS table inconsistency. | Run `antigravity-relay db rebuild-fts`. |
| `db reset` throws error | Server is running. | Stop process using `pkill -f 'antigravity-relay.*server'`, then run. |

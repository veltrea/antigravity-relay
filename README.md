# antigravity-relay

Google Antigravity（VS Code フォーク IDE）のセッション記憶を SQLite に蓄積し、MCP ツール経由でクロスセッション記憶を提供する Rust 製 MCP サーバー。

---

## アーキテクチャ

```
Antigravity (複数ワークスペース)
  │
  ├── serve プロセス (WS1) ─┐
  ├── serve プロセス (WS2) ─┼─→ server プロセス (localhost:54321)
  └── serve プロセス (WS3) ─┘         │
                                   SQLite
                              (~/.antigravity-relay/memory.db)
```

- **server**: SQLite への書き込みを一手に担う常駐プロセス。30秒ごとに `.resolved` ファイルをスキャンして記憶を蓄積する。`serve` の起動時に未起動であれば自動で立ち上がる
- **serve**: MCP stdio サーバー。ツール呼び出しを `server` に HTTP 転送するだけの thin proxy。DB に直接触れない

### なぜこの構造か

開発中に複数のワークスペースを同時に開いた状態でテストしたところ、Antigravity の起動時に大量の MCP serve プロセスが一斉に立ち上がり、SQLite への書き込みが瞬間的に集中して BUSY エラーが頻発した。

BUSY エラーを目にしたとき最初に思いついた解決策は、書き込み操作の fire-and-forget 化だった。serve が Antigravity のサブプロセスとして動いている都合上、DB 処理の完了を待ち続けると Antigravity 側から MCP タイムアウトが発生するリスクがあり、それを断ち切るためだ。

しかし実際には、server 化によって「BUSY エラーによるリトライの連鎖」そのものが解消され、fire-and-forget を実装するまでもなく十分な応答速度が得られた。

Antigravity がマルチエージェント動作を高速化していく方向に進んだ場合、複数エージェントが同時に書き込みを要求する頻度が上がり、再び問題になる可能性がある。その際は server が受付確認を即時返却して DB 書き込みを非同期キューで処理する構成への移行が必要になる。現時点では潜在的な課題として認識しつつ、server/serve 分離の構造がその対応余地を持っている。

---

## インストール

```bash
cargo build --release

# パスの通った場所にコピー（任意）
cp target/release/antigravity-relay-dev /usr/local/bin/antigravity-relay
```

### Antigravity MCP 設定

`~/.gemini/antigravity/mcp_config.json` に追加：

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

### GEMINI.md の設定

`~/.gemini/GEMINI.md` に以下を追加。Antigravity がセッション開始時に自動的に記憶を登録するようになる：

```markdown
## antigravity-relay（セッションメモリ MCP）の活用

### セッション開始時に必ず実行すること（最優先）

新しい会話が始まったら、最初のアクションとして memory_write_session を呼び出す：

memory_write_session(
  conversation_id: "<自分のconversation ID>",
  workspace: "<現在のワークスペースのフルパス（絶対パス）>",
  started_at: "<現在のISO8601タイムスタンプ>"
)

### いつ使うべきか
- 会話の冒頭: memory_write_session の後、memory_search でユーザーの最近の作業コンテキストを確認する
- ユーザーが「前回」「以前」「さっき」「続き」などと言った時: 過去のセッションを参照して文脈を復元する
- プロジェクトの背景を知りたい時: 関連キーワードで memory_search する

### 使えるツール
- memory_write_session: セッション開始時に必ず呼ぶ（ワークスペース登録）
- memory_search: キーワードで過去の会話を全文検索（最も頻繁に使う）
- memory_list_sessions: 最近のセッション一覧を表示
- memory_get_session: 特定セッションの会話フローを取得
- memory_unlock_cross_scope: 他ワークスペースの記憶も参照したい時（ユーザーに確認してから使う）
```

---

## MCP ツール一覧

AI に公開しているツール。

| ツール | 説明 |
|---|---|
| `memory_write_session` | セッション開始時に呼ぶ。ワークスペース登録と session.json 書き出しを一括処理 |
| `memory_search` | キーワードで過去の会話を全文検索。デフォルトは現在のワークスペースにスコープ |
| `memory_list_sessions` | 最近のセッション一覧を表示 |
| `memory_get_session` | 特定セッションの会話フローを取得 |
| `memory_unlock_cross_scope` | ユーザーの承認を得て全ワークスペース横断検索を許可 |

---

## CLI コマンド

### データベース管理

```bash
antigravity-relay db stats          # 統計情報（件数・日付範囲）
antigravity-relay db reset          # 全データ削除して再作成（確認プロンプトあり）
antigravity-relay db reset -y       # 確認スキップ（スクリプト用）
antigravity-relay db vacuum         # VACUUM（断片化解消）
antigravity-relay db rebuild-fts    # 全文検索インデックスを再構築（検索が壊れた時）
```

> `db reset` はサーバー稼働中に実行するとエラーになる。先に `pkill -f 'antigravity-relay.*server'` で停止すること。

### セッション・エントリ操作

```bash
antigravity-relay list --limit 20                # セッション一覧
antigravity-relay get <id>                       # ID 指定で1エントリの全文を取得
antigravity-relay export <session_id>            # セッションを Markdown にエクスポート
antigravity-relay export --date 2026-04-01       # 日付指定エクスポート
antigravity-relay record "要約テキスト" --session <id>  # サマリーを手動記録
```

### 同期・取り込み

```bash
antigravity-relay sync run          # .resolved ファイルを今すぐスキャン・取り込み
antigravity-relay sync status       # 追跡中ファイルの状態を表示
antigravity-relay sync reset        # sync オフセットをリセット（全ファイルを再取り込み）
antigravity-relay ingest <path>     # ファイルまたはディレクトリを手動取り込み
```

### サーバー管理

```bash
antigravity-relay server            # バックグラウンドサーバーを起動
                                    # （serve が自動起動するため通常は不要）
```

### デバッグ

```bash
# MCP ツールを CLI から直接試す
antigravity-relay tool memory_search --query "キーワード"
antigravity-relay tool memory_list_sessions

# 生 SQL
antigravity-relay query "SELECT * FROM workspace_map"
antigravity-relay query "SELECT COUNT(*) FROM raw_entries"
```

---

## 設定ファイル

`~/.antigravity-relay/config.json`:

```json
{
  "retention_days": 30,
  "archive_dir": "~/.antigravity-relay/archive",
  "workspace_roots": ["~", "/Volumes/DISK/dev"]
}
```

| キー | 説明 | デフォルト |
|---|---|---|
| `retention_days` | この日数以前のエントリをアーカイブ対象にする | 30 |
| `archive_dir` | アーカイブ先ディレクトリ | `~/.antigravity-relay/archive` |
| `workspace_roots` | `.resolved` と `session.json` を探すルートディレクトリ | `["~"]` |

---

## データフロー

```
Antigravity がチャットを実行
  │
  └─→ .resolved ファイルが書き出される
        (~/.gemini/antigravity/brain/<UUID>/artifacts/)
              │
              ↓（30秒ごとに server がスキャン）
           SQLite (raw_entries テーブル)
              │
セッション開始時に memory_write_session が呼ばれる
  └─→ workspace_map に UUID ↔ ワークスペースパス を登録
              │
              ↓
memory_search → ワークスペースでフィルタされた結果を返す
```

---

## ファイル構成

```
src/
  main.rs      — CLI エントリポイント・サブコマンド定義
  server.rs    — HTTP サーバー（SQLite 所有者・ツール処理・30秒バックグラウンド sync）
  client.rs    — HTTP クライアント（serve → server 転送・サーバー自動起動）
  mcp.rs       — MCP stdio サーバー（thin proxy）
  db.rs        — SQLite ラッパー・FTS 管理
  ingest.rs    — .resolved ファイル取り込み・session.json 読み込み
  config.rs    — 設定管理
  export.rs    — Markdown エクスポート
  detect.rs    — クライアント自動検出（ppid から Antigravity を識別）
```

---

## トラブルシューティング

| 症状 | 原因 | 対処 |
|---|---|---|
| `server did not start within 5 seconds` | 旧バージョンでは sync_all がポートbindより先に実行されていた | 最新バイナリにアップデート後 Antigravity を再起動 |
| `workspace が / になる` | 旧バイナリが orphan プロセスとして残っている | `pkill -f antigravity-relay` で全プロセスを落として再起動 |
| `session.json が書けない` | ワークスペースが読み取り専用ファイルシステム上にある | DB 登録は成功するため記憶検索は機能する |
| 全文検索が壊れた | FTS テーブルの不整合 | `antigravity-relay db rebuild-fts` |
| `db reset` がエラー | サーバーが起動中 | `pkill -f 'antigravity-relay.*server'` 後に実行 |

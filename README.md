# Software Tycoon CLI (`st`)

AIエージェント・スクリプト操作前提のターミナル放置・開発工場経営シミュレーション（Rust 製シングルバイナリ）。

> **注意**: このリポジトリはコンセプト実証（PoC）を目的としたものであり、本番利用は想定していません。
> 実装やアイデアにピンときた方は、ぜひ自由にコピー・改変・発展させてください（MIT ライセンス）。

バックグラウンドデーモン（`st daemon`）が Unix ドメインソケット上でゲーム状態を管理し、CLI / TUI / 自作スクリプト / MCP サーバーのすべてが単一デーモンを共有します。

詳細な設計仕様は [DESIGN.md](./DESIGN.md) を参照してください。

---

## ビルド・インストール

Rust ツールチェーン（Edition 2024 対応）が必要です。

```bash
cargo build --release
```

生成バイナリ: `target/release/st`

開発時の直接実行:

```bash
cargo run -- --help
```

---

## クイックスタート

1. **デーモンを起動**（別ターミナルまたはバックグラウンド）

```bash
st daemon
```

デフォルトでは以下のパスを使用します。
- Unix ソケット: `~/.local/share/software-tycoon/st.sock`
- SQLite DB (WAL モード): `~/.local/share/software-tycoon/state.db`

2. **TUI ダッシュボードを起動**

```bash
st tui
```

3. **CLI から操作（別ターミナル）**

```bash
st status
st status --json
st commit
st buy 01_linter 1
```

---

## CLI コマンド一覧

グローバルオプション:
- `--socket <PATH>`: Unix ドメインソケットパスを上書き
- `--json`: 機械可読 JSON（`events --stream` では NDJSON）で出力

| コマンド | 説明 |
| :--- | :--- |
| `st daemon [--db <PATH>] [--mcp-port <PORT>]` | バックグラウンドで工場を稼働させるデーモンを起動（`--mcp-port` 指定時は `http://127.0.0.1:<PORT>/mcp` も同時公開） |
| `st tui` | パイプライン監視・累計出荷数グラフ・手動操作用 TUI を起動 |
| `st mcp` | AI エージェント向け MCP サーバー（stdio JSON-RPC 2.0）を起動 |
| `st status` | 出荷数、SpS、部品（実効出力/容量含む）、アップグレード、障害状況を表示 |
| `st history [--limit <N>]` | 経過時間ごとの累計出荷数・SpS・障害件数の時系列履歴を表示 |
| `st commit [--count <N>]` | 手動コミットして出荷（利用可能なレート制限トークンを最大 `count` 消費） |
| `st buy <id> [count]` | 部品を購入（`count` 省略時は `1`） |
| `st upgrade <id>` | アップグレードを購入 |
| `st hotfix <incident_id> <action>` | 発生中のインシデントに対処（`clear_cache` / `rollback` / `rerun_tests`） |
| `st events --stream` | SSE（Server-Sent Events）でリアルタイムイベントを購読 |

---

## TUI キー操作 (`st tui`)

| キー | 動作 |
| :--- | :--- |
| `Space` / `c` | 手動コミット（出荷） |
| `Tab` / `Shift+Tab` | パネル切替 |
| `1` / `2` / `3` | `[1] Components` / `[2] Upgrades` / `[3] Incidents` へ直接フォーカス |
| `j` / `k` / `↑` / `↓` | 項目選択 |
| `h` / `l` / `←` / `→` | インシデント対処アクション切替 |
| `b` / `Enter` | 選択中の部品・アップグレード購入、またはインシデント対処実行 |
| `r` | 状態を即時再取得 |
| `q` / `Esc` / `Ctrl+C` | 終了（ターミナル状態を自動復帰） |

---

## MCP サーバー (`st mcp` / `st daemon --mcp-port`)

MCP は **stdio**（`st mcp`）と **Streamable HTTP**（`st daemon --mcp-port <PORT>`）の両方に対応しています。

### 設定例（Streamable HTTP: daemon と同時起動）

```bash
st daemon --mcp-port 3847
```

```json
{
  "mcpServers": {
    "software-tycoon": {
      "url": "http://127.0.0.1:3847/mcp"
    }
  }
}
```

### 設定例（stdio: 別プロセスで起動）

```json
{
  "mcpServers": {
    "software-tycoon": {
      "command": "/path/to/software-tycoon-cli/target/release/st",
      "args": ["mcp"]
    }
  }
}
```

### 提供 Tools
- `get_factory_status` — 現在の工場状態（部品の実効出力/容量を含む簡潔な JSON）
- `get_history` — 経過時間ごとの累計出荷数・SpS・障害件数の時系列履歴（`limit`）
- `ship_commit` — 手動コミットを実行（`count` で複数まとめて実行可能）
- `buy_component` — 部品を購入（`id`, `count`、更新後サマリー付き）
- `upgrade_component` — アップグレードを購入（`id`、更新後サマリー付き）
- `resolve_incident` — インシデントに対処（`incident_id`, `action`、更新後サマリー付き）

### 提供 Resources
- `factory://logs/recent` — 直近のビルドログ（最新20件）
- `factory://logs/incident` — 発生中の障害の自然言語ログ

---

## ゲームシステム概要（現行バランス）

- **基本値**: 初期処理容量 `5.0 SpS` / 初期コミット出力 `1.0` / 購入コスト係数 `ceil(base_cost * 1.15^owned)`
- **レートリミット**: トークンバケット方式（最大 `15` トークン、毎秒 `+5` 回復）。上限超過時は HTTP `429`

### 部品（施設）

| ID | 施設名 | 役割 | 初期コスト | 基本 SpS | 容量 | その他効果 |
| :--- | :--- | :--- | ---: | ---: | ---: | :--- |
| `01_linter` | Linter / Formatter | Quality | 15 | 0.25 | 0 | 手動 commit `+0.5` |
| `02_ci_runner` | CI/CD Runner | Capacity | 60 | 0 | +7.0 | 並列処理容量 |
| `03_staging` | Staging Environment | Stability | 200 | 0 | +2.0 | 障害ペナルティ軽減 `+15%` |
| `04_coding_agent` | Coding Agent | Generation | 500 | 12.0 | 0 | 自律生成 |
| `05_orchestrator` | Multi-Agent Orchestrator | Generation | 3,500 | 88.0 | 0 | 並列生成 |
| `06_self_healing` | Self-Healing Factory | AutoRecovery | 15,000 | 45.0 | +25.0 | 安定性 `+15%`, 自動復旧 `0.08/s` |

### アップグレード

| ID | 名前 | コスト | 効果 |
| :--- | :--- | ---: | :--- |
| `upg_fast_commit` | Editor Snippets & Pre-commit Hooks | 120 | 手動 commit 出力 x2.0 |
| `upg_build_cache` | Build Cache & Parallel Jobs | 300 | `CI/CD Runner` スループット x2.0 |
| `upg_auto_tests` | Expanded Automated Test Suite | 1,000 | 障害時のスループット低下を 40% 軽減 |
| `upg_context_opt` | Context Optimization | 2,500 | `Coding Agent` & `Orchestrator` 出力 x2.0 |

### インシデント
- 序盤保護: 施設購入数 `< 3` かつ累計出荷数 `< 100` の間は発生しません
- 最大同時発生数: `3`（平均発生確率 `0.014/s`）
- 種類と推奨アクション:
  - `FlakyTest`（ペナルティ `25%`）→ `rerun_tests`
  - `CacheCorruption`（ペナルティ `30%`）→ `clear_cache`
  - `BreakingChange`（ペナルティ `50%`）→ `rollback`

---

## 開発・テスト

```bash
cargo clippy --all-targets
cargo test
```

`unsafe` は禁止されており、Clippy で `unwrap_used` / `expect_used` が deny 設定されています。

---

## ライセンス

[MIT License](./LICENSE) — 自由に複製・改変・再配布・発展させてください。

# Software Tycoon CLI — 設計仕様書 (DESIGN.md)

## 1. コンセプト・世界観

* **タイトル:** Software Tycoon CLI（パッケージ名: `software-tycoon-cli` / コマンド: `st`）
* **ジャンル:** AIエージェント・スクリプト操作前提のターミナル放置・開発工場経営シミュレーション（クッキークリッカー系）
* **目的:** 自分のターミナル上に「Software Factory」を構築し、**ソフトウェアの出荷数（Ships / Builds）**を指数関数的に増やしていく。
* **単位:**
  * 通貨・スコア：**出荷数（Ships）** / **累計出荷数（Total Ships）**
  * 秒間生産量：**SpS（Ships per Second）**
  * 手動操作：`st commit`（手動でコードを書いて1つ出荷する）
* **世界観・ビジュアル:**
  * 黒背景に罫線文字（`┌─┐│└─┘`）で構成された、レトロなCI/CDダッシュボード・ビルド監視画面（パソコン通信 / PC-98風の硬派なシステム管理UI）。
  * 画面にはパイプライン稼働状況、ビルドログ、スループット（SpS）折れ線グラフ、発生中の障害アラート（インシデント）がリアルタイムに流れる。
* **コア体験:**
  1. **手動フェーズ:** 最初は CLI や TUI で手動出荷（`st commit`）して基本ルールを把握する。
  2. **自動化フェーズ:** 単純なループや ROI 計算スクリプトを AI に書かせ、裏で自動運用する。
  3. **AI運用フェーズ:** ボトルネック（キュー詰まり）や自然言語の障害ログ（インシデント）により単純な貪欲法スクリプトが停滞するため、MCP サーバー経由で AI エージェントがログを読み取り、パイプラインのバランス調整や復旧（`hotfix`）を行う。

---

## 2. 技術スタック・アーキテクチャ

### 採用技術（Rust）
* **言語:** Rust（`unsafe` 禁止、メモリ安全・シングルバイナリ）
* **非同期・API:** `tokio`, `axum`（Unixドメインソケット上の軽量 HTTP JSON API）
* **TUI（監視・手動操作）:** `ratatui` + `crossterm`
* **CLI パーサ:** `clap`
* **永続化:** `rusqlite`（SQLite **WALモード**）
* **MCPサーバー:** `stdio` 上の JSON-RPC 2.0（`serde_json` + `tokio` または MCP Rust SDK）

### デーモン分離構成
すべてのクライアント（CLI / TUI / 自作スクリプト / MCP）が、単一のバックグラウンドデーモン（`st.sock`）を叩く構成とする。

```text
software-tycoon-cli/
├── Cargo.toml
└── src/
    ├── main.rs            # サブコマンド分岐 (daemon / tui / mcp / status / commit / buy / upgrade / hotfix)
    ├── domain/            # 純粋なゲームロジック（I/O非依存）
    │   ├── state.rs       # 出荷数、各部品、アップグレード、待機キュー、バフ状態
    │   ├── economy.rs     # 価格計算、SpS計算、ボトルネック計算、NaN/Infガード
    │   └── incidents.rs   # 障害（Flaky Test、破壊的変更、レートリミット等）と自然言語ログ生成
    ├── daemon/            # バックグラウンド常駐プロセス
    │   ├── game_loop.rs   # 固定tick (例: 100ms) で状態を進めるループ
    │   ├── server.rs      # Unixソケット (~/.local/share/software-tycoon/st.sock) API
    │   ├── rate_limit.rs  # トークンバケット型のAPIレートリミット管理
    │   └── storage.rs     # SQLite (WALモード) 定期保存・トランザクション管理
    ├── client/            # CLIコマンド用HTTPクライアント
    │   └── cli.rs         # status / commit / buy / upgrade / hotfix / events
    ├── mcp/               # AIエージェント向け MCPサーバー (stdio)
    │   └── server.rs      # Tools / Resources 定義、st.sock へのプロキシ
    └── tui/               # 監視・手動操作用 UI (ratatui)
        ├── app.rs         # UI状態（リングバッファのログ、SpS履歴）
        └── view.rs        # パイプライン監視UI（罫線、稼働率バー、インシデントログ）
```

---

## 3. API 設計（Unixドメインソケット / CLI）

### コマンドとエンドポイントの対応
| CLIコマンド | HTTP API (Unixソケット) | 役割 |
| :--- | :--- | :--- |
| `st daemon` | - | バックグラウンドで工場を稼働させるデーモン起動 |
| `st tui` | - | 人間用のパイプライン監視・手動操作画面を起動 |
| `st mcp` | - | AIエージェント用 MCP サーバー（stdio）を起動 |
| `st status --json` | `GET /v1/state` | 出荷数、SpS、部品一覧・価格・稼働率・キュー詰まり状況、障害状況を取得 |
| `st commit` | `POST /v1/commit` | 手動コミット＆出荷（APIレート枠を消費） |
| `st buy <id> [n]` | `POST /v1/components/{id}/buy` | 工場の部品を追加購入 |
| `st upgrade <id>` | `POST /v1/upgrades/{id}/buy` | 部品の性能アップグレードを購入 |
| `st hotfix <inc_id> <action>` | `POST /v1/incidents/{id}/resolve` | 発生中の障害（インシデント）に対処する |
| `st events --stream` | `GET /v1/events/stream` | SSE（Server-Sent Events）で障害・ビルド通知をリアルタイム購読 |

### `GET /v1/state` レスポンス例
```json
{
  "ships": 14820.5,
  "total_ships": 52400.0,
  "effective_sps": 42.0,
  "raw_generation_sps": 58.0,
  "pipeline_capacity_sps": 42.0,
  "build_queue": 124.0,
  "commit_power": 5.0,
  "rate_limit": {
    "tokens": 11,
    "max_tokens": 15,
    "refill_per_sec": 5
  },
  "components": [
    {
      "id": "01_linter",
      "name": "Linter / Formatter",
      "owned": 18,
      "next_cost": 185,
      "base_sps": 0.2,
      "role": "quality"
    },
    {
      "id": "02_ci_runner",
      "name": "CI/CD Runner",
      "owned": 6,
      "next_cost": 420,
      "base_sps": 7.0,
      "role": "capacity"
    },
    {
      "id": "04_coding_agent",
      "name": "Coding Agent",
      "owned": 4,
      "next_cost": 18500,
      "base_sps": 12.0,
      "role": "generation"
    }
  ],
  "active_incidents": [
    {
      "id": "inc_7c3a",
      "severity": "warn",
      "summary": "CI Queue Saturation / Flaky Test Detected",
      "actions": ["clear_cache", "rollback", "rerun_tests"]
    }
  ]
}
```

---

## 4. MCP サーバー仕様（`st mcp`）

AI エージェントが「テックリード / SRE（推論・方針転換・障害対応）」として介入し、必要に応じて「現場（自動化スクリプト）」を制御するためのインターフェース。

* **Tools（アクション）**
  * `get_factory_status` : 出荷数、SpS、キュー詰まり、各部品、レートリミット残数を取得（トークン節約のため簡潔なJSONを返す）
  * `ship_commit` : 手動コミット（レート枠を消費）
  * `buy_component` : 工場の部品を追加（引数: `id: string`, `count: u32`）
  * `upgrade_component` : 部品の性能を強化（引数: `id: string`）
  * `resolve_incident` : 発生中のインシデントに対処（引数: `incident_id: string`, `action: string`）
* **Resources（読み取り専用コンテキスト）**
  * `factory://logs/recent` : 直近のビルドログ（リングバッファから最新20件程度）
  * `factory://logs/incident` : 現在発生している障害の自然言語ログ・スタックトレース風テキスト

---

## 5. ゲームバランス・AI前提の難易度設計

### 工場の部品（施設ラインナップ）
* **次回購入価格:** $\text{Cost}(n) = \lceil \text{BaseCost} \times 1.15^n \rceil$

| ID | 部品（施設名） | 役割 | ゲーム上の意味 |
| :--- | :--- | :--- | :--- |
| `01_linter` | Linter / Formatter | 品質・基礎 | 手動 `commit` の効率と基礎 SpS を底上げする |
| `02_ci_runner` | CI/CD Runner | 容量（Capacity） | ビルド・テストの並列処理枠を広げる |
| `03_staging` | Staging 環境 | 安定性 | 本番デプロイ前の検証ライン。障害（ロールバック）損失を下げる |
| `04_coding_agent` | Coding Agent | 生成（Generation） | 自律実装・PR作成。導入すると時間あたり出荷数が一気に跳ねる |
| `05_orchestrator` | Multi-Agent Orchestrator | 生成・効率 | 複数の Coding Agent を並列指揮し、パイプラインをフル稼働させる |
| `06_self_healing` | Self-Healing Factory | 自動復旧 | 障害検知から修正・再出荷までを無人で回す最終形態 |

### アップグレード例（部品の性能強化）
* **キャッシュ導入 / 並列ビルド:** `CI/CD Runner` のスループット 2 倍
* **コンテキスト最適化 / モデル更新:** `Coding Agent` の生産性・トークン効率アップ
* **自動テスト拡充:** 障害発生時のロールバック損失を軽減

### AIが輝く3つの難易度ギミック
1. **ボトルネックとバックプレッシャー（詰まり）**
   * 生成能力（`Coding Agent` 等）が処理容量（`CI/CD Runner` 等）を上回ると、待機キュー（`build_queue`）が溜まり、`effective_sps` が頭打ちになる。パイプライン全体を見て投資先を切り替える必要がある。
2. **自然言語のインシデント（障害ログ）**
   * 「依存ライブラリの破壊的変更」「Flaky Test」「レートリミット枯渇」などがランダムに発生。MCP の `factory://logs/incident` に流れる自然言語ログを AI が読み取り、適切な対処（`clear_cache` / `rollback` / `rerun_tests`）を選択して復旧する。
3. **API・トークン予算の制約（レートリミット）**
   * トークンバケット型の制限により、限られた枠を `commit` / `status` / 障害対応にどう配分するかがパズルになる。SSE（`/v1/events/stream`）購読でポーリング枠を節約可能。

### バランス検証ワークフロー
1. 単純な貪欲法スクリプト（ROI最大の部品を買うだけ）で目標到達時間を計測（キュー詰まりと障害で停滞することを確認）。
2. ボトルネック比率と障害ペナルティを調整。
3. AIエージェント（MCP接続）にプレイさせ、障害対応とボトルネック解消で大幅に短縮できることを検証する。

#### 検証結果（`100,000` total ships / `1.5 commits/s`）
| 戦略 | 結果 | 備考 |
| :--- | :--- | :--- |
| `naive_greedy` | 3600s で `18,330` (`mult=0.19`) | キュー詰まりと3重障害で停滞 |
| `capacity_aware` | `1,223s` (`mult=0.42`) | 容量調整のみ。障害で減速 |
| `smart_ai` | `558s` (`mult=1.00`) | 容量調整＋MCP障害対応（`capacity_aware` 比 **2.19倍速**） |

この条件は `src/domain/economy.rs` の単体テスト（`balance_rewards_bottleneck_and_incident_management`）で回帰検証しています。

---

## 6. 堅牢性・メモリ安全・クラッシュ対策（必須要件）

1. **`unsafe` の禁止:** 安全な Rust のみで実装する。
2. **パニック排除:** `unwrap()` / `expect()` の使用を避け、`Result` でエラーハンドリングする。不正な API 入力は `400 Bad Request` を返し、デーモンを終了させない。
3. **メモリリーク防止（有界バッファ）:** ログや SpS 履歴は `VecDeque` 等の固定長リングバッファ（例：上限500件）で管理する。
4. **数値異常・オーバーフロー対策:** 浮動小数点（`f64`）は更新のたびに `is_finite()`（`NaN` / `Infinity` チェック）を行う。整数は `saturating_add` 等を使用する。
5. **セーブデータ破損対策:** SQLite は `PRAGMA journal_mode=WAL;` を有効化し、書き込みはトランザクション内で行う。
6. **TUI 復旧フック:** 起動時に `std::panic::set_hook` を登録し、万が一クラッシュしても必ずターミナルの通常モード（rawモード解除・カーソル復帰）に戻して終了する。

---

## 7. 実装ロードマップ（MVP）

1. [x] **Step 1:** `domain/` と `daemon/`（固定tick + SQLite WAL + ボトルネック計算 + UnixソケットAPI + レートリミット）を実装。
2. [x] **Step 2:** `client/`（`st status --json`, `st commit`, `st buy`, `st upgrade`, `st hotfix`, `st events --stream`）を実装し、スクリプトから動作確認。
3. [x] **Step 3:** `mcp/`（`st mcp`）を実装し、AIエージェントからツール呼び出し・インシデントログ読み取りができることを確認。
4. [x] **Step 4:** `tui/`（`st tui`）を実装し、パイプライン監視画面・手動操作画面・パニック復旧フックを追加。
5. [x] **Balance & Docs:** シミュレーションベースのバランス調整と `README.md` / `DESIGN.md` 整備。

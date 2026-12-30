# HRMonitor

Pulsoid WebSocket から心拍数データを収集し、TimescaleDB に保存、React SPA でグラフ表示する心拍モニタリングシステム。認証は Rust バックエンドに集約 (Discord OAuth + Redis の不透明サーバーサイドセッション)。

## プロジェクト構成

```
backend/
  hrmonitor/          単一バイナリ。サブコマンド all / api / ws / ingest / history-writer / migrate (+ 管理用 history-dlq) でロールを選ぶ。
                      ログ初期化・Prometheus recorder・:9090 管理リスナー・シグナル受信はここだけが行う
  Dockerfile          全ロール共通イメージ (cargo build -p hrmonitor 1 回、スタブ不要)
  common/             共有 crate (NATS メッセージ型, TokenEncryption, PulsoidOAuthConfig / DiscordOAuthConfig,
                      web feature で auth/access/error/origin/session (検証), session-issue feature でセッション作成・失効,
                      redis-conn feature で redis_conn (ConnectionManager 構築 — 再接続/タイムアウト設定の一元管理),
                      ingest feature で ingest (心拍書き込みパイプライン: DB → latest_bpm CAS → hr.received),
                      telemetry feature で telemetry (ログ初期化 LOG_FORMAT=json|pretty, Prometheus recorder, :9090 管理リスナー),
                      history feature で history (JetStream 履歴キューのメッセージ形式・Stream/Consumer 設定・作成),
                      env (正の整数の環境変数読み取り))
  api-backend/        [lib] api ロール。Rust (axum + sqlx + Redis + NATS) HTTP API + 認証 — ポート 3001
  ws-gateway/         [lib] ws ロール。Rust (axum ws) WebSocket 配信専用 — ポート 3002
  pulsoid-ingest/     [lib] ingest ロール。Pulsoid WS ingest (NATS) + OAuth token 定期リフレッシュ (src/refresher/)
                      + 履歴を JetStream へ送る HistoryPublisher (src/history_publisher.rs)
  history-writer/     [lib] history-writer ロール。JetStream HR_HISTORY を Durable Pull Consumer で消費 → TimescaleDB。DLQ 管理コマンド
  migration/          [lib] migrate。DB マイグレーション (migrations/ は crate 相対で sqlx::migrate! が埋め込む)
frontend/           Vite + React SPA (React Router + TanStack Query + Recharts) — ビルド成果物のみ。本番は Cloudflare Workers
                    Static Assets (wrangler.jsonc、assets のみ・Worker スクリプトなし) が配信
scripts/            upgrade-timescaledb.sh (Compose の timescaledb-upgrade が実行)、test-timescaledb-upgrade.sh (CI のアップグレード試験)
nats/               nats.conf (JetStream: File storage /data, max_file_store = NATS_MAX_FILE_STORE)
nginx/              nginx (SPA ビルド + 配信 + リバースプロキシ) — ポート 80。上流は templates/upstreams.conf.template
                    (API_UPSTREAM / WS_UPSTREAM、既定 hrmonitor:3001 / hrmonitor:3002) を公式イメージの envsubst が展開。
                    上流は `resolve` で実行中も DNS を再解決 (コンテナ再作成で IP が変わっても再起動不要)
docs/               仕様書 (API, アーキテクチャ, スキーマ, エージェントプロンプト)
```

## 単一バイナリ hrmonitor

- 各ロール crate は `pub async fn run(shutdown: CancellationToken)` を公開するライブラリ (migration は `run()`)。
  ロールはログ初期化・メトリクス recorder・管理リスナー・シグナル処理をしない (二重初期化になるため)
- `hrmonitor all` は api / ws / ingest / history-writer を `spawn_critical_task` で並列起動し、共通の `CancellationToken` を cancel →
  全ロールのドレインを待つ → 最後に管理リスナー停止。ロールの起動 panic や早期 return はプロセスごと exit 1
- ロール間通信は同一プロセスでも NATS のまま。`all` と分割デプロイ (`api` / `ws` / `ingest` を別コンテナ) は同じコードパス
- DB プールはロールごとに独立: api 5 (`API_DB_MAX_CONNECTIONS`)、ws 10 (`WS_DB_MAX_CONNECTIONS`)、
  ingest 5 (`INGEST_DB_MAX_CONNECTIONS`) + `2 × REFRESH_CONCURRENCY + 4`、history-writer 3 (`HISTORY_WRITER_DB_MAX_CONNECTIONS`)
- Cargo feature `api` / `ws` / `ingest` / `history-writer` / `migrate` (既定は全部)。`--no-default-features --features ws` の ws 専用ビルドは
  `common/session-issue` を含まない (CI が `cargo tree` で検査)。既定ビルドの `hrmonitor ws` はセッションを検証するだけ

## 技術スタック

### Backend (api-backend)
- Rust (edition 2024), axum 0.8, tokio, sqlx (PostgreSQL), async-nats, redis
- Rust ツールチェーンは `backend/rust-toolchain.toml` で固定 (rustfmt / clippy 込み)。`backend/Dockerfile` の `rust:<版>-slim` と同じ版にする (CI が一致を検査、Renovate は 1 PR で両方更新)
- DB: TimescaleDB (PostgreSQL)、マイグレーションは専用 migration crate が実行
- Redis: latest heart rate キャッシュ (`latest_bpm:{user_id}`) + ログインセッション (`auth:session:v2:{sha256}` HASH + `auth:user_sessions:v2:{user_id}` ZSET、唯一の保存先)
- heart_rate_records は TimescaleDB hypertable (recorded_at でパーティション、1 日 chunk)。`(user_id, recorded_at)` は UNIQUE
  (`idx_hr_user_time`) で、書き込みは `common::ingest` の冪等 upsert。`received_at` (マイクロ秒、受信時に 1 回だけ確定) が行のバージョンで、
  `EXCLUDED.received_at > 既存` のときだけ更新 (同じ書き込みの再配信は no-op、古い書き込みは巻き戻さない、同じ bpm でも新しければ前進)。
  バッチ内の同じ秒は `received_at` 最大 → 配列の後ろ。Pulsoid ワーカーは `common::time::ReceiveClock` でユーザーごとに狭義単調増加。7 日経過した chunk は
  columnstore 圧縮 (segmentby `user_id`, orderby `recorded_at DESC`)。直近 1 週間は非圧縮のまま。
  連続集約 `heart_rate_1m` も同様に 7 日経過で圧縮 (segmentby `user_id`, orderby `bucket DESC`)
- Redis 接続は `common::redis_conn` の `ConnectionManager` (自動再接続)。**Redis 再起動でサービスの再起動は不要**。
  失敗したコマンドは再実行せず呼び出し元に返すので、セッション作成・失効の Lua が盲目的に再適用されることはない
- NATS publish 専用: `pulsoid.connection.changed` (OAuth callback / manual token PUT/DELETE 時)、
  `perm.changed` (公開範囲・グループ所属/共有・グループ削除の DB コミット後、100ms タイムアウトの fire-and-forget)、
  `hr.received.<user_id>` (`POST /api/ingest/heart-rates` 経由、`common::ingest` が publish)
- **確定済み過去データのキャッシュ**: by-date / minute-stats by-date / daily-stats / minute-stats は範囲の終端が
  `now - FINALIZED_AFTER_SECS` (36h = 24h バックフィル上限 / JetStream 保持 + 12h) より前のときだけ `cache_control::finalized_json` で
  `private, max-age=3600` + `ETag` (304) + `Vary: Cookie`。それ以外は `no_store` ミドルウェア (ハンドラが `Cache-Control` を付けた応答は上書きしない)。
  日付系はタイムゾーンを引かず「翌日 0 時 UTC + 14h」で判定。nginx の `/api/` は上流が `Cache-Control` を返さないときだけ `no-store` を補う。
  logout / logout-all の 204 は `Clear-Site-Data: "cache"`
- **自前クライアント ingest**: `POST /api/ingest/heart-rates` は `Authorization: Bearer hrm_...` のみで認証 (Cookie を読まない)。
  そのため Origin 検証の外に置く。`compose_app` が browser_routes (Origin 検証) と ingest_routes (Bearer + 16 KiB 上限 + no-store)
  に別々にガードを付けてから merge する。トークンは `ingest_tokens` テーブルに SHA-256 のみ保存、1 ユーザー有効 10 本まで
- ingest トークンの認証は `ingest_token_cache` (プロセス内、TTL 30 秒、上限 10,000 件、有効なトークンのみ) を先に見て、ヒット時は DB を引かない。
  `last_used_at` の UPDATE は従来どおり 5 分に 1 回 (キャッシュが前回の書き込み時刻を覚える)。失効 API 成功時に `invalidate` で即時削除し、
  世代番号で「失効と並行して走っていた DB 参照」の結果も捨てる。他の api-backend インスタンスの失効は最長 30 秒遅れる
- OAuth 初回認可 (code 交換) と manual token PUT は api-backend が担当。token refresh は pulsoid-ingest (refresher モジュール) が所有
- WebSocket 配信には関与しない (ws-gateway に分離)
- **認証の所有者**: Discord OAuth (PKCE + nonce 束縛)、セッションの発行・失効 (`logout` / `logout-all`)

### WS Gateway (ws-gateway)
- axum 0.8 (ws feature) WebSocket 配信専用プロセス。HTTP API の再起動で WS が切れないよう分離
- NATS `hr.received.<user_id>` を視聴中のユーザーの分だけ subscribe → `HrHub` (ユーザー別 `broadcast`、`src/hub.rs`) → そのユーザーを見ている WS クライアントのみに push。
  `HrHub` が `0 → 1` / `1 → 0` の遷移で `user_id` を unbounded mpsc に送り、単一タスクの `HrSubscriptionManager` (`src/hr_subscriptions.rs`) が
  `is_watched` をレベルで読み直して購読タスク (`run_nats_subscriber` + `CancellationToken`) を起動 / 停止する (同期 Drop × 非同期 unsubscribe のレースを避けるため)
  チャネルは最後の購読ガード drop でマップから削除。グループ接続は `StreamMap` でメンバー別購読を動的に insert / remove
- NATS `perm.changed` を subscribe → 他人/グループを見る接続が即時に DB で再認可し、失っていれば close code `4403`。
  定期の再認可 (DB) はセーフティネットで `WS_REAUTH_INTERVAL_SECS` (既定 300 秒)。セッション再確認 (Redis) の 30 秒周期とは別のタイマー
- 巻き戻り防止: ソケットごとに最後に送った `recorded_at` より厳密に古い値は送らない (同じ秒は通す。NATS 更新と self-heal の両方)。
  self-heal がキー欠落で「値なし」を送るのは、最後に送った値が TTL (6h) を過ぎたときだけ (Redis 障害中に表示を消さない)
- 30 秒ごとに Ping、クライアントから 90 秒何も届かなければ切断。1 ユーザーの同時接続は `WS_MAX_CONNECTIONS_PER_USER` (既定 10) まで、超過は 429
- 起動時に DB から `latest_bpm:*` を `SET NX EX` で warm-up (pulsoid-ingest 書き込みを上書きしない)
- `/api/ws/me`, `/api/ws/users/{id}`, `/api/ws/groups/{id}` を配信
- `PUBLIC_ORIGIN` 由来の Origin allowlist (`common::origin`) と `require_auth` (Cookie → Redis のセッション検証。未認証 401 / Redis 障害 503) を api-backend と共有
- `common` の `session-issue` を付けないので crate としてセッションを作成・失効できない (検証のみ)。
  **バイナリに発行コードが無いことの保証**は ws 専用ビルド
  (`cargo build -p hrmonitor --no-default-features --features ws`) でのみ成り立つ (既定ビルドは api ロールを含むため)
- セッション失効は Redis Pub/Sub `auth:session_revoked:v2` で全インスタンスに届き (`src/session_events.rs`)、該当セッションの接続だけ close code `4401`。
  絶対期限到達も `4401`。30 秒ごとに Redis で再確認 (`/me` 含む)。購読開始直後にも再確認して connect-vs-revoke の競合を塞ぐ。
  再確認が Redis 障害で 2 回連続失敗したら `1013`

### Pulsoid Ingest (pulsoid-ingest)
- Pulsoid WS ワーカー: ユーザーごとに1つ spawned、指数バックオフでリトライ
- 心拍データ: ライブ経路と履歴を分離。フレームごとに `common::ingest::record_live` (latest_bpm CAS → NATS `hr.received`) を即時実行し、
  履歴行は全ワーカー共有の `HistoryPublisher` (`src/history_publisher.rs`、bounded mpsc 4096、`try_send`、ライブ処理より先に投入) へ。
  満杯ならドロップ + `pulsoid_history_rows_lost_total{reason="queue_full"}`。100 行 or 200ms で封をして JetStream `hr.history.v1` へ publish
  (ACK 待ち最大 8 バッチ、`Nats-Msg-Id` = `batch_id`、ACK まで同じバイト列で無期限に再送)。**履歴は専用の NATS 接続** (ライブの
  `hr.received` と送信バッファを共有しない)。ingest は DB に履歴を書かない。終了時は `shutdown_all` → `HistoryPublisher::close` (ACK 待ち、上限 15 秒)
  最新値の判定は api-backend の ingest API と同じ `record_live` なので、staleness / 巻き戻り防止のルールは 1 か所
- **Redis はライブ配信の前提ではない**: `record_live` の CAS は 200ms (`LATEST_BPM_REDIS_TIMEOUT`) で打ち切り、エラー / タイムアウト時は
  警告 + `latest_bpm_cache_failures_total` のうえで `hr.received` を publish する (`LatestOutcome::Degraded`)。Stale (ローカル判定) と
  Superseded (Redis が新しい値を保持) では publish しない。ワーカーは Redis 失敗をフレームのエラーにしない
- OAuth token 期限は passive に検知: 期限に近い行への WS 接続を見送り、同居する refresher が `revision` を bump したら自然に世代交代
- 接続中は 30 秒ごとに WS Ping を送信。Text/Binary/Ping/Pong を 90 秒間まったく受信しなければ半開き接続とみなし、
  既存の再接続経路 (pending + backoff) へ合流する (terminal error にはしない)
- 定期 DB reconciliation (60秒) で connection.changed ロストを補完
- ユーザー:Pulsoidトークンは 1:1 (pulsoid_connections テーブル)
- 水平シャード (`src/shard.rs`): `INGEST_SHARD_COUNT` (既定 1) / `INGEST_SHARD_INDEX` (`0..COUNT`。省略可は `COUNT = 1` のときだけ)、範囲外・`COUNT > 1` で未設定は起動時 panic。
  担当判定は Postgres の `mod(abs(hashtext(user_id)::bigint), count) = index` **だけ** (`in_shard!` マクロで
  `SPAWNABLE_CONNECTIONS_SQL` / `SPAWNABLE_USER_SQL` / refresher の候補 SELECT に埋め込む)。Rust 側でユーザー ID をハッシュしないこと。
  `COUNT = 1` は導入前と完全一致。`COUNT` を変えるときは全シャードを同時に再起動

### History Writer (history-writer) — 履歴保存 (JetStream)
- Stream `HR_HISTORY` (subject `hr.history.v1`、File、WorkQueue、DiscardNew、R1、MaxAge 24h (上限)、MaxBytes 1 GiB、重複排除 120 秒)。
  Durable Pull Consumer `history-writer` を全インスタンスで共有 (Explicit ACK、AckWait 30 秒、MaxDeliver 無制限、MaxAckPending 128)。
  Stream / Consumer は ingest と writer が起動時に作成し、**自動削除・再作成しない**。既存の設定差分は重大度で分ける:
  limits (`max_bytes` / `ack_wait` / `max_ack_pending` など) は警告して使う、耐久性を崩す差分 (Memory / DiscardOld / retention・subject 違い /
  `max_age` 範囲外 / `ack_policy` / `filter_subject` / 有限 `max_deliver`) は `pulsoid_history_config_fatal` = 1 で**使わない**
  (ingest は `StreamGate` で publish を止め、writer は消費しない)。60 秒ごとに再確認し、直れば再起動なしで再開
- DB コミット後にだけ ACK (at-least-once。重複は `received_at` upsert が no-op にする。exactly-once / 無欠損を保証するものではない)。
  DB の一時障害は遅延 NAK (1→30 秒) + fetch 停止 + `SELECT 1` で復旧待ち。`22`/`23` は二分割で不正行だけを特定して DLQ
  (`HR_HISTORY_DLQ`)、`42` (スキーマ不一致) は消費抑制 + `pulsoid_history_writer_halted`。DLQ の Publish ACK 後に元メッセージを ACK
- 集約の窓 (48h) より古い行を保存したら `refresh_continuous_aggregate` を明示実行してから ACK
- 取得したバッチ (≤32 メッセージ) の処理中は、未 ACK の全メッセージに 10 秒ごとに `+WPI` (最大 5 分)
- 消費ループと publisher の送信ループは監視タスク付き: panic / 予期しない終了でバックオフ再起動
  (`pulsoid_history_writer_restarts_total` / `pulsoid_history_publisher_restarts_total`)。ロールが動いたまま消費が止まる状態を作らない
- DLQ: `hrmonitor history-dlq list [N]` / `hrmonitor history-dlq replay SEQ...`
- メトリクスは `pulsoid_history_*` (旧 `pulsoid_batch_*` は廃止)。Stream gauge は複数 writer で `max()` 集約。詳細は docs/architecture.md「履歴保存 (JetStream)」

### Token Refresher (pulsoid-ingest `src/refresher/`)
- 旧 `pulsoid-refresher` サービスを pulsoid-ingest に統合。同じ `PgPool` / NATS / `TokenEncryption` / `CancellationToken` 上で動く
- 60 秒ごとに `pulsoid_connections` をスキャンし、`token_expires_at` が 300 秒以内に迫った OAuth 行を事前リフレッシュ
- 終了時は実行中のリフレッシュを drain (ワーカー停止・HistoryPublisher の drain と並行)。Compose の `stop_grace_period: 45s`
- DB プールはワーカー用 5 本 + `2 × REFRESH_CONCURRENCY + 4` 本の合計
- シャードあたり単一インスタンス運用を推奨。Postgres advisory lock (`pg_try_advisory_xact_lock`) で cross-process dedup を担保するので redeploy 時の一瞬の二重起動は安全
- リフレッシュ成功時は `revision` を bump し `pulsoid.connection.changed` を NATS で publish (同一プロセスでも NATS 経由。将来のシャード化で他ノードへ届くように)。自プロセスの subscriber が拾って worker を差し替える
- リフレッシュ失敗時は既存の sticky-error invariant に従い `connection_state = 'error'` に遷移 (401 / `invalid_grant` のみ terminal)

### Frontend
- Vite 8, React 19, TypeScript 6 — **SPA。本番に Node.js プロセスは無い**。本番は Cloudflare Workers Static Assets
  (`frontend/wrangler.jsonc`、`not_found_handling: single-page-application`、`npm run deploy`) が `dist/` を配信し、
  `/api/*` (と `/healthz`) はダッシュボードの Workers Route (Worker なし) でオリジンの nginx へ。nginx イメージも同じ `dist/` を持つ (ローカル / オリジン直)
- **セキュリティヘッダは `config/security-headers.json` で管理**。`frontend/build/headers.ts` が Workers の `dist/_headers` と
  nginx の `security-headers.conf`・`hsts.conf` を生成。CI は nginx と wrangler dev の HTTP レスポンスでヘッダと Cache-Control を検査する
- **サービス表示名は `config/brand.json` の `name` だけ**。`vite.config.ts` が `define` (`__APP_NAME__` → `src/lib/brand.ts` の `APP_NAME` / `pageTitle`) と
  index.html の `%APP_NAME%` (`transformIndexHtml`) に渡す。画面の文言に名前を直書きしないこと。`hrmonitor` (crate・Compose サービス・DB・Cookie 名・`hrm_`) は
  コード名として固定 (変えると既存のログインやデータに影響するため設定化しない)
- React Router 8 (ライブラリモード)。`ProtectedRoute` は UI 制御のみで、認可の強制は Rust 側
- @tanstack/react-query 5 (ユーザーメタデータ取得)
- recharts 3 (心拍グラフ)
- Tailwind CSS 4 (`@tailwindcss/vite`)。デザイントークン (zinc-950 ベース、card / popover の 2 段サーフェス、`white/8` ボーダー、心拍ゾーン色) は `src/index.css` の `@theme`
- UI プリミティブは shadcn/ui 流儀で `src/components/ui/` に手書き (Radix UI `radix-ui` + `cva` + `cn`)。アイコンは `lucide-react`、トーストは `sonner`
- 確認は `useConfirm()` (AlertDialog、`window.confirm` は使わない)。コピーは `useCopy()` (トースト付き)
- 心拍ゾーン (既定: 安静 <80 / 通常 <110 / 有酸素 <150 / 高強度) の判定は `lib/zones.tsx` の `zoneFor` だけ。名前と境界はユーザーごとに設定可能
  (`users.hr_zone_labels` / `hr_zone_thresholds`、API は `heart_rate_zones`、`null` = 既定)。心拍はその人の設定で色分けし (`ZonesProvider` / `useZones`)、
  グループのグラフの帯だけ閲覧者自身の設定。色は位置 (低→高) に固定。チャートの Y 軸は `chart-kit.tsx` の `computeYDomain` (自動 ±10 BPM / 固定 40–200)
- UI 文言は日本語に統一 (`BPM` / `Live` / `10m` などの単位・バッジのみ英語)
- 心拍の推移 / ライブ比較グラフは `useTimeWindow` (`windowEnd: null` = Live 追従) で時間窓を持ち、X 軸は常に `[start, end]` 固定 (`computeWindowTicks`)。
  ← / → (ボタン・チャートフォーカス時のキー) で半画面、Shift で 1 画面送り。チャートの横ドラッグでも任意量パンできる (`useChartNav`、ドラッグ中は CSS transform のみ、離した時点で `shiftBy`)。過去窓は WS 追記・定期再取得を止め、queryKey に `windowEnd ?? "live"` を含めてキャッシュする
- ナビ: デスクトップは 1 段トップバー、モバイル (`md` 未満) は下部固定タブバー (`components/app-shell.tsx`)
- Vitest + Testing Library, Biome (lint + format + import 整理。設定は `frontend/biome.json`、CI は `biome ci`)
- `src/lib/http.ts` が唯一の API クライアント。401 → `/login` へ。403 は権限なし。502/503/504 とネットワーク失敗は
  `TransientError` (ログアウト扱いにしない)。トークンのリフレッシュは存在しない
  API の `fetch` はすべて `redirect: "manual"`。API 自身は 302 を返さないので、`opaqueredirect` は前段の認証プロキシ
  (Cloudflare Access) のセッション切れとみなし、`reloadForReauth` で 1 回だけページをリロードする (追跡すると CSP
  `connect-src 'self'` に阻まれ `TypeError` → 永久リトライになるため)。ロード後 30 秒以内の再発はリロードせず `TransientError`
- `useHeartRateWs` 系フックで latest heart rate をリアルタイム受信。接続前に `/api/auth/session` (`checkSession`) を確認し、
  401 ならログインへ、503 ならバックオフ。close code 4401 / 1013 は再接続 (= 再度 session 確認) 経由で処理。4403 なら再接続せず `onRevoked` (React Query の invalidate) で 403/404 画面へ。
  再接続はジッター付き指数バックオフ (遅延の 50-100%)。タブ復帰 (`visibilitychange` / BFCache の `pageshow` / `online`) では待機中のバックオフを捨てて即再接続。`status` (`connecting` / `connected` / `reconnecting`) を返し `WsStatusBadge` で表示
- 最新心拍は `recorded_at` から 30 秒以上経つとグレー表示 + 「N分前」/「最終: HH:MM」(`lib/freshness.ts`, `hooks/use-now.ts` は 10 秒刻み)
- タブに戻ったとき (60 秒に 1 回まで、ポーリングなし): `useRefreshOnReturn` がゾーンなどの設定を取り直し、`useAppUpdate` が新しいデプロイを検知したら
  リロード (`/settings`・`/invite/*`・ダイアログ・入力中・保存中は延期)。index.html は `no-store`
- localStorage / sessionStorage は使わない (トークンは HttpOnly Cookie)
- nginx がすべてのプロキシ (HTTP API, WebSocket, Auth) を担当 (SPA 配信は本番では Workers)

## 開発コマンド

```bash
# 全ロール (api :3001 + ws :3002 + ingest, :9090 /metrics /healthz)
cd backend && cargo run -p hrmonitor -- all
# 下の api / ws / ingest の環境変数の和集合

# api ロール (HTTP API + 認証 + 自前クライアント ingest)
cd backend && cargo run -p hrmonitor -- api
# DATABASE_URL, REDIS_URL, NATS_URL, PUBLIC_ORIGIN, DISCORD_*, PULSOID_*, TOKEN_ENCRYPTION_KEY 環境変数
# 任意: API_DB_MAX_CONNECTIONS (既定 5)

# ws ロール
cd backend && cargo run -p hrmonitor -- ws
# DATABASE_URL, REDIS_URL, NATS_URL, PUBLIC_ORIGIN 環境変数
# 任意: WS_MAX_CONNECTIONS_PER_USER (既定 10、正の整数以外は起動時 panic), WS_DB_MAX_CONNECTIONS (既定 10),
#       WS_REAUTH_INTERVAL_SECS (既定 300。権限の定期再認可。正の整数以外は起動時 panic)
# PUBLIC_ORIGIN は Origin ヘッダ検証と Cookie 属性の決定に使用。未設定なら起動時 panic (fail-closed)

# ingest ロール (Pulsoid WS + token refresher + HistoryPublisher)
cd backend && cargo run -p hrmonitor -- ingest
# DATABASE_URL, REDIS_URL, NATS_URL, TOKEN_ENCRYPTION_KEY, PULSOID_CLIENT_ID, PULSOID_CLIENT_SECRET 環境変数
# 任意: REFRESH_CONCURRENCY (既定 10), INGEST_DB_MAX_CONNECTIONS (既定 5),
#       INGEST_SHARD_COUNT (既定 1) / INGEST_SHARD_INDEX (0..COUNT。COUNT > 1 では必須。範囲外・未設定は起動時 panic),
#       HISTORY_QUEUE_CAPACITY (4096), HISTORY_PUBLISH_MAX_INFLIGHT (8), HISTORY_PUBLISH_SHUTDOWN_TIMEOUT_SECS (15)
# NATS は JetStream 必須 (nats-server -js)。Stream 設定 (ingest / history-writer 共通、既存 Stream は変更しない):
#       HISTORY_STREAM_MAX_BYTES (1GiB), HISTORY_STREAM_MAX_AGE_SECS (86400 が上限), HISTORY_DLQ_MAX_BYTES (128MiB),
#       HISTORY_DLQ_MAX_AGE_SECS (30 日), HISTORY_DUPLICATE_WINDOW_SECS (120)

# history-writer ロール (JetStream → TimescaleDB。複数起動可)
cd backend && cargo run -p hrmonitor -- history-writer
# DATABASE_URL, NATS_URL 環境変数
# 任意: HISTORY_WRITER_DB_MAX_CONNECTIONS (既定 3), HISTORY_WRITER_FETCH_MESSAGES (既定 32)
# DLQ: cargo run -p hrmonitor -- history-dlq list 50 / history-dlq replay <seq>...

# Migration
cd backend && cargo run -p hrmonitor -- migrate
# DATABASE_URL 環境変数

# 管理リスナーの bind 先 (同一ホストで複数ロールを別プロセス起動するとき): ADMIN_ADDR=0.0.0.0:9091

# Frontend (Vite dev server。/api は :3001、/api/ws は :3002 へプロキシ)
cd frontend && npm run dev
# lint / test / build: npm run lint && npm run test && npm run build
# 整形・自動修正: npm run lint:fix (Biome)

# Docker (requires Docker Compose v2.20.0+)
docker compose up --build
```

## API エンドポイント

- `GET /api/auth/login/discord?return_to=&tz=`, `GET /api/auth/callback/discord`
- `POST /api/auth/logout`, `POST /api/auth/logout-all`, `GET /api/auth/session`
- `GET /api/users/{id}` (閲覧、`{id}` に `me` 可), `PATCH /api/users/me` (`heart_rate_zones` で心拍ゾーンの名前・しきい値)
- `GET/PUT/DELETE /api/users/me/pulsoid-token`
- `GET /api/users/{id}/heart-rates?period=&to=`, `GET /api/users/{id}/heart-rates/by-date?date=` (`{id}` に `me` 可)
- `GET /api/users/{id}/heart-rates/daily-stats?date=`, `GET /api/users/{id}/heart-rates/minute-stats?period=&to=`
  (期間系 4 本 (グループ版含む) は任意の `to` (Unix 秒) で窓の右端を指定。省略 = 現在、未来は現在に丸め、0 以下は 400)
- `GET/POST /api/users/me/ingest-tokens`, `DELETE /api/users/me/ingest-tokens/{id}`
- `POST /api/ingest/heart-rates` (Bearer `hrm_...` のみ。Origin 検証なし)
- `WS /api/ws/me`, `WS /api/ws/users/{id}`, `WS /api/ws/groups/{id}`

## アーキテクチャ要点

- 可観測性: `hrmonitor` が 1 回だけ `common::telemetry` でログ初期化 (`LOG_FORMAT=json` で JSON)。`/metrics` と `/healthz` は
  **内部専用の `:9090`** でプロセスに 1 つ (`all` では全ロールのメトリクスが 1 エンドポイントに出る。Compose は `expose` のみ、nginx はルーティングしない)。api-backend は `X-Request-Id`
  (nginx が `$request_id` を付与、無ければ UUID) を span に載せ全ログに付与し、レスポンスにも返す。
  メトリクスのラベル値は固定文字列のみ (ユーザー ID・生パス禁止。route は `MatchedPath`)。一覧は docs/architecture.md「可観測性」

- 認証: Rust に集約。Discord OAuth (Authorization Code + PKCE S256) → Redis の不透明サーバーサイドセッション
  - トークン: CSPRNG 256 bit、base64url (パディングなし 43 文字)。Cookie `__Host-hrmonitor_session` (Secure / HttpOnly / SameSite=Lax / Path=/、Domain なし)
  - Redis にはトークンの SHA-256 のみ保存。**毎リクエスト Redis を参照** (プロセス内キャッシュなし)。30 日の絶対期限、延長なし、アイドルタイムアウトなし
  - 401 = 未認証 (Cookie なし / 不正 / 不在 / 期限切れ)、403 = 権限なし、503 = Redis 障害 (Cookie を消さず、リクエストも通さない)
  - ログインごとに必ず新トークン (セッション固定対策)。旧リフレッシュ Cookie `__Host-hrmonitor_refresh` は読まずに削除するだけ
  - `/api/auth/*` も含め全 `/api/*` (WS 以外) は nginx が backend にプロキシ、`/api/ws/*` は ws-gateway
  - OAuth `state` はブラウザ nonce Cookie (`__Host-hrmonitor_oauth`) と束縛 (RFC 9700 §2.1、login CSRF 対策)
  - 作成 / 失効 / 全失効は `common::session` の Lua (`CREATE_SCRIPT` / `REVOKE_SCRIPT` / `REVOKE_ALL_SCRIPT`)。失効は同じスクリプト内で PUBLISH。
    索引 ZSET は書き込みごとに期限切れを掃除。KEYS / 全件 SCAN / FLUSH は使わない
  - 1 ユーザー最大 `MAX_SESSIONS_PER_USER` (30)。超過分は CREATE_SCRIPT 内で古い順に失効 + PUBLISH (新規セッション自身は対象外)
  - logout は冪等 (204)、logout-all は自分の全セッション。どちらも Redis 失敗時は 503 で Cookie を残す。
    logout-all の 401 は「何も失効していない」ので SPA は成功扱いせず、`/login?error=logout_all_incomplete` へ
  - セッション Cookie を消すのは logout / logout-all の 204 だけ (`/api/auth/session` の 401 でも消さない。複数タブの競合対策)
  - AOF everysec: クラッシュで最悪 1 秒分の作成・失効が失われうる (docs/architecture.md)
  - **認可** (グループ所属・心拍公開範囲) は従来どおりリクエストごとに DB を参照する
  - users (1:N) accounts のリレーション。`accounts (provider, provider_account_id)` で既存ユーザーを引き当てる
- `hrmonitor` コンテナ (3001 / 3002 / 9090) は Docker 内部ネットワーク限定 (expose のみ、ports なし)
- 公開ホストは 1 つ: `/*` は Cloudflare Workers (SPA)、`/api/*` は Worker を通らず cloudflared → nginx。nginx はオリジンの唯一の入口 (リバースプロキシ + SPA 配信)
  - `add_header` を持つ location では生成済みの `/etc/nginx/security-headers.conf` を include する
- cloudflared トンネルで nginx を公開
- サービス間通信: NATS (Core NATS。心拍履歴だけ JetStream `hr.history.v1` / DLQ `hr.history.dlq.v1`)
  - `hr.received.<user_id>`: pulsoid-ingest / api-backend (ingest API) → ws-gateway (心拍データ、WS broadcast 用。サブジェクトは `subjects::hr_received_for` で組み立てる)
  - `pulsoid.connection.changed`: api-backend / pulsoid-ingest (refresher) → pulsoid-ingest (トークン変更通知)
  - `perm.changed`: api-backend → ws-gateway (閲覧権限に関わる変更。ヒントのみで ws-gateway は DB を引き直す)
- OAuth token refresh は pulsoid-ingest 内の refresher が DB スキャンで proactive に実行 (NATS 要求経路は廃止)
- Latest heart rate は WebSocket でリアルタイム配信 (NATS → Redis → broadcast → WS push、ws-gateway 担当)
- Origin 検証は `common::origin`。api-backend は unsafe メソッドのみ (`require_origin_unsafe`)、ws-gateway は全リクエスト (`require_origin_always`)
  - `PUBLIC_ORIGIN` と完全一致しなければ 403。Origin 欠落も 403 (fail-closed)。CORS レイヤーは無い
  - GET の OAuth コールバックは safe メソッドなので自然に対象外 (CSRF 対策は state + nonce + PKCE が担う)
  - axum 0.8 では**最後に付けた `.layer()` が最外**。Origin 検証を後から付けて認証より先に走らせている
- 心拍更新フロー: Pulsoid WS / ingest API → `common::ingest` (Redis latest_bpm を「キャッシュより古くなければ」更新 → 更新時のみ NATS publish。
  DB 保存は ingest API では同期、pulsoid-ingest では JetStream → history-writer で平常 1〜2 秒遅延、DB 障害中は最大 24h 保持) → ws-gateway broadcast → 購読クライアントにpush
- 日別統計 (`daily-stats`) は `heart_rate_1m` から計算 (生データと完全一致)。集約のリフレッシュ窓は 48 時間 (ingest API の 24h バックフィルと JetStream の 24h 保持を取りこぼさない。それより古い行は writer が明示リフレッシュ)
- TimescaleDB 拡張の更新: one-shot の `timescaledb-upgrade` (`timescaledb` と同じイメージ、`scripts/upgrade-timescaledb.sh`) が
  `migration` の前に毎回走り、全 DB で `default_version` まで `ALTER EXTENSION timescaledb UPDATE` (不要なら no-op)。メジャー変更・ダウングレード・
  プレリリースは全 DB を検証した時点で何も変えずに失敗。イメージ名は compose 2 か所 + CI に直書き (Renovate はアンカーを追えない。CI が一致を検査)。
  Renovate は `-pgNN` を compatibility として扱い PostgreSQL メジャーは提案しない、TimescaleDB メジャーは Dashboard 承認制。
  CI の `TimescaleDB upgrade` ジョブが base の旧イメージ → PR のイメージで実アップグレードを試験 (docs/architecture.md「TimescaleDB の更新」)
- DB マイグレーション: migration crate を `hrmonitor migrate` で実行。Compose の `migration` サービスは `hrmonitor` と同じイメージ
  (`pull_policy: never`、自前のビルド無し) で、`timescaledb-upgrade` の成功後に走る。`hrmonitor` は service_completed_successfully で依存
- 共通 web コード (error / auth / access / origin) は `common` crate の `web` feature 配下。`AppError` / `AuthConfig` / `require_auth` / `AuthContext` / `UserIdParam` / `ensure_can_view_user` / `ensure_active_member` / `OriginContext` を api-backend と ws-gateway が共有利用
- `common` の feature 分割: `web` (セッション検証) と `session-issue` (作成・失効)。ws-gateway crate は前者だけを有効にするため、
  ws 専用ビルドの `hrmonitor` にはセッションを発行するコードが含まれない (規約ではなくコンパイル時の保証。CI で検査)

## 実装状況

- [x] Backend: DB初期化、モデル、エラーハンドリング
- [x] Backend: 全 API エンドポイント (users, pulsoid-token, heart_rates, ws)
- [x] WS Gateway: Redis キャッシュ warm-up + WebSocket 配信 (NATS 経由) を api-backend から分離
- [x] Pulsoid Ingest: Pulsoid WebSocket ワーカー + WorkerManager + reconciliation
- [x] Pulsoid Ingest: OAuth token 期限の passive 検知 (WS 接続見送り + revision 世代交代)
- [x] Pulsoid Refresher: 60 秒定期スキャン + advisory lock + proactive OAuth refresh (pulsoid-ingest に統合済み)
- [x] Frontend: 自分のページ (/me) — WS でリアルタイム BPM
- [x] Frontend: ユーザー詳細ページ (/users/[id]) — グラフ、トークン管理、WS
- [x] nginx: リバースプロキシ (HTTP API, WebSocket) + 静的ファイル配信
- [x] Docker: Dockerfile (backend 1 本 + nginx), docker-compose.yml, cloudflared, redis (AOF), nats
- [x] 単一バイナリ `hrmonitor` (all / api / ws / ingest / migrate)、ロール crate のライブラリ化、nginx 上流の環境変数化
- [x] Auth: Discord OAuth (PKCE + nonce 束縛) を Rust に集約
- [x] Auth: JWT + リフレッシュ回転を廃止し、Redis の不透明サーバーサイドセッションへ移行 (logout-all、WS の Pub/Sub 失効)
- [x] Auth: ログインページ、ナビバー、ルート保護 (SPA 側は UI 制御のみ)
- [x] Auth: nginx /api/auth/ を backend へルーティング + セキュリティヘッダ
- [x] Frontend: Next.js → Vite SPA 移行 (本番から Node.js を排除)
- [x] Ingest: 書き込みパイプラインを `common::ingest` に共通化 + 自前クライアント API (`ingest_tokens`, `/settings` で発行・失効)
- [x] 可観測性: 構造化ログ (`LOG_FORMAT`)、リクエスト ID、`:9090/metrics`、pulsoid-ingest の Healthcheck
- [x] 履歴保存: BatchWriter → JetStream 永続キュー + history-writer ロール (DLQ、48h 集約窓、36h キャッシュ境界、検証結果は docs/history-jetstream-validation.md)
- [x] TimescaleDB 拡張の自動更新 (`timescaledb-upgrade`)、Renovate の packageRules、CI の実アップグレード試験
- [ ] Cloudflare Access: `/api/ingest/*` 用ルール (Bypass + WAF、または Service Token) — ダッシュボードで設定 (docs/architecture.md)
- [ ] README.md 更新
- [ ] E2E テスト (実際の Pulsoid トークンで動作確認)

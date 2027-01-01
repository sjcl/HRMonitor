# HRMonitor

Pulsoid WebSocket から心拍数データをリアルタイム収集し、TimescaleDB に保存、WebSocket でブラウザにプッシュ配信する心拍モニタリングシステム。Discord OAuth によるユーザー認証付き。

## プロジェクト構成

```
backend/
  hrmonitor/          単一バイナリ。`hrmonitor all|api|ws|ingest|history-writer|migrate` でロールを選ぶ
  common/             共有 crate (セッション, Origin 検証, OAuth, NATS メッセージ型, トークン暗号化)
  api-backend/        api ロール: HTTP API + 認証 (Discord OAuth / セッション発行・失効) — ポート 3001
  ws-gateway/         ws ロール: WebSocket 配信専用 — ポート 3002
  pulsoid-ingest/     ingest ロール: Pulsoid WS ingest + OAuth トークン定期リフレッシュ + 心拍履歴を JetStream へ publish
  history-writer/     history-writer ロール: JetStream の心拍履歴を TimescaleDB に保存 (複数起動可)、DLQ 管理コマンド
  migration/          migrate: DB マイグレーション
  Dockerfile          全ロール共通のイメージ (cargo build -p hrmonitor 1 回)
frontend/           Vite + React SPA (ビルド成果物のみを配信。本番に Node.js は常駐しない)
nats/               NATS 設定 (JetStream 有効)
nginx/              Nginx (リバースプロキシ + ローカル用の SPA 配信) — ポート 80
docs/               仕様書 (API, アーキテクチャ, スキーマ)
```

## 技術スタック

### Backend

- Rust (edition 2024), axum 0.8, tokio, sqlx 0.8 (PostgreSQL)
- TimescaleDB (PostgreSQL 18) — `heart_rate_records` は hypertable
- Redis — 最新心拍数キャッシュ + **ログインセッション** (唯一の保存先、AOF 有効)
- NATS — サービス間通信 (Core NATS)。Pulsoid の心拍履歴は JetStream の永続キュー経由で保存 (DB 障害中も最大 24 時間保持)
- 認証: Redis に保存する不透明セッショントークン (サーバーサイドセッション)
- Pulsoid OAuth トークン暗号化: AES-256-GCM

### Frontend

- Vite 8, React 19, TypeScript 6
- React Router 8 (ライブラリモード)
- TanStack React Query 5 (データ取得)
- Recharts 3 (心拍グラフ)
- Tailwind CSS 4
- Vitest + Testing Library, Biome (lint + format)

## アーキテクチャ

```
ブラウザ
  ↓ HTTP / WebSocket
[Cloudflare]
  ├── /*              → [Workers Static Assets] SPA (frontend/wrangler.jsonc)
  └── /api/*, /healthz → Worker を通さずオリジンへ (cloudflared)
                          ↓
[Nginx :80] ─── オリジンの唯一の入口 (ローカルでは SPA も配信)
  ├── /assets/*       → SPA の静的アセット (365日 immutable キャッシュ)
  ├── /api/auth/*     → [api-backend :3001] (Discord OAuth / セッション)
  ├── /api/ws/*       → [ws-gateway :3002]  (WebSocket upgrade)
  ├── /api/*          → [api-backend :3001] (REST API)
  ├── /healthz        → [api-backend :3001]
  └── /*              → index.html (SPA フォールバック, no-cache)

[pulsoid-ingest] ←── WebSocket ──→ Pulsoid API
  ├── キャッシュ更新 → Redis
  ├── NATS publish → [ws-gateway] → 接続中のブラウザへプッシュ
  └── JetStream HR_HISTORY → [history-writer] → TimescaleDB
```

## 認証

### 全体像

ブラウザの認証は **Redis に保存するサーバーサイドセッション** です。JWT やリフレッシュトークンはありません。

| 項目 | 内容 |
|---|---|
| トークン | CSPRNG 256 bit を base64url (パディングなし, 43 文字) にしたもの。意味を持たない不透明な値 |
| Cookie | `__Host-hrmonitor_session` — `Secure; HttpOnly; SameSite=Lax; Path=/`、`Domain` なし |
| 有効期限 | ログインから **30 日の絶対期限**。アクセスしても延長しない (アイドルタイムアウトなし) |
| 同時セッション数 | 1 ユーザー 30 まで。超えるログインでは最も古いセッションを失効させる |
| サーバー側の保存 | Redis にトークンの **SHA-256 ハッシュのみ** を保存。平文トークンはどこにも保存・ログ出力しない |
| 検証 | **毎リクエスト Redis を参照**。プロセス内キャッシュなし。期限はサーバー側で判定 |

認可 (グループ所属・心拍公開範囲) はこれまでどおりリクエストごとに PostgreSQL を参照します。

開発時 (`AUTH_INSECURE_DEV_COOKIES=1`, ループバックの `PUBLIC_ORIGIN` のみ) は `__Host-` と `Secure` を外した `hrmonitor_session_dev` を使います。

### Redis のキー

| キー | 型 | 内容 |
|---|---|---|
| `auth:session:v2:{sha256(token)}` | HASH | `user_id`, `created_at`, `expires_at`。`EXPIREAT` = `expires_at` |
| `auth:user_sessions:v2:{user_id}` | ZSET | メンバー = セッションハッシュ、スコア = `expires_at`。キー自体の `EXPIREAT` は最大スコアに追従 |
| `auth:oauth:discord:v1:{state}` | — | OAuth `state` (5 分、変更なし) |

- 作成・失効・全失効はすべて Lua スクリプトで原子的に行い、インデックスの期限切れエントリはそのつど `ZREMRANGEBYSCORE` で掃除します。`KEYS` や全件 SCAN は使いません。
- 失効スクリプトは同じスクリプト内で `PUBLISH auth:session_revoked:v2` するため、「消したのに通知されない」状態になりません。
- 全失効と同時に作成が走っても、作成スクリプトの書き込みは全失効の前後どちらかに丸ごと入ります (中途半端な状態は残らない)。

### Discord OAuth ログイン

1. `GET /api/auth/login/discord` — PKCE (S256) と 1 回限りの `state` を生成し Redis に 5 分保存。ブラウザ用 nonce を `__Host-hrmonitor_oauth` Cookie に発行してから Discord へリダイレクト。
2. `GET /api/auth/callback/discord` — nonce Cookie と Redis 上のハッシュを照合してから `state` を `GETDEL` で消費し、認可コードを交換。`identify` スコープのみを要求し、**Discord のトークンは保存しません**。
3. `users` / `accounts` を upsert し、**毎回新しいセッショントークンを発行** (セッション固定攻撃対策)。ブラウザが古いセッション Cookie を持っていれば、そのセッションは失効させます。

nonce Cookie による束縛は RFC 9700 §2.1 が求めるもので、これがないと攻撃者が開始したログインのコールバック URL を被害者に踏ませる login CSRF を防げません。

### ステータスコード

| 状況 | 応答 |
|---|---|
| Cookie なし・形式不正・存在しない・期限切れのセッション | **401** (SPA はログイン画面へ) |
| 認証済みだが権限なし | **403** |
| Redis 停止・タイムアウト | **503**。Cookie は消さず、リクエストも通さない。SPA はログアウト扱いにせず一時障害として表示・再試行 |

Redis の障害を「セッション失効」とは扱いません。

### ログアウト

- `POST /api/auth/logout` — 現在のセッションを Redis とユーザー索引から削除し、WebSocket に失効を通知し、Cookie を消して 204。冪等 (Cookie なし・不明なセッションでも 204)。Redis 障害時は **503 で Cookie を残す** (成功したように見せると最大 30 日セッションが残るため)。
- `POST /api/auth/logout-all` — 現在のユーザーの全セッション (自分自身を含む) を失効させ、そのユーザーの全 WebSocket を切断します。他のユーザーには影響しません。設定画面の「すべての端末からログアウト」(確認ダイアログ付き) から実行します。
  このブラウザのセッションが既に切れている場合は 401 になり**何も失効しません**。SPA はその旨を表示してログイン画面へ送り、再ログイン後に設定画面へ戻します。
- セッション Cookie を消すのは logout / logout-all だけです。`/api/auth/session` などの 401 では消しません (複数タブで、遅れた 401 が別タブの新しいログインを消さないため)。

どちらも Origin 検証 (CSRF 対策) の対象です。

### WebSocket

- upgrade 時に Cookie のセッションを Redis で検証し、ユーザー・セッション ID・期限を接続に結び付けます。
- 失効は Redis Pub/Sub (`auth:session_revoked:v2`) で全 ws-gateway インスタンスに届き、該当セッション (logout-all ならそのユーザーの全セッション) の接続だけを close code **4401** で切断します。
- 絶対期限に達した接続も 4401 で切断します。
- 約 30 秒ごとに Redis を再確認します (`/api/ws/me` も含む)。Pub/Sub を取りこぼしても最大 30 秒で切断されます。
- 接続と失効の競合: 失効イベントを購読した**後**にもう一度セッションを読み直すので、upgrade 直後の失効も見逃しません。イベントはセッション ID 単位なので、古いセッションの失効イベントが新しいセッションの接続を切ることはありません。
- Redis に再確認できない状態が 2 回続くと **1013** (Try Again Later) で切断します。障害中に配信を続けっぱなしにはしません。障害中の新規 upgrade は 503。
- 閲覧権限を失った場合は従来どおり **4403**。

### Pulsoid OAuth (心拍データ連携)

- アクセストークン・リフレッシュトークンは AES-256-GCM (`TOKEN_ENCRYPTION_KEY`) で暗号化し `pulsoid_connections` テーブルに保存

### 障害時の挙動

| 状況 | 挙動 |
|---|---|
| Redis 停止中 | 認証が必要な API は 503、新規 WebSocket は 503、既存 WebSocket は再確認 2 回失敗で 1013。ログアウトも 503、ログインは開始できない。Cookie は消えず、復旧すればそのまま使える |
| Redis 再起動 (AOF 有効) | `appendfsync everysec` のため最悪 1 秒分の書き込みが失われる。**直前 1 秒以内に作成されたセッションは消え (再ログインが必要)、直前 1 秒以内に失効させたセッションは復活しうる** (期限までは有効。気になる場合は再度ログアウト / 全端末ログアウトする) |
| Redis データ全損 | 全ユーザーが再ログイン。永続データ (PostgreSQL) には影響しない |

## セットアップ

### 1. 環境変数の設定

```bash
cp .env.example .env
```

| 変数名 | 説明 | 生成方法 |
|--------|------|----------|
| `PUBLIC_ORIGIN` | 公開オリジン。Origin 検証・Cookie 属性・`return_to` 検証に使用 | 例: `http://localhost:3000` |
| `AUTH_INSECURE_DEV_COOKIES` | 開発時のみ `1`。ループバックオリジン以外では起動拒否 | 本番では設定しない |
| `DISCORD_CLIENT_ID` / `DISCORD_CLIENT_SECRET` | Discord OAuth 資格情報 | [Discord Developer Portal](https://discord.com/developers/applications) |
| `DISCORD_REDIRECT_URI` | Discord のリダイレクト URI | 例: `http://localhost:3000/api/auth/callback/discord` |
| `PULSOID_CLIENT_ID` / `PULSOID_CLIENT_SECRET` | Pulsoid OAuth 資格情報 | [Pulsoid Developer](https://pulsoid.net/ui/keys) |
| `PULSOID_REDIRECT_URI` | Pulsoid のコールバック URI | 例: `https://yourdomain.com/api/oauth/pulsoid/callback` |
| `TOKEN_ENCRYPTION_KEY` | Pulsoid トークン暗号化キー (AES-256) | `openssl rand -base64 32` |
| `CLOUDFLARE_TUNNEL_TOKEN` | Cloudflare Tunnel トークン (本番のみ) | [Cloudflare Zero Trust](https://one.dash.cloudflare.com/) |

Discord Developer Portal の **OAuth2 → Redirects** に `DISCORD_REDIRECT_URI` と完全に同じ値を登録してください。

> **Note:** `DATABASE_URL`, `REDIS_URL`, `NATS_URL`, `RUST_LOG` は docker-compose.yml 内で自動設定されるため `.env` への記載は不要です。

### 2. Docker で起動 (推奨)

```bash
docker compose up --build
```

http://localhost:3000 でアクセスできます。

> Compose のプロジェクト名は `docker-compose.yml` の `name: hrmonitor` で固定しています。ボリューム名 (`hrmonitor_ts-data-pg18` など) は
> クローン先のディレクトリ名に依存しないので、リポジトリ名 (HeartMux) のディレクトリに clone し直しても既存のデータをそのまま使います。

### 3. 本番環境 (Cloudflare Tunnel)

```bash
docker compose -f docker-compose.yml --profile prod up --build
```

> `-f docker-compose.yml` を明示指定することで `docker-compose.override.yml` の読み込みをスキップし、Nginx ポートをホストに公開しません。開発用の `AUTH_INSECURE_DEV_COOKIES` も適用されないため、`__Host-` 付きの Secure Cookie が使われます。

フロントエンドは Cloudflare Workers から配信します。

```bash
cd frontend
npm ci
npx wrangler login   # 初回のみ
npm run deploy       # ビルド (dist/_headers も生成) + wrangler deploy
```

Cloudflare ダッシュボードの Workers Routes で、同じホストに次のルートを設定します (Custom Domain ではなく Route)。

| ルート | Worker |
|---|---|
| `<host>/*` | `hrmonitor-frontend` |
| `<host>/api/*` | なし (None) — 必須。オリジンの nginx へ流す |
| `<host>/healthz` | なし (None) — 外部から死活監視する場合 |

`curl -sI https://<host>/api/auth/session` が `401` (JSON) なら設定済みです。HTML が返る場合は `/api/*` の除外ルートが効いていません。
セキュリティヘッダは `config/security-headers.json` で管理します。ビルド時に nginx と Workers の設定を生成し、CI で両方の HTTP レスポンスを検査します。

サービスの表示名 (タイトル・ロゴ横の文字・ページタイトル) は `config/brand.json` の `name` で変更できます。ビルド時に SPA に埋め込まれます。

### 4. ローカル開発

```bash
# バックエンド全ロール (api :3001 + ws :3002 + ingest + history-writer、:9090 に /metrics)
# NATS は JetStream 有効で起動しておく (例: docker run -p 4222:4222 nats:2.15.4-alpine -js)
# .env の値 (DISCORD_* / PULSOID_* / TOKEN_ENCRYPTION_KEY) も環境変数で渡す
cd backend
DATABASE_URL=postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor \
REDIS_URL=redis://localhost:6379 \
NATS_URL=nats://localhost:4222 \
PUBLIC_ORIGIN=http://localhost:3000 \
AUTH_INSECURE_DEV_COOKIES=1 \
cargo run -p hrmonitor -- all
# 1 ロールだけなら `-- api` / `-- ws` / `-- ingest` / `-- history-writer`。マイグレーションは `-- migrate`

# frontend (Vite dev server; /api は上記サービスへプロキシされます)
cd frontend
npm install
npm run dev
```

### テスト

```bash
cd backend
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
REDIS_URL=redis://127.0.0.1:6379 \
DATABASE_URL=postgres://hrmonitor:hrmonitor@127.0.0.1:5432/hrmonitor \
NATS_URL=nats://127.0.0.1:4222 \
cargo test   # 未設定の依存先を使うテストはスキップされます (CI では必須。NATS は JetStream 有効)

cd frontend
npm run lint && npm run test && npm run build
```

## 旧認証 (JWT + リフレッシュ) からの移行

後方互換はありません。デプロイ後、**全ユーザーが 1 回再ログイン**します。

1. **api と ws を同時にデプロイ** してください (`hrmonitor all` なら 1 コンテナの再起動で済みます)。
   新旧が混在すると、新 api が発行したセッション Cookie を旧 ws が JWT として検証できず (またはその逆)、WebSocket の upgrade が 401 になり続けます。
   分割デプロイでは、旧 api / ws を止めてから新しいものを起動するのが最も単純です。
2. 旧 JWT Cookie は新しいコードでは形式不正として **401** になり、SPA がログイン画面へ送ります。
   旧リフレッシュ Cookie (`__Host-hrmonitor_refresh`) は読まれず、ログイン・ログアウト・`/api/auth/session` の応答で削除されます。
3. `.env` から `JWT_*` と `REFRESH_*` を削除してください (読まれないので残っていても動作はします)。
4. Redis の名前空間は分けてあります (新: `auth:session:v2:*` / `auth:user_sessions:v2:*`)。旧キー (`auth:session:v1:*`, `auth:rotation:v1:*` など) は読まれず、最長 30 日で TTL により消えます。
   すぐに消したい場合は `SCAN` + `UNLINK` で旧プレフィックスだけを削除してください。**`FLUSHALL` / `FLUSHDB` は使わないでください** (最新心拍キャッシュや新しいセッションも消えます)。

   ```bash
   redis-cli --scan --pattern 'auth:session:v1:*' | xargs -r -n 100 redis-cli UNLINK
   redis-cli --scan --pattern 'auth:rotation:v1:*' | xargs -r -n 100 redis-cli UNLINK
   ```

PostgreSQL のデータ (ユーザー・心拍・グループ・Pulsoid 連携) には影響しません。

## Docker サービス一覧

| サービス | イメージ | 説明 |
|----------|---------|------|
| `timescaledb` | `timescale/timescaledb:2.29.2-pg18` | TimescaleDB (PostgreSQL 18) |
| `redis` | `redis:8.8.0-alpine` | 最新心拍キャッシュ + ログインセッション (AOF 有効) |
| `nats` | `nats:2.15.4-alpine` | サービス間メッセージング + JetStream (心拍履歴の永続キュー、`nats-data` ボリューム) |
| `timescaledb-upgrade` | `timescaledb` と同じイメージ | 起動時に一度だけ、各 DB の TimescaleDB 拡張をイメージのバージョンへ更新 (`scripts/upgrade-timescaledb.sh`)。更新不要なら何もしない |
| `migration` | `hrmonitor` と同じイメージ | `hrmonitor migrate` (`timescaledb-upgrade` の成功後に一度だけ実行) |
| `hrmonitor` | ビルド: `./backend` (`backend/Dockerfile`) | `hrmonitor all`: HTTP API + 認証 (:3001)、WebSocket 配信 (:3002)、Pulsoid WS 取り込み + トークン更新、履歴の保存 (history-writer)。`/metrics` は :9090 |
| `nginx` | ビルド: `.` (`nginx/Dockerfile`) | リバースプロキシ + SPA 配信 (本番の SPA は Workers)。上流は `API_UPSTREAM` / `WS_UPSTREAM` (既定 `hrmonitor:3001` / `hrmonitor:3002`) |
| `cloudflared` | `cloudflare/cloudflared:latest` | Cloudflare Tunnel (prod プロファイル) |

SPA は静的ファイル (Workers Static Assets / nginx イメージ) なので、**本番環境に Node.js プロセスは存在しません**。

ロールを別コンテナに分ける場合は、同じイメージを `command: ["hrmonitor", "api"]` / `["hrmonitor", "ws"]` / `["hrmonitor", "ingest"]` / `["hrmonitor", "history-writer"]` で起動し (history-writer は複数起動可)、
nginx の `API_UPSTREAM` / `WS_UPSTREAM` をそれぞれのサービスに向けます (nginx の設定ファイルは変更不要)。
`ws` 専用ビルド (`cargo build -p hrmonitor --no-default-features --features ws`) にはセッションを発行・失効するコードが含まれません。

## API エンドポイント

### 認証

| メソッド | パス | 説明 |
|---------|------|------|
| `GET` | `/api/auth/login/discord` | Discord 認可画面へリダイレクト |
| `GET` | `/api/auth/callback/discord` | OAuth コールバック |
| `POST` | `/api/auth/logout` | 現在のセッションを失効 |
| `POST` | `/api/auth/logout-all` | 自分の全セッションを失効 |
| `GET` | `/api/auth/session` | セッションの有効性確認 (200 / 401 / 503) |

### REST API

| メソッド | パス | 説明 |
|---------|------|------|
| `GET` / `PATCH` | `/api/users/me` | 自分のプロフィール |
| `GET` | `/api/users/{id}/heart-rate-profile` | 表示用プロフィール |
| `GET` / `PUT` / `DELETE` | `/api/users/me/pulsoid-token` | Pulsoid トークン管理 |
| `GET` | `/api/users/{id}/heart-rates?period=` | 心拍データ (期間指定) |
| `GET` | `/api/users/{id}/heart-rates/by-date?date=` | 心拍データ (日付指定) |
| `GET` | `/api/users/{id}/heart-rates/daily-stats?date=` | 日別統計 |
| `GET` | `/api/users/{id}/heart-rates/minute-stats?period=` | 分単位集計 |
| `GET` / `POST` | `/api/groups` | グループ一覧・作成 |
| `GET` / `PATCH` / `DELETE` | `/api/groups/{id}` | グループ操作 |
| `PATCH` / `DELETE` | `/api/groups/{id}/members/me` | 共有設定・退出 |
| `GET` / `POST` | `/api/groups/{id}/invites` | 招待の一覧・作成 |
| `GET` / `POST` | `/api/invites/{token}` | 招待情報・受諾 |

### Pulsoid OAuth

| メソッド | パス | 説明 |
|---------|------|------|
| `POST` | `/api/oauth/pulsoid/connect` | 接続リクエスト作成 |
| `GET` | `/api/oauth/pulsoid/connect/{request_id}` | Pulsoid 認可画面へリダイレクト |
| `GET` | `/api/oauth/pulsoid/callback` | OAuth コールバック |

### WebSocket

| パス | 説明 |
|------|------|
| `/api/ws/me` | 自分の心拍 |
| `/api/ws/users/{id}` | 特定ユーザーの心拍 |
| `/api/ws/groups/{id}` | グループの心拍 |

close code: **4401** セッション終了 (ログアウト・期限切れ。SPA はセッションを確認し、401 ならログイン画面へ) / **4403** 閲覧権限の喪失 (再接続しない) / **1013** 一時障害 (バックオフして再接続)。

## ドキュメント

- [API 仕様](docs/api.md)
- [アーキテクチャ](docs/architecture.md)
- [DB スキーマ](docs/schema.sql)

## ライセンス

[MIT](LICENSE.md)

# アーキテクチャ

## 概要

Pulsoid から心拍数を取り込み、TimescaleDB に保存し、WebSocket でブラウザへプッシュ配信する。認証は Rust バックエンドが所有し、フロントエンドは静的な SPA として配信される。

```
                      ┌──────────────────────────┐
   ブラウザ ──────────▶│ Cloudflare (同一ホスト)   │
                      │  <host>/*     → Worker    │── 静的 SPA (Workers Static Assets, frontend/wrangler.jsonc)
                      │  <host>/api/* → Worker なし│
                      └────────┬─────────────────┘
                               ▼ (/api/*, /healthz)
                      ┌─────────────────┐
                      │  cloudflared    │  (prod プロファイルのみ)
                      └────────┬────────┘
                               ▼
                      ┌─────────────────┐
                      │  nginx :80      │  オリジンの唯一の入口
                      └────────┬────────┘
        ┌──────────────────────┼──────────────────────┐
        ▼                      ▼                      ▼
  /assets/*, /*         /api/auth/*, /api/*      /api/ws/*
  静的 SPA (dist)※      API_UPSTREAM             WS_UPSTREAM
                        (既定 hrmonitor:3001)    (既定 hrmonitor:3002)
                      ┌────────┴──────────────────────┴───────┐
                      │ hrmonitor all (1 プロセス)             │
                      │   api ロール  (api-backend)    :3001   │
                      │   ws ロール   (ws-gateway)     :3002   │
                      │   ingest ロール (pulsoid-ingest)       │──── Pulsoid WebSocket / OAuth
                      │   history-writer ロール                │
                      │   :9090 /metrics /healthz (全ロール共通)│
                      └────────┬──────────────────────────────┘
                               ├── TimescaleDB
                               ├── Redis
                               └── NATS (ロール間通信はプロセス内でも NATS 経由。履歴は JetStream の永続キュー)
```

※ 本番の SPA は Cloudflare Workers が配信する (「フロントエンド配信 (Cloudflare Workers)」)。nginx の SPA 配信はローカルの
`docker compose up` と、Worker を通らずオリジンに届いたリクエスト向けに残している。

## サービス

| サービス | 役割 |
|---|---|
| `nginx` | リバースプロキシ、セキュリティヘッダ、SPA の配信 (本番の SPA は Cloudflare Workers。nginx はローカルとオリジン直アクセス用) |
| `hrmonitor` | バックエンド全ロール (`hrmonitor all`)。下表のロールを 1 プロセスで並列起動 |
| `timescaledb-upgrade` | `timescaledb` と同じイメージで `scripts/upgrade-timescaledb.sh` を一度だけ実行 (TimescaleDB 拡張の更新、「TimescaleDB の更新」) |
| `migration` | `hrmonitor` と同じイメージで `hrmonitor migrate` を一度だけ実行 (`timescaledb-upgrade` の成功後) |
| `timescaledb` | 心拍時系列 (hypertable) とユーザー / グループ |
| `redis` | 最新心拍キャッシュ + ログインセッション (唯一の保存先、AOF 有効) |
| `nats` | サービス間メッセージング (ライブは Core NATS)。心拍履歴の永続キューに JetStream (File storage、`nats-data` ボリューム、`nats/nats.conf`) |

`nginx` 以外はすべて Docker 内部ネットワークのみ (`expose` のみで `ports` なし)。本番に Node.js プロセスは存在しない — SPA は静的ファイルで、Cloudflare Workers Static Assets (と nginx イメージ) に載る。

### ロールと単一バイナリ

バックエンドは単一バイナリ `hrmonitor` (`backend/hrmonitor`) で、サブコマンドで起動するロールを選ぶ。
各ロールの実装は従来どおり別 crate (ライブラリ) で、モジュール境界は変わらない。

| コマンド | ロール crate | 内容 | ポート |
|---|---|---|---|
| `hrmonitor all` | 下 4 つ | api + ws + ingest + history-writer を 1 プロセスで並列起動 | 3001, 3002, 9090 |
| `hrmonitor api` | `api-backend` | REST API、Discord OAuth、セッションの発行・失効、自前クライアント ingest | 3001, 9090 |
| `hrmonitor ws` | `ws-gateway` | WebSocket 配信専用。セッションは検証のみ (発行・失効しない) | 3002, 9090 |
| `hrmonitor ingest` | `pulsoid-ingest` | Pulsoid WS ワーカー + トークンリフレッシャー + HistoryPublisher (履歴を JetStream へ) | 9090 |
| `hrmonitor history-writer` | `history-writer` | JetStream `HR_HISTORY` を消費して TimescaleDB に保存 (複数起動可) | 9090 |
| `hrmonitor history-dlq list\|replay` | `history-writer` | DLQ の確認・再投入 (管理コマンド、すぐ終了) | — |
| `hrmonitor migrate` | `migration` | マイグレーションを適用して終了 | — |

- **プロセス共通の初期化は `hrmonitor` だけが行う**: ログ初期化、Prometheus recorder、`:9090` 管理リスナー、
  SIGTERM/SIGINT の受信。各ロールは `run(shutdown: CancellationToken)` を公開し、トークンが cancel されたら
  自分のドレインを終えて return する。`all` でも管理リスナーとトークンはプロセスに 1 つだけ。
  `all` は ingest と history-writer を同じプロセスで動かすが、両者の間は JetStream なので分割しても同じ経路になる。
- **ロール間は同一プロセスでも NATS 経由**。`all` と、`api` / `ws` / `ingest` を別コンテナで立てた構成は
  同じコードパスを通る。分割時は nginx の `API_UPSTREAM` / `WS_UPSTREAM` を向け直すだけで、nginx の設定ファイルは変えない
  (`nginx/templates/upstreams.conf.template` を公式イメージの envsubst が起動時に展開する)。
  上流は `server ... resolve` + `zone` で実行中も DNS を引き直す (`resolver` は `/etc/resolv.conf` 由来の `NGINX_LOCAL_RESOLVERS`、
  Compose では 127.0.0.11。`valid=10s`)。デプロイで `hrmonitor` コンテナが作り直されて IP が変わっても nginx の再起動は不要で、
  最長 ~10 秒で新しいアドレスへ移る。名前が引けなくても nginx は起動し、引けるまでは 502 (WS は 503)。nginx 1.27.3 以上が必要
- **終了**: シグナルで共通トークンを cancel → 全ロールのドレイン完了を待つ → 最後に管理リスナーを止める
  (ドレイン中の scrape にも応答する)。api / ws は数秒以内、ingest は実行中のトークンリフレッシュを待つため最大 ~30 秒。
  Compose の `stop_grace_period: 45s` はこのため。ingest は先にワーカーを生み得るタスク (NATS 購読・定期 reconcile) を止めてから
  ワーカーを止める (`all` では他ロールのドレイン中もプロセスが生きているため)。
- **障害時**: ロールが起動時に panic した (環境変数の欠落など) 場合、またはトークン cancel 前に return した場合はプロセス全体を
  exit 1 で落とす (`spawn_critical_task`)。`all` が一部のロール欠けのまま動き続けることはない。
- **DB プールはロールごとに独立**: api 5 (`API_DB_MAX_CONNECTIONS`)、ws 10 (`WS_DB_MAX_CONNECTIONS`)、
  ingest 5 (`INGEST_DB_MAX_CONNECTIONS`) + リフレッシュ用 `2 × REFRESH_CONCURRENCY + 4`、history-writer 3
  (`HISTORY_WRITER_DB_MAX_CONNECTIONS`)。`all` の既定合計は 47 本で、
  PostgreSQL 既定の `max_connections` (100) に収まる。互いにプールを食い合わない。
- **Cargo feature**: `hrmonitor` は `api` / `ws` / `ingest` / `history-writer` / `migrate` の feature を持ち、既定は全部入り (Docker イメージもこれ)。
  `--no-default-features --features ws` でビルドすると `api-backend` がリンクされず `common` も `session-issue` 無しでコンパイルされるので、
  セッションを作成・失効させるコードがバイナリに存在しない (下記「feature の分離」)。CI がこれを検査する。

## 認証アーキテクチャ

### 設計の要点

認証 (このリクエストは誰か) と認可 (この人はこれを見てよいか) を分離している。

- **認証**は Redis に保存したサーバーサイドセッション。Cookie には意味を持たない不透明なトークンだけが載り、**毎リクエスト Redis を引く**
  (プロセス内キャッシュなし)。Redis がセッションの唯一の保存先で、PostgreSQL には複製しない。
- **認可**は毎回データベースを参照する。グループ所属や心拍公開範囲は変わりうるため、セッションには権限情報を持たせない。

以前の Ed25519 JWT (30 分) + Redis リフレッシュセッション (ローテーション / grace / 再利用検知) は廃止した。
ログアウトや全端末ログアウトが**即時に**効くこと (JWT は最大 30 分残った) と、鍵管理・ローテーションの運用をなくすことが目的である。

### セッショントークンと Cookie

| 項目 | 内容 |
|---|---|
| 生成 | OS の CSPRNG から 32 バイト (256 bit) |
| 形式 | base64url、パディングなし (43 文字)。それ以外の形はすべて Redis を引く前に 401 |
| Cookie | `__Host-hrmonitor_session`。`Secure; HttpOnly; SameSite=Lax; Path=/`、`Domain` なし |
| サーバー側 | Redis にトークン (デコード後の 32 バイト) の **SHA-256 (hex)** だけを保存。平文は保存しない |
| 有効期限 | ログインから **30 日の絶対期限**。アクセスで延長しない。アイドルタイムアウトなし |
| 期限判定 | サーバー側で `now < expires_at`。Redis の `EXPIREAT` は掃除用で、判定には依存しない |

- ログインのたびに**必ず新しいトークン**を発行する (セッション固定攻撃対策)。Cookie に旧セッションがあれば失効させる (best effort)。
- `Max-Age` は `expires_at - now`。セッションより長く Cookie が残ることはない。
- トークンはログ・トレース・メトリクス・エラーメッセージに出さない。`SessionId` (ハッシュ) の `Debug` も伏せ字にしてある。
- 旧リフレッシュ Cookie (`__Host-hrmonitor_refresh`) は読まない。ログイン・ログアウト・`/api/auth/session` の応答で削除する。
- セッション Cookie を削除するのは logout / logout-all の 204 だけ。`/api/auth/session` を含む受動的な 401 では消さない。
  複数タブで、古いセッションに対する遅れた 401 が、別タブのログインで入ったばかりの新しい Cookie を消してしまうためである。

開発時は `__Host-` が平文 HTTP で使えないため別名 (`hrmonitor_session_dev` など) に切り替わるが、これは明示的な `AUTH_INSECURE_DEV_COOKIES=1` と、`PUBLIC_ORIGIN` がループバックであることの両方を満たす場合に限られる。それ以外では起動を拒否する。ビルドプロファイル (debug/release) では判定しない — Dockerfile は開発用 compose でも `--release` でビルドするためである。

### Redis のデータ構造

| キー | 型 | 内容 | TTL |
|---|---|---|---|
| `auth:session:v2:{hash}` | HASH | `user_id`, `created_at`, `expires_at` | `EXPIREAT expires_at` |
| `auth:user_sessions:v2:{user_id}` | ZSET | member = `{hash}`、score = `expires_at` | `EXPIREAT` = 最大 score |

操作はすべて Lua スクリプト 1 往復 (`common::session`)。`KEYS` や全件 `SCAN` は使わない。

- **作成** (`CREATE_SCRIPT`): 同じハッシュが既にあれば作らない (衝突時は新しいトークンで 1 回だけやり直す)。HASH を書いて `EXPIREAT`、
  索引から期限切れを `ZREMRANGEBYSCORE -inf now` で掃除してから `ZADD`、索引の `EXPIREAT` を最大 score に合わせる。
  索引は書き込みのたびに掃除され、最後のセッションが切れた時点で索引キーごと消えるので、期限切れエントリが溜まらない。
  さらに有効なセッションが `MAX_SESSIONS_PER_USER` (30) を超えたら、score の小さい順 (= ログインが古い順) に超過分を
  `DEL` + `ZREM` し、まとめて `PUBLISH` する (その端末の WebSocket も 4401 で閉じる)。同じ秒に作られたセッションは score が並ぶが、
  候補を 1 件多く取り新しいセッション自身は飛ばすので、作ったばかりのセッションが追い出されることはない。
  これで索引の大きさ、つまり全失効の Lua ループと Pub/Sub ペイロードは常に 30 件以内に収まる。
- **失効** (`REVOKE_SCRIPT`): HASH から `user_id` を読み、`DEL` + 索引から `ZREM` + 掃除 + `PUBLISH`。冪等 (既に無ければ何もしない)。
- **全失効** (`REVOKE_ALL_SCRIPT`): 索引の全 member の HASH を `DEL`、索引を `DEL`、1 件以上あれば `PUBLISH`。

Lua は Redis 上で直列に実行されるので、作成と全失効が競合しても「全失効より前に作られて消える」か「後に作られて残る」のどちらかになり、
索引に載らない孤児セッション (全失効を逃れるもの) は生じない。失効と通知は同じスクリプト内なので、「消えたのに WebSocket に通知されない」状態もない。

### 検証とステータスコード

`common::auth::require_auth` が Cookie → 形式チェック → SHA-256 → `HMGET user_id expires_at` を行う。

| 結果 | 応答 |
|---|---|
| Cookie なし / 形式不正 / 存在しない / 期限切れ | **401** |
| Redis エラー・タイムアウト | **503**。Cookie は変更せず、リクエストは通さない |
| 認証済みだが権限なし | **403** (存在を隠す場合は 404) |

Redis の障害を失効として扱わない (Cookie を消さない) のが要点である。SPA も 503 をログアウト扱いにせず、一時障害として表示・再試行する。

### feature の分離

- セッションを**作成・失効**させるコード (`generate_token` / `create` / `revoke` / `revoke_all` と Lua) は `common` の `session-issue` feature の中にある。
  有効にするのは api-backend だけで、ws-gateway は検証 (`lookup`) だけを使う。
- `cargo build -p hrmonitor --no-default-features --features ws` の ws 専用バイナリには発行側のコードが存在しない (CI で `cargo tree` により検査)。
  既定の `hrmonitor` (全ロール入り) には api ロール経由で含まれる。
- 鍵の設定は不要になった。`JWT_*` / `REFRESH_*` 環境変数と `gen-keys` / `gen-jwt-key` サブコマンドは削除した。

### Discord OAuth フロー

```
GET /api/auth/login/discord
  ├─ PKCE verifier / challenge (S256) を生成
  ├─ state と nonce を CSPRNG で生成
  ├─ Redis: auth:oauth:discord:v1:{state} = {verifier, SHA-256(nonce), return_to, tz}  TTL 5分
  ├─ Set-Cookie: __Host-hrmonitor_oauth = nonce  (Max-Age 300)
  └─ 302 → Discord

GET /api/auth/callback/discord?code&state
  ├─ nonce Cookie を読む (無ければ失敗)
  ├─ Redis: GETDEL で state を 1 回限り消費
  ├─ nonce のハッシュを定数時間で照合 ← ここが login CSRF 対策 (RFC 9700 §2.1)
  ├─ code + verifier を交換 → identify で Discord プロフィール取得
  ├─ users / accounts を upsert (advisory lock で同時初回ログインを直列化)
  ├─ Cookie に旧セッションがあれば失効 (best effort)
  ├─ 新しいトークンを生成し Redis にセッションを作成 (CREATE_SCRIPT)
  └─ 302 → return_to  (セッション Cookie を発行、旧リフレッシュ Cookie と oauth Cookie を削除)
```

Discord のアクセストークンは `identify` 呼び出し後に破棄し、保存しない。スコープは `identify` のみで、メールアドレスは要求しない。

`return_to` は `PUBLIC_ORIGIN` をベースに URL としてパースし、origin の完全一致を確認する。バックスラッシュや制御文字を含む入力は事前に拒否する (ブラウザ間のパース差異による bypass 対策)。

初回ログイン時のみ、クエリ `?tz=` で渡された IANA タイムゾーンを検証して `users.timezone` に設定する (不正・欠落なら `UTC`)。既存ユーザーのタイムゾーンはログインで上書きしない。

### ログアウト

- `POST /api/auth/logout`: Cookie のセッションを `REVOKE_SCRIPT` で削除 (索引からも除去し、`PUBLISH` で WebSocket に通知) して Cookie を消す。
  `require_auth` の外にあり冪等: Cookie なし・形式不正・既に失効済みでも 204 で Cookie を消す。トークンそのものを持っていなければ
  ハッシュが一致しないので、他人のセッションを消すことはできない。
- `POST /api/auth/logout-all`: 認証必須。現在のユーザーの全セッション (自分を含む) を `REVOKE_ALL_SCRIPT` で削除し、そのユーザーの全 WebSocket を切る。
  他ユーザーの索引には触れない。設定画面に確認ダイアログ付きのボタンがある (端末一覧 UI は持たない)。
  このブラウザのセッションが既に切れていると認証ミドルウェアが 401 を返し、**何も失効しない**。SPA はこれを成功扱いせず、
  「完了していない」旨をログイン画面に表示し、再ログイン後に設定画面へ戻す。
- どちらも Redis の失敗時は **503 を返し、セッション Cookie を残す**。成功したように見せると、Cookie だけ消えてセッションが最大 30 日残るためである。

### 障害時の挙動

| 状況 | 挙動 |
|---|---|
| Redis 停止・タイムアウト | 認証必須の API / `/api/auth/session` / logout / logout-all は 503 (ログインは開始できず、コールバックは `/login?error=unavailable`)。新規 WebSocket は 503、既存 WebSocket は再確認 2 回連続失敗で 1013。Cookie はどこでも消さない |
| Redis 再起動 (AOF `appendfsync everysec`) | セッションは残る。ただしクラッシュ時は最悪 1 秒分の書き込みが失われる: **直前に作成されたセッションは消え** (再ログイン)、**直前に失効させたセッションは復活しうる** (期限まで有効。必要なら再度ログアウト / 全端末ログアウト) |
| Redis データ全損 | 全ユーザーが再ログイン。PostgreSQL のデータには影響しない |

Redis 接続は `redis::aio::ConnectionManager` (`common::redis_conn`) で、接続断を検出すると背後で再接続する。**Redis を再起動してもサービスの再起動は不要**である。以前使っていた `MultiplexedConnection` には自動再接続が無く、Redis 再起動後はプロセスを再起動するまで Redis 処理が失敗し続けていた (`/healthz` は静的な `"ok"` なので、その間もコンテナは正常扱いだった)。

失敗したコマンドは再実行せず呼び出し元に返す。セッション作成・失効の Lua スクリプトを盲目的に再適用しないためであり、再試行は本来それを持つべき層 — 503 を再試行する SPA、WS の再確認、次の Pulsoid フレーム — が担う。再接続の再試行回数を既定の 6 回から 1 回に絞っているのも同じ理由で、この再試行予算は待っているコマンドのレイテンシにそのまま乗るため、Redis 断中は全リクエストが粘らず数秒で 503 を返す。

`/healthz` が Redis を見ないのは意図的である。manager が自力で復帰する以上、復帰中の窓でコンテナを unhealthy にするのは何もしないより悪い。接続の確立自体も遅延評価なので、Redis が落ちている状態でも各サービスは起動する。

### 旧方式からの移行

後方互換はない。デプロイ後は全ユーザーが一度再ログインする。

1. api と ws を**同時に**入れ替える (`hrmonitor all` なら 1 回の再起動)。新旧が混在すると、片方が発行した Cookie をもう片方が検証できず
   WebSocket の upgrade が 401 になり続ける。分割デプロイでは旧 api / ws を止めてから新しいものを起動する。
2. 旧 JWT Cookie は形式不正として 401 → SPA がログイン画面へ。旧リフレッシュ Cookie は応答で削除される。
3. Redis の名前空間は v2 に分けたので、旧キー (`auth:session:v1:*`, `auth:rotation:v1:*`) とは衝突しない。旧キーは読まれず、TTL で最長 30 日以内に消える。
   すぐ消す場合は `SCAN` + `UNLINK` でプレフィックスを限定して削除する。**`FLUSHALL` / `FLUSHDB` は使わない**。
4. `.env` の `JWT_*` / `REFRESH_*` は読まれないので削除してよい。`TOKEN_ENCRYPTION_KEY` (Pulsoid トークン暗号化) と Discord / Pulsoid の OAuth 設定はそのまま使う。

## CSRF / Origin

すべてのブラウザ通信は同じホスト (`PUBLIC_ORIGIN`) に向かう (SPA は Worker、`/api/*` は Worker を通らずオリジンの nginx) ため単一オリジンで、CORS レイヤーは存在しない。

- api-backend: `require_origin_unsafe` — safe メソッド (GET/HEAD/OPTIONS) 以外は `Origin` が `PUBLIC_ORIGIN` と完全一致しなければ 403。欠落も 403。
- ws-gateway: `require_origin_always` — WebSocket のアップグレードは GET だが状態を持つチャネルを開くため、メソッドに関わらず検証する。

OAuth コールバックはトップレベルの GET ナビゲーションで `Origin` を持たないが、safe メソッドなので特別扱いなしに通る。その CSRF 対策は state の 1 回限り消費と nonce 束縛と PKCE が担う。

axum 0.8 では**最後に付けた `.layer()` が最も外側**になる。Origin 検証は認証より後に `.layer()` するため、認証や DB アクセスの前に走る。

ルーターは `compose_app` で 2 つに分けてから merge する。各ガードは merge **前**に各半分へ付けるので、互いに漏れない。

| ルーター | 対象 | ガード |
|---|---|---|
| browser_routes | SPA が Cookie 付きで呼ぶもの全部 (`/api/auth/*`, `/api/users/*`, `/api/groups/*` ...) | `require_origin_unsafe` (+ 保護ルートは `require_auth`) |
| ingest_routes | `POST /api/ingest/heart-rates` | `require_ingest_token` (Bearer のみ) + 16 KiB 本文上限 + `no-store` |

ingest を Origin 検証から外してよいのは、`require_ingest_token` が Cookie を一切読まないから。CSRF はブラウザが自動で付ける資格情報 (Cookie) に相乗りする攻撃なので、
明示的な `Authorization` ヘッダだけで認証する経路には成立しない。逆に Origin 検証を残すと、`Origin` を送らないブラウザ外のクライアントが全員 403 になる。

### Cloudflare Access と `/api/ingest/*`

ホスト全体を Cloudflare Access で保護している場合、ブラウザ外のクライアントは Access のログイン画面を通れないので、
`/api/ingest/*` 用のアプリケーション (パス指定) を別に作る必要がある。これはリポジトリ外 (Cloudflare Zero Trust ダッシュボード) の設定。どちらかを選ぶ:

1. **Bypass**: `<host>/api/ingest/*` に Bypass ポリシー。認証は hrm_ トークンが担う。WAF のレート制限ルール (例: 同一 IP から 60 req/分) を併用し、nginx の `limit_req` より手前で弾く。
   個人が作るクライアントにも配布しやすい。
2. **Service Auth**: `<host>/api/ingest/*` に Service Token を要求するポリシー。クライアントは hrm_ トークンに加えて
   `CF-Access-Client-Id` / `CF-Access-Client-Secret` を送る。エッジで遮断できる代わりに、共有の Service Token をクライアントへ配る必要がある。

いずれの場合も、より具体的なパスのアプリケーションが優先されることを確認すること。

## リアルタイムデータフロー

```
Pulsoid WS → pulsoid-ingest ワーカー ─(即時)→ Redis 更新 (latest_bpm:v2:{user_id}, TTL 6h)
                               │              → NATS publish (hr.received.<user_id>)
                               │                     ↓
                               │                ws-gateway → ユーザー別 broadcast (HrHub) → その user を見ている WS クライアントのみ
                               └─(try_send)→ HistoryPublisher → JetStream HR_HISTORY → history-writer → TimescaleDB
```

pulsoid-ingest はライブ経路と履歴の永続化を分離している:

1. フレームをパース・検証した時点で、ワーカーの `ReceiveClock` から受信時刻 (`received_at_us`、マイクロ秒、ユーザーごとに狭義単調増加) を確定する。
   以後のリトライ・再配信で作り直さない (下記「履歴の到着順と冪等性」)。
2. 履歴行は `HistorySender::enqueue` (`try_send`、容量 `HISTORY_QUEUE_CAPACITY` = 4096) で共有の `HistoryPublisher` に渡す。
   ライブ処理より**先に**投入するので、Redis の遅延が履歴の投入を遅らせることはない。チャネルが満杯ならブロックせず捨てて
   `pulsoid_history_queue_dropped_total` / `pulsoid_history_rows_lost_total` を加算し警告する (警告は過負荷の開始時に 1 回)。
   ワーカーの読み取りループや Ping/Pong は NATS や DB の速度に左右されない。Redis 失敗時も履歴は投入し、フレームのエラー扱いにもしない。
3. 続けて `common::ingest::record_live` (latest_bpm CAS → `hr.received`) を実行する。
   WS 配信のレイテンシは従来どおり。Redis が失敗・200ms 以内に応答しなくてもライブ配信は止めない (下記「Redis 障害時」)。
4. `HistoryPublisher` が行をまとめて JetStream に publish し、`history-writer` が DB に保存する (下記「履歴保存 (JetStream)」)。
   DB 障害中も履歴は JetStream に溜まり、復旧後に保存される。

平常時、`heart_rate_records` は 1〜2 秒程度遅れて反映される (ライブ値と `latest_bpm` は即時)。

pulsoid-ingest の Pulsoid WS ワーカーは接続中、30 秒ごとに WebSocket Ping を送る。Text / Binary / Ping / Pong を 90 秒間ひとつも受信しなければ transport がサイレントに停止したとみなし、接続を捨てて既存の再接続経路 (状態を `pending` に戻してバックオフ後に再接続) へ合流する。これは terminal な `error` ではないので再認可は不要。Pong が返らないこと単独では切断しない — 心拍 Text が流れていれば接続は維持され、逆にセンサーが offline でも Pong が届く限り維持される。

自前クライアントの `POST /api/ingest/heart-rates` (api-backend) は一括版の `common::ingest::record_samples` を通る
(クライアントのリクエスト自体がバッチで、履歴が保存されたかを応答で知る必要があるため同期書き込みのまま)。
最新値の判定 (2〜4) は pulsoid-ingest と同じ `record_live` なので、staleness / 巻き戻り防止のルールは 1 か所:

1. 全サンプルを `UNNEST` で 1 クエリにまとめて `heart_rate_records` へ INSERT (失敗したら何も保存されずエラー)。
   `(user_id, recorded_at)` は一意 (`idx_hr_user_time`) で、書き込みは `ON CONFLICT DO UPDATE` の冪等な upsert。
   同一バッチ内の同じ秒は `WITH ORDINALITY` + `DISTINCT ON` で最後の 1 件に絞る (同じ行を 1 文で 2 回更新するとエラーになるため)。
   既存行との競合は「`received_at` が厳密に新しい書き込みだけが勝つ」(下記「履歴の到着順と冪等性」)。リクエスト全体が 1 つの受信時刻 (マイクロ秒) を共有する。
2. バッチ中で `recorded_at` が最大のサンプルだけを最新値の候補にする。`latest_bpm_ttl_secs` で 6 時間以上前なら最新値を更新しない。
3. Redis の Lua (`UPDATE_LATEST_SCRIPT`) で「キャッシュの `recorded_at` の方が**厳密に**新しければ何もしない、そうでなければ `SET EX`」を原子的に行う。
   同じ秒の値は上書きする (Pulsoid の `measured_at` は秒に切り捨てるため、同じ秒に 2 つの実測値が来うる)。
4. 3 で書き込んだときに `hr.received.<user_id>` を publish (100ms のタイムアウト付き best-effort)。
   2 で Stale と判定したとき (Redis に問い合わせる前にローカルで判定) と、3 が「キャッシュの方が新しい」(Superseded) と答えたときは publish しない。

これによりバックフィルや到着順の入れ替わりで現在値が巻き戻ることはない。

#### 履歴の到着順と冪等性 (`received_at` マイクロ秒)

`heart_rate_records.received_at` (`TIMESTAMPTZ`、マイクロ秒精度) を行のバージョンとして使う。`recorded_at` は従来どおり秒単位で、
API・WS・Redis の時刻表現は変えていない (`received_at` を秒で読む箇所は `FLOOR(EXTRACT(EPOCH ...))`)。スキーマ変更は無い。

- **受信時刻の確定**: Pulsoid はフレームをパース・検証した時点、HTTP ingest はリクエストを受けた時点の壁時計 (`common::time::unix_now_micros`)。
  ライブ処理や publish / flush の完了時刻は使わない。行に載せたまま運び、リトライ・再配信・Consumer 側で再生成しない。
  PostgreSQL へは `timestamptz 'epoch' + n * interval '1 microsecond'` で渡す (`to_timestamp(double)` の丸めを避ける。±285 年の範囲で正確)。
- **Pulsoid ワーカー内の単調性**: `ReceiveClock` が `max(now_us, 直前 + 1)` を返す (`saturating_add`、`i64::MAX` で飽和)。
  ワーカー (= 1 ユーザー) の寿命中は再接続をまたいで狭義単調増加。NTP で時計が戻っても、同じマイクロ秒が 2 回返っても順序は崩れない。
- **upsert の規則** (`ON_CONFLICT_LATER_RECEIVED_WINS`、`insert_samples` / `insert_samples_multi` 共通):
  `ON CONFLICT (user_id, recorded_at) DO UPDATE SET bpm, received_at WHERE EXCLUDED.received_at > heart_rate_records.received_at`
  - 同じ書き込みの再配信 (同じ `received_at`) は UPDATE しない (行バージョンも連続集約の invalidation も発生しない)。
  - 受信時刻が古い書き込みは、後から DB に届いても既存行を変えない (巻き戻らない)。
  - 新しい書き込みは **bpm が同じでも** `received_at` を前進させる。旧来の `bpm IS DISTINCT FROM` 条件を残すと、
    A(80) → C(80) → B(85) の順に処理されたとき C が無視され B が勝ってしまう。どの処理順でも最終値は C の 80。
- **バッチ内の重複排除**: `insert_samples_multi` は `DISTINCT ON (user_id, recorded_at) ... ORDER BY received_us DESC, ord DESC`。
  複数メッセージを結合した配列の位置だけでは決めない。同じ `received_at` 同士 (1 つの HTTP リクエスト内) は従来どおり後ろの 1 件。
- **保証できる範囲と同値時の規則**:
  - 1 つの Pulsoid ワーカー内では完全に順序付く (同値は起きない)。
  - 異なるプロセス・ホスト間 (HTTP ingest と Pulsoid、ワーカーの引き継ぎ、再起動の前後) は壁時計の同期精度の範囲でしか順序付かない。
    時計が戻った状態で再起動したワーカーの新しい値が、それより「未来」の受信時刻を持つ既存行に負けることはありうる。
  - 異なる書き込みが同じマイクロ秒になった場合は**既に保存されている行を残す** (`>` で比較)。1 文の中で同値なら配列の後ろ。
  - 移行前の行は秒精度の `received_at` を持つが、同じ秒以降に受信したマイクロ秒の書き込みは常にそれより大きいので、新しい書き込みが勝つ。
- **HTTP 再送の挙動変更**: 以前は同一ペイロードの再送が no-op で、最初の `received_at` を保持していた。現在は再送も新しい受信時刻を持つ
  「より新しい報告」なので `received_at` が前進する (`bpm` は同じ。行は増えない)。影響は (a) `received_at` の意味が「最初の受信」から
  「最後に採用した受信」に変わる (API は `received_at` を返さないので外部仕様は不変)、(b) その分の行の UPDATE と
  `heart_rate_1m` の該当分の invalidation (次の集約リフレッシュで同じ値が再計算されるだけで、集計結果は変わらない)。
  応答の `accepted` は従来どおり送ったサンプル数。

#### Redis 障害時 (キャッシュは best-effort)

`latest_bpm` はキャッシュであり、ライブ配信 (NATS Core) の前提条件ではない。3 の CAS は `LATEST_BPM_REDIS_TIMEOUT` (200ms) で打ち切る
(ConnectionManager 自体の応答タイムアウト 2 秒は Pulsoid の読み取りループには長すぎる)。CAS がエラーまたはタイムアウトしたら、
警告ログと `latest_bpm_cache_failures_total{reason=error|timeout}` を記録したうえで、そのまま `hr.received` を publish する
(`LatestOutcome::Degraded`)。HTTP ingest も成功 (200) のまま `outcome="cache_degraded"` を数える。

その間は CAS による順序保証が無いので、巻き戻り防止は ws-gateway の各ソケットでも行う:

- ソケットはユーザーごとに最後に送った値を持ち、`recorded_at` が**厳密に**古い更新は送らない (同じ秒は通す。CAS と同じ規則)。
  NATS 経由の更新と 10 秒ごとの self-heal (Redis 再読込) の両方に適用し、`ws_rollback_suppressed_total{source=hub|self_heal}` を数える。
  Redis が復旧直後に古い値を持っていても表示は戻らない。
- self-heal で `latest_bpm` キーが無いときに「値なし」を送るのは、最後に送った値自体が TTL (6 時間) を過ぎている場合だけ
  (キーが正当に消えるのは TTL 切れのみ。それ以外は Redis の喪失・書き込み失敗なので、表示中の値を消さない)。

ws-gateway は起動時に直近 6 時間の心拍から Redis を `SET NX EX` で warm-up する (`NX` なので pulsoid-ingest の書き込みを上書きしない)。

ws-gateway の配信は `HrHub` (ユーザー ID → `broadcast` チャネル) で行う。各ソケットは自分が見ているユーザーのチャネルだけを購読するため、心拍 1 件の配信コストはそのユーザーの視聴者数に比例し、全接続数には依存しない。チャネルは最初の購読で作られ、最後の購読 (RAII ガード) が drop された時点でマップから消える。グループ接続はメンバーごとの購読を `StreamMap` で持ち、メンバー増減に合わせて insert / remove する。

NATS 側も同じ単位で絞る。サブジェクトはユーザーごと (`hr.received.<user_id>`、`common::messages::subjects::hr_received_for` が
`.` / `*` / `>` / 空白 / 空文字を拒否) で、ws-gateway は誰かが見ているユーザーのサブジェクトだけを購読する。
誰も見ていないユーザーの心拍は NATS サーバーで捨てられ、ws-gateway には届かない。

- `HrHub` はチャネルの作成 (`0 → 1`) と削除 (`1 → 0`) のたびに `user_id` だけを `mpsc::UnboundedSender` に送る
  (同期の `Drop` とロック内から送るので unbounded)。
- 専用の 1 タスク `HrSubscriptionManager` (`src/hr_subscriptions.rs`) がそれを受け、`HrHub::is_watched` で**現在の状態**を読み直して
  ユーザー別の購読タスク (`CancellationToken` 付き、中身は既存の `run_nats_subscriber` = 切断時の指数バックオフ再購読) を起動 / 停止する。
  イベントはエッジ通知でしかなく、状態はレベルで判定するので、`0 → 1 → 0 → 1` が連続しても古い unsubscribe が新しい購読を消すことはない。
- 購読開始が NATS サーバーに届くまでの間の更新は取りこぼしうるが、ソケットは Redis スナップショットから始まり 10 秒ごとに self-heal する。
- ペイロードの `user_id` がサブジェクトと違うメッセージは破棄する (他人の視聴者に届けない)。

#### セッションの失効と WebSocket

- アップグレード時に `require_auth` がセッションを Redis で検証し、`AuthSession` (ユーザー・セッション ID・期限) を接続に結び付ける。
- 失効は Redis Pub/Sub チャネル `auth:session_revoked:v2` で届く (ペイロードは `{user_id, sessions: [hash...]}`、トークンは含まない)。
  各 gateway インスタンスは専用の Pub/Sub 接続 (`src/session_events.rs`) で購読し、プロセス内 `broadcast` で全接続に配る。
  各接続は自分のセッション ID が含まれるときだけ close code **4401** で閉じる。イベントはセッション ID 単位なので、
  古いセッションの失効イベントが同じユーザーの新しいセッションを切ることはない。
- 絶対期限 (`expires_at`) に達した接続も 4401 で閉じる。
- 約 30 秒ごとに Redis でセッションを再確認する (`/api/ws/me` を含む全エンドポイント)。Pub/Sub は at-most-once なので、通知を取りこぼしても最長 30 秒で閉じる。
  Pub/Sub の再購読 (切断からの復帰) のたびにも全接続へ再確認を促す。`broadcast` の lag も同様に再確認で補う。
- **接続と失効の競合**: upgrade 時の検証から失効イベントの購読開始までの間に失効が publish されると取りこぼす。
  そのため購読を開始した**直後に**もう一度セッションを読み直す。
- 再確認が Redis 障害で **2 回連続**失敗したら **1013** (Try Again Later) で閉じる。障害中に検証できないまま配信を続けない。障害中の新規 upgrade は 503。
- SPA は 4401 を受けると `/api/auth/session` を確認し、401 ならログイン画面へ、503 ならバックオフして再接続する (無限の認証リトライはしない)。

他人のデータやグループを見る接続の再認可は、api-backend が DB コミット後に publish する `perm.changed` を契機に即時に行う。イベントは「何が変わったか」だけを伝えるヒントで、ws-gateway は必ず DB を引き直して判断する (イベント自体が権限を与えたり奪ったりすることはない)。権限を失っていれば close code **4403** で切断する。NATS は at-most-once なので、定期の再認可もセーフティネットとして残している。間隔は `WS_REAUTH_INTERVAL_SECS` (既定 300 秒)。
`perm.changed` による即時再認可と、イベント取りこぼし (`Lagged`) 時の全件再認可があるため、定期分は NATS でイベントが失われた場合と
「公開範囲の変更でグループに表示されるメンバーが増える」場合 (`affects_group_view` が定期分に任せている) だけを拾えばよく、
30 秒から 5 分に延ばして定常時の権限クエリを 1/10 にした。セッションの再確認 (Redis) はこれとは別の 30 秒周期のまま。

| イベント (`kind`) | 発生元 | 単一ユーザー接続 | グループ接続 |
|---|---|---|---|
| `user_visibility_changed` | `PATCH /api/users/me` で `heart_rate_visibility` 指定時 | 対象ユーザー本人なら再確認 | 表示中のメンバーなら差分更新 |
| `group_membership_changed` | 共有設定変更 / 退出 / 招待受諾 | 閲覧者か対象ユーザーなら再確認 | 同じグループなら差分更新 |
| `group_deleted` | グループ削除 / オーナー単独退出 | 常に再確認 (所属が消えていて絞り込めないため) | 同じグループなら再確認 → `4403` |

ws-gateway は 30 秒ごとに Ping を送り、クライアントから 90 秒間何も届かなければ (Pong 含む) 切断する。1 ユーザーの同時接続数は `WS_MAX_CONNECTIONS_PER_USER` (既定 10) で制限し、超過時はアップグレード前に 429 を返す。

ブラウザは失敗した WebSocket アップグレードのステータスや本文を読めないため、SPA は接続前に `GET /api/auth/session` でセッションを確認する (401 → ログイン画面、503 → バックオフ)。

## 履歴保存 (JetStream)

Pulsoid の心拍履歴は NATS JetStream の永続キューを経由して TimescaleDB に保存する。ライブ配信 (Redis CAS + Core NATS `hr.received`) と
HTTP ingest の同期 DB 保存はこの経路を通らない。
障害注入・性能の実測結果と再現手順は docs/history-jetstream-validation.md。

```
Pulsoid WS → ワーカー ─┬─ ライブ経路 (従来どおり): latest_bpm CAS (best-effort) → Core NATS hr.received.<user_id> → ws-gateway
                       └─ 履歴経路: try_send → 有界チャネル (4096 行) → HistoryPublisher (≤100 行 / 200ms、未 ACK ≤8)
                                     → [履歴専用 NATS 接続] → JetStream HR_HISTORY (File, WorkQueue, DiscardNew)
                                     → history-writer (共有 Durable Pull Consumer) → insert_samples_multi → TimescaleDB
                                                                                   └─(恒久エラー)→ HR_HISTORY_DLQ
HTTP ingest → TimescaleDB (同期、200 = 保存済み) → ライブ経路
```

### ライブ経路と履歴経路の独立性

- ワーカーは履歴行を `try_send` するだけで、Publish ACK も DB も待たない。チャネル満杯時は行を捨てて
  `pulsoid_history_queue_dropped_total` / `pulsoid_history_rows_lost_total{reason="queue_full"}` に数える (警告は過負荷の開始時に 1 回)。
- 履歴行の投入はライブ処理 (Redis CAS) より**前**。Redis が遅くても履歴の投入は遅れない。Redis が落ちていても履歴は投入する。
- 履歴は**別の NATS 接続** (`common::history::connect_dedicated`、接続名 `hrmonitor-ingest-history`) を使う。`async_nats::Client::clone` は
  同じソケットと送信バッファを共有するので、JetStream 待ちの publish がライブの `hr.received` の前に詰まらないよう物理的に分けた。
  `retry_on_initial_connect` なので起動時に NATS / JetStream が無くても ingest ロールは起動し、ライブ経路は通常どおり動く。
- Stream の作成はバックグラウンドで再試行する。作成前・JetStream 停止中の publish は `no_stream` / `timeout` として再試行される。

### Stream / Consumer / DLQ

| 項目 | `HR_HISTORY` | `HR_HISTORY_DLQ` |
|---|---|---|
| Subject | `hr.history.v1` | `hr.history.dlq.v1` |
| Storage / Replicas | File / 1 | File / 1 |
| Retention | WorkQueue (ACK で削除) | Limits |
| Discard | New (満杯なら新規 publish を拒否。既存の未処理データは消さない) | New |
| MaxBytes | `HISTORY_STREAM_MAX_BYTES` (既定 1 GiB) | `HISTORY_DLQ_MAX_BYTES` (既定 128 MiB) |
| MaxAge | `HISTORY_STREAM_MAX_AGE_SECS` (既定 24h、**上限 24h**) | `HISTORY_DLQ_MAX_AGE_SECS` (既定 30 日) |
| 重複排除 | `Nats-Msg-Id` = `batch_id`、窓 `HISTORY_DUPLICATE_WINDOW_SECS` (既定 120 秒) | 元メッセージの stream/seq から導出 |
| MaxMsgSize | 256 KiB | 272 KiB |

Consumer: Durable `history-writer`、Pull、Filter `hr.history.v1`、AckPolicy Explicit、AckWait 30 秒、MaxDeliver 無制限、MaxAckPending 128。
history-writer の全インスタンスがこの 1 つを共有する (インスタンスごとの Consumer は作らない)。`INGEST_SHARD_COUNT` とは独立。

- **初期化**: ingest と history-writer の両方が起動時に (バックグラウンドで再試行しながら) 作成する。既存の Stream / Consumer は
  **自動で削除・再作成・更新しない** (未処理メッセージを失わないため)。同時起動で作成が競合しても、負けた側は既存の Stream を見つけて続行する
  (`STREAM_NAME_EXIST` → 再取得)。
- **既存の設定との差分は重大度で扱いを分ける** (`common::history::stream_mismatches` / `consumer_mismatches`):

  | 対象 | 差分 | 重大度 | 動作 |
  |---|---|---|---|
  | Stream | `max_bytes`、`num_replicas`、`max_message_size`、`duplicate_window`、範囲内の `max_age` | 警告 | `warn` ログ + `pulsoid_history_config_mismatch{object}` = 1、そのまま使う |
  | Stream | `storage` が Memory、`discard` が Old、`retention` が WorkQueue 以外、`subjects` が違う、`HR_HISTORY` の `max_age` が 0 (無制限) か 24h 超 | **致命** | 使わない (下記) |
  | DLQ Stream | `storage`、`discard`、`retention`、`subjects` | **致命** | writer は消費しない (不正データの退避先が失われるため) |
  | Consumer | `ack_wait`、`max_ack_pending` | 警告 | そのまま使う |
  | Consumer | `ack_policy` が Explicit 以外、`filter_subject` が違う、`max_deliver` が有限 (> 0) | **致命** | writer は消費しない |

  致命的な差分があると `pulsoid_history_config_fatal{object}` = 1 と `error` ログを出し、その対象を**使わない**:
  ingest は履歴の publish を止め (行はメモリで再試行し、前段キュー満杯後は `rows_lost_total{reason="queue_full"}`。publish エラーの
  `reason` は `stream_unsafe`)、writer は Consumer を開始しない (Stream 内のメッセージはそのまま残る)。ingest は 60 秒ごと、writer は
  消費中も 60 秒ごとに設定を確認し直すので、運用者が NATS CLI で直せば**再起動なしで自動的に再開**する。消費中に致命的な変更が
  入った場合、writer は取得済みのバッチを処理し終えて消費を止める (上限 20 秒。超過したら消費タスクを abort し、終了を待ってから再開に備える)。ログの詳細は初回と状態が変わったとき (writer の再試行中は 10 回ごと) だけ出す。
- **エラーの区別**: タイムアウト・未接続・no responders は一時障害 (1 秒からの指数バックオフ、最大 30 秒)。JetStream 無効・
  アカウント / ストレージ上限・不正な設定は設定ミス (`error` ログ、30 秒間隔で再試行)。どちらの間もライブ経路は止まらない。
- **設定変更**: 環境変数を変えても既存 Stream は変わらない (差分がログに出る)。変える場合は NATS CLI で意図的に行う
  (例: `nats stream edit HR_HISTORY --max-bytes 2GiB`)。MaxBytes を縮めるのは未処理量より大きい値に限ること。
- **保持時間は容量にも依存する**: MaxAge は JetStream が保存した時刻から数える (心拍の測定時刻ではない)。DiscardNew なので、
  MaxBytes に達するとそれ以降の publish が拒否され、publisher の前段キュー満杯後に欠損が始まる (下記「容量の見積もり」)。

### メッセージ形式とバージョニング

```json
{"batch_id":"<uuid v4>","rows":[{"user_id":"...","recorded_at":1800000000,"received_at_us":1800000000123456,"bpm":72}]}
```

- `common::history::HistoryBatch` / `common::ingest::HistoryRow`。`recorded_at` は**秒**、`received_at_us` は**マイクロ秒**
  (フィールド名に単位を入れて取り違えを防ぐ。writer の `validate_row` は秒で入った `received_at_us` やミリ秒の `recorded_at` を範囲外として弾く)。
- Subject の `v1` が形式のバージョン。非互換な変更は新しい Subject (と Consumer) を使い、旧形式を消化してから切り替える。
- 1 メッセージ最大 500 行 / 256 KiB (decoder が検査)。publisher は 100 行で封をする。行の値・トークンはログに出さない
  (JSON エラーも位置と型のみ)。

### HistoryPublisher (pulsoid-ingest `src/history_publisher.rs`)

- 100 行に達するか、最古の未送信行から 200ms で封をして publish。同時に ACK 待ちにできるのは 8 バッチまで
  (`HISTORY_PUBLISH_MAX_INFLIGHT`)。全スロットが ACK 待ちの間はチャネルから読まないので、背圧はチャネルで止まる
  (メモリ上限 = 4096 行 + 封をする前の 100 行 + 8 × 100 行。無制限の `tokio::spawn` やキューは無い)。
- 1 バッチは 1 回だけシリアライズし、ACK を受けるまで**同じ `batch_id`・同じバイト列**で再送する
  (ACK タイムアウト 2 秒、0.5 秒から倍々で最大 30 秒、ジッター付き)。ACK 前に破棄することはない。
- 失敗の分類: `timeout` / `disconnected` / `no_stream` / `backpressure` (一時障害)、`stream_full` (DiscardNew による拒否・
  ストレージ不足。`error` ログ、再試行間隔は最低 10 秒)、`rejected` (権限・設定。`error` ログ、同上)、`too_large` (バッチを半分に分割して再送。
  1 行でも送れない場合のみ破棄して `rows_lost_total{reason="too_large"}`)、`stream_pending` (起動直後、Stream の確認前。一時障害扱い)、
  `stream_unsafe` (既存 Stream の設定が致命的に違う。上記)。ログは各バッチの 1 回目と 10 回ごとだけ。
- **監視と再起動**: 送信ループは専用タスクで動き、panic した場合は監視タスクが同じチャネルのまま再起動する (1 秒から最大 30 秒の
  バックオフ)。ワーカーの `HistorySender` はそのまま使えるので、ライブ経路にも ingest ロールにも影響しない。ループが抱えていた
  未 ACK の行 (封をする前・ACK 待ち) は失われ、`rows_lost_total{reason="publisher_failed"}` と
  `pulsoid_history_publisher_restarts_total` に数える。

### history-writer (`backend/history-writer`、`hrmonitor history-writer`)

```
fetch (≤32 メッセージ、最大 1 秒待つ) → decode + validate → ≤500 行ずつ insert_samples_multi
 → コミット → [48h 窓より古い行があれば heart_rate_1m を明示リフレッシュ] → 不正行を DLQ (JetStream の ACK を確認) → 元メッセージを ACK
 (取得したバッチの処理中は、まだ ACK / NAK していない全メッセージに 10 秒ごとに +WPI)
```

- **処理中通知 (AckProgress)**: 1 回の fetch で最大 32 メッセージ (100 行ずつなら 3,200 行) を取り、500 行ずつ複数の文に分けて保存する。
  処理中は INSERT 中のグループだけでなく、**順番待ちのグループ、集約のリフレッシュ、不正行の二分割、DLQ への publish の間も**、
  まだ ACK / NAK していない全メッセージに 10 秒ごとに `+WPI` を送る。高負荷で 1 バッチが AckWait (30 秒) を超えても他の writer に
  再配信されず、重複処理で負荷が増幅しない。ただし 5 分 (`progress_max`) を超えたら通知をやめ、文が固まったなどで止まったバッチは
  AckWait 後に別の writer が引き取れるようにする。
- **監視と再起動**: 消費ループは専用タスクで動き、`run_with` が終了要求と並べて監視する。ループが panic したり勝手に終了したりしたら
  `error` ログと `pulsoid_history_writer_restarts_total{reason}` を出し、バックオフ (1 秒から最大 60 秒、5 分正常に動けばリセット) の後に
  セットアップからやり直す。未 ACK のメッセージは AckWait 後に再配信される。ロールが「動いているのに消費していない」状態で
  バックログが溜まり続けることはない。Stream の gauge を出すタスクも同様に再起動する。

- DB コミット前に ACK しない。コミット後に ACK が失われた場合は再配信されるが、upsert は同じ `received_at` なので no-op (行も連続集約も変えない)。
- 平常時の反映遅延: publisher の最大 200ms + fetch の最大 1 秒 + 1 文 (目標の 5 秒以内)。
- **DB の一時障害**: 遅延 NAK (`AckKind::Nak(Some(backoff))`、1 → 2 → 4 → 8 → 16 → 30 秒、ジッター付き) で返し、以後は fetch せずに
  バックオフしながら `SELECT 1` で DB を確認する。復旧したら fetch を再開する。障害中に NAK / 再配信が嵐にならない
  (fetch 1 回分 ≤32 件の NAK がバックオフ周期ごとに出るだけ)。NAK が失敗しても AckWait 経過で再配信される。旧 BatchWriter の
  「2 回リトライ後に破棄」は廃止。
- **エラー分類** (`classify.rs`):

  | エラー | 分類 | 動作 |
  |---|---|---|
  | I/O・TLS・プールタイムアウト、`08xxx`、`40001`、`40P01`、`57Pxx`、`55P03`、`57014` | Transient | 遅延 NAK + バックオフ |
  | `53300` (接続数上限)、`53xxx` | Transient | 同上 |
  | `53100` (ディスク不足) | Transient | 同上 + 重大ログ |
  | 不正な JSON・形式・サイズ超過 | (メッセージ) | 生ペイロードを DLQ → ACK |
  | 検証エラー (bpm 範囲外、単位違いの時刻、空 / 制御文字の user_id) | InvalidRow | その行だけ DLQ、残りは保存 |
  | `22xxx` / `23xxx` | InvalidRow (候補) | **一律に恒久扱いしない**。メッセージを二分割して再実行し、単独でも失敗する行だけ DLQ (1 メッセージあたり最大 2n+8 文、直列) |
  | `42xxx` (テーブル・列の不在、型不一致、権限) | Systemic | 消費抑制 (最長バックオフで NAK) + 重大ログ + `pulsoid_history_writer_halted` = 1。DLQ には入れない |
  | 未分類 | Transient | 保持して再試行 |

- **DLQ**: 不正行は元の `batch_id` と元の `received_at_us` を保った `HistoryBatch` (`Hrm-Dlq-Format: hr.history.v1`)、解析不能なメッセージは
  生ペイロード (`raw`) を本文にする。ヘッダは `Hrm-Dlq-Class` / `Reason` / `Sqlstate` / `Orig-Stream` / `Orig-Seq` / `Batch-Id` /
  `Delivered` / `Failed-At` (エラーメッセージ本文は値を含みうるので入れない)。DLQ の Publish ACK を確認してから元メッセージを ACK する。
  DLQ に保存できなければ元メッセージは ACK も Term もせず遅延 NAK (正常行は保存済みなので再配信時は no-op)。
  `Nats-Msg-Id` は `dlq:<stream>:<seq>:<kind>` なので重複排除期間内の再試行では二重登録しない (期間外の重複はありうる、無害)。
  - 元メッセージは DLQ 保存後に **Ack** する (Term ではなく)。WorkQueue Stream では Ack でメッセージが確実に削除される。
    Term の削除挙動はサーバーのバージョンで差があった (2.10 系以前は Term で WorkQueue から消えない) ため、明確な Ack を選んだ。
- **確認と再投入**:

  ```bash
  docker compose exec hrmonitor hrmonitor history-dlq list 50
  docker compose exec hrmonitor hrmonitor history-dlq replay 12 13
  ```

  `replay` は `hr.history.v1` 形式の DLQ エントリだけを新しい `Nats-Msg-Id` で `hr.history.v1` に publish し、ACK 後に DLQ から削除する。
  行が元の `received_at_us` を持つので、いつ再投入しても重複・巻き戻りは起きない。原因 (マイグレーション漏れなど) を直してから実行すること
  (直していなければ再び DLQ に入る)。`raw` は手で調べる (`nats stream get HR_HISTORY_DLQ <seq>`)。
- **複数インスタンス**: `hrmonitor history-writer` を何個起動しても同じ Durable Consumer を共有し、各メッセージは同時には 1 インスタンスにだけ配られる。
  処理順が入れ替わっても `received_at` 順序付き upsert により巻き戻らない (統合テストで検証)。DB 接続は 1 インスタンスあたり
  `HISTORY_WRITER_DB_MAX_CONNECTIONS` (既定 3)。fetch ≤32 件・1 文ずつ直列なので、バックログ消化中も API のプールを圧迫しない。
  MaxAckPending 128 が全インスタンス合計の同時処理数の上限。

  ```yaml
  # docker-compose.yml に追加する例 (既定の `hrmonitor all` にも writer は入っている)
  history-writer:
    image: hrmonitor-backend:local
    pull_policy: never
    command: ["hrmonitor", "history-writer"]
    environment:
      - DATABASE_URL=postgres://hrmonitor:hrmonitor@timescaledb:5432/hrmonitor
      - NATS_URL=nats://nats:4222
    deploy:
      replicas: 2
    stop_grace_period: 30s
  ```

### Graceful Shutdown

ingest: 新規ワーカー起動元 (NATS 購読・reconcile) を停止 → 全ワーカー停止 → `HistoryPublisher::close` (チャネルを閉じて drain → 残りを封をして publish →
Publish ACK を待つ。上限 `HISTORY_PUBLISH_SHUTDOWN_TIMEOUT_SECS` = 15 秒。超過したら未 ACK バッチ数・行数を `error` ログに出し
`rows_lost_total{reason="shutdown"}` に数える) → NATS flush。DB は待たないので DB 停止中でも正常終了する。

history-writer: 新規 fetch を停止 → 取得済みのバッチ (≤32 件) の DB 処理を完了 → コミット済みを ACK → 終了 (全体の上限 20 秒。超過したら消費タスクを abort し、終了を待ってから戻る。未 ACK 分は AckWait 後に再配信)。
設定が危険になって消費を止めるときも同じ手順で、旧タスクが確実に消えてから新しい Consumer を起動する (`JoinHandle` を drop して detach しない)。
Stream 全体の消化はシャットダウン条件にしない (残りは次回起動時に処理)。両者は並行に進み、Compose の `stop_grace_period: 45s` に収まる。

### 容量の見積もり

JetStream が `max_bytes` に数える実効サイズを実測した (nats-server 2.15.4、UUID 形式の user_id、`measure_stored_bytes_per_row` テスト):

| 1 メッセージの行数 | 1 行あたり | 1 メッセージあたり |
|---|---|---|
| 100 (高負荷時) | 120.8 B | 12,084 B |
| 10 | 137.4 B | 1,374 B |
| 1 (200ms に 1 行しか来ない低負荷時) | 303.0 B | 303 B |

保持可能時間 ≈ `HISTORY_STREAM_MAX_BYTES ÷ (1 行あたりのバイト数 × 同時接続ユーザー数 × 1 Hz)`。
例: 既定 1 GiB、100 ユーザー (200ms で約 20 行/メッセージ ≈ 130 B/行) → 1 GiB ÷ (130 × 100) ≈ 82,600 秒 ≈ 23 時間。
100 ユーザーを超える規模で DB 停止 24 時間を許容したいなら `HISTORY_STREAM_MAX_BYTES` を比例して増やし、
`NATS_MAX_FILE_STORE` (サーバー全体の上限、既定 2GB) も合わせて上げる。MaxAge (24h) と MaxBytes の早い方が実際の保持限界。

### 障害時の動作とデータ耐久性

| 障害 | 想定される挙動 |
|---|---|
| DB 一時停止 | ライブ配信は継続。履歴は JetStream に蓄積し、保持容量・期限内なら復旧後に自動で保存 (遅延 NAK + バックオフ) |
| history-writer 異常終了 | 未 ACK メッセージは AckWait (30 秒) 後に再配信 |
| DB コミット後の ACK 失敗 | 再配信され、upsert が no-op にする |
| ingest 異常終了 | 前段チャネル・封をする前のバッチ・Publish ACK 未確認のバッチ (最大 4096 + 100 + 800 行) は消失しうる |
| JetStream 長時間停止 | publisher が再試行を続け、前段キュー満杯後は欠損 (`rows_lost_total{reason="queue_full"}`)。ライブ配信は継続 |
| Stream 容量超過 | 新規 publish が拒否される (`stream_full`)。既存の未処理データは消えない |
| Stream 保持期限超過 | 未処理でも MaxAge で消失しうる (`pulsoid_history_oldest_pending_seconds` で監視) |
| OS クラッシュ・電源断 | ディスクへ未同期のデータが消失しうる (下記) |
| 単一ノードのディスク故障 | JetStream の永続データが消失しうる (レプリカ 1) |
| DLQ 満杯 | 不正データを含むメッセージが ACK されずに残り、再試行される (他のメッセージは処理される) |

**Publish ACK とディスク同期の保証範囲**: JetStream の Publish ACK は「サーバーがメッセージをファイルストアに書いた (OS のページキャッシュに渡した)」ことを意味し、
fsync は `sync_interval` (既定 2 分、本構成では変更していない) ごとに行われる。したがって nats-server プロセスのクラッシュや
コンテナ再起動では ACK 済みデータは失われないが、OS クラッシュ・電源断では最大で直近の同期間隔ぶんが失われうる。
`sync_interval: always` にすれば狭められるが、書き込みごとの fsync で TimescaleDB と同じディスクの I/O を増やすため初期値は既定のまま。
履歴保存は at-least-once (重複は冪等に吸収) であり、exactly-once や完全な無欠損を保証するものではない。

### 連続集約と履歴キャッシュの整合性

- `heart_rate_1m` のリフレッシュポリシーは `start_offset => 48 hours` (マイグレーション `20261216000000_minute_aggregate_refresh_48h.sql`)。
  = Stream の保持 24h + 24h の余裕 (Pulsoid 側の測定遅延、publisher の待ち、writer の処理、DB 復旧後にポリシーが追いつく時間)。
- `FINALIZED_AFTER_SECS` (確定済み過去データのキャッシュ境界) は 24h10m → **36h**。HTTP バックフィル 24h と JetStream の保持 24h
  (`common::ingest::HISTORY_MAX_DELAY_SECS`) の大きい方 + 12h。コンパイル時アサートで両方を上回ることを検査する。
- `HISTORY_STREAM_MAX_AGE_SECS` は 24h より大きい値を起動時に拒否する (集約窓・キャッシュ境界と連動できないため)。小さくするのは自由。
- **固定時間で保証できないケースは明示的に処理する**: publisher が JetStream に長時間つながらなかった場合や DLQ からの再投入では、
  48h 窓より古い行が DB に入りうる。history-writer はコミット後、`recorded_at` が 47h より古い行があればその分の範囲だけ
  `refresh_continuous_aggregate` を呼び、成功してから ACK する (失敗すれば NAK → 再配信時に再実行。`pulsoid_history_aggregate_refresh_total{result}` で監視)。
  圧縮済みチャンク (7 日超) への遅延 upsert も TimescaleDB 2.29 は受け付ける。この場合にすでにブラウザにキャッシュされた確定済み応答は最大
  `max-age` (1 時間) 古いまま残り、その後 ETag の再検証で更新される。

### 監視すべきメトリクス

| メトリクス | 種別 | 出力元 | 内容 |
|---|---|---|---|
| `pulsoid_history_queue_depth` | gauge | ingest | JetStream の ACK 前の行数 (チャネル + 封をする前 + ACK 待ち) |
| `pulsoid_history_queue_dropped_total` | counter | ingest | 前段キューで捨てた行 (`reason` = `queue_full` / `queue_closed`) |
| `pulsoid_history_rows_lost_total` | counter | ingest | **実際に消失した行の合計** (`reason` = `queue_full` / `queue_closed` / `too_large` / `shutdown` / `publisher_failed`) |
| `pulsoid_history_publisher_restarts_total` | counter | ingest | 送信ループの panic による再起動 |
| `pulsoid_history_publish_total` | counter | ingest | ACK 済み publish (`result` = `stored` / `duplicate`) |
| `pulsoid_history_publish_errors_total` | counter | ingest | publish 失敗 (`reason` = `timeout` / `disconnected` / `no_stream` / `backpressure` / `stream_full` / `rejected` / `too_large` / `stream_pending` / `stream_unsafe` / `other`) |
| `pulsoid_history_publish_ack_seconds` | histogram | ingest | Publish ACK 遅延 (成功した試行) |
| `pulsoid_history_publish_inflight` | gauge | ingest | ACK 待ちバッチ数 |
| `pulsoid_history_pending_messages` | gauge | writer | 未配信 (consumer `num_pending`) |
| `pulsoid_history_ack_pending_messages` | gauge | writer | 配信済み・未 ACK (遅延 NAK の待機分を含む) |
| `pulsoid_history_oldest_pending_seconds` | gauge | writer | Stream 内で最古の未処理メッセージの経過時間 (JetStream 保存時刻基準) |
| `pulsoid_history_stream_bytes` / `_messages` / `_max_bytes` / `_max_age_seconds` | gauge | writer | Stream 使用量と上限 |
| `pulsoid_history_dlq_messages` / `_bytes` | gauge | writer | DLQ 滞留 |
| `pulsoid_history_redelivered_total` | counter | writer | 再配信されたメッセージ |
| `pulsoid_history_flush_rows_total` | counter | writer | 保存した行 |
| `pulsoid_history_flush_errors_total` | counter | writer | DB 書き込み失敗 (`class` = `transient` / `invalid_row` / `systemic`) |
| `pulsoid_history_flush_duration_seconds` | histogram | writer | 1 文の所要時間 |
| `pulsoid_history_poison_messages_total` | counter | writer | 不正メッセージ (`reason` = `invalid_json` / `empty` / `too_many_rows` / `too_large`) |
| `pulsoid_history_dlq_published_total` / `pulsoid_history_dlq_rows_total` | counter | writer | DLQ へ送った件数 (`class`) / 行数 |
| `pulsoid_history_persist_latency_seconds` | histogram | writer | 受信 (`received_at_us`) から DB コミットまで |
| `pulsoid_history_aggregate_refresh_total` | counter | writer | 遅延行の明示的な集約リフレッシュ (`result` = `ok` / `error`) |
| `pulsoid_history_writer_halted` / `_backoff_seconds` | gauge | writer | スキーマ不一致による消費抑制 / 現在のバックオフ |
| `pulsoid_history_ack_errors_total` | counter | writer | ACK / NAK の送信失敗 (`kind`) |
| `pulsoid_history_writer_restarts_total` | counter | writer | 消費ループの予期しない終了による再起動 (`reason` = `panic` / `exited` / `cancelled`) |
| `pulsoid_history_config_mismatch` | gauge | 両方 | 既存の設定と差分あり (`object` = `stream` / `dlq` / `consumer`) |
| `pulsoid_history_config_fatal` | gauge | 両方 | 致命的な差分があり、その対象を使っていない (`object`) |

- Stream / Consumer の gauge は 15 秒ごとに管理 API を 1 回ずつ呼んで更新する (心拍ごとには呼ばない)。値は Stream 全体のもので、
  writer を複数動かすと各インスタンスが同じ値を出すので **`max()` で集約し、`sum()` しない**。
- 「未配信」(`pending`) はまだどの writer にも渡っていない数、「未 ACK」(`ack_pending`) は渡したが ACK されていない数。DB 障害中は
  NAK 待ちが `ack_pending` に積まれる。
- アラートの目安: `rows_lost_total` の増加 (即時)、`stream_bytes / stream_max_bytes > 0.7`、`oldest_pending_seconds > 0.5 × max_age`、
  `writer_halted == 1`、`config_fatal == 1`、`increase(writer_restarts_total[15m]) > 0` / `publisher_restarts_total` の増加、
  `dlq_messages > 0`、DB 復旧後に `pending + ack_pending` が減っているか。
- **旧 `pulsoid_batch_*` は廃止** (BatchWriter ごと削除)。対応: `pulsoid_batch_dropped_total` → `pulsoid_history_queue_dropped_total`
  (`reason` の値は `full`/`closed` → `queue_full`/`queue_closed`)、`pulsoid_batch_rows_written_total` → `pulsoid_history_flush_rows_total`、
  `pulsoid_batch_flush_errors_total` → `pulsoid_history_flush_errors_total` (破棄ではなく再試行の回数)、
  `pulsoid_batch_rows_discarded_total` → 該当なし (DB エラーでは破棄しない。実際の欠損は `pulsoid_history_rows_lost_total`)、
  `pulsoid_batch_flush_duration_seconds` → `pulsoid_history_flush_duration_seconds`。ダッシュボード・アラートは読み替えること。

### Docker Compose の移行手順

1. `git pull` で `nats/nats.conf` と新しい `docker-compose.yml` を取得する (NATS に JetStream と `nats-data` ボリュームが追加される)。
2. `docker compose up -d --build` — `migration` が `20261216000000_minute_aggregate_refresh_48h.sql` を適用し、`nats` が JetStream 付きで再作成され、
   `hrmonitor all` が起動時に `HR_HISTORY` / `HR_HISTORY_DLQ` / Consumer を作る。追加のコンテナは不要。
3. 確認: `hrmonitor` のログに `Created JetStream stream` / `History consumer ready`、`:9090/metrics` に `pulsoid_history_*` が出ること。
   NATS の再作成中 (数秒) もライブ経路は自動再接続で戻る。旧 BatchWriter のメモリ上の未保存分 (最大 5 秒) は旧コンテナの停止時に flush される。
4. ディスクに余裕があること (`NATS_MAX_FILE_STORE` 既定 2GB) を確認する。

### ロールバック時の未処理データ

旧バージョンは `HR_HISTORY` を消費しないので、そのまま戻すと Stream に残った未処理の履歴は MaxAge (24h) で消える。手順:

1. ingest を止める (または旧版に戻す前に `pulsoid_history_pending_messages + ack_pending_messages` が 0 になるまで待つ)。
2. 0 にならない (DB 障害中など) 場合は、旧バージョンに戻した後も新バージョンのイメージで `hrmonitor history-writer` を一時的に起動して消化させる
   (DB スキーマは後方互換: `received_at` の精度と集約ポリシーだけで、旧版も新しい行を読める)。
3. 消化後に Stream を残すか消すかは任意 (`nats stream rm HR_HISTORY`)。DLQ は調査が済むまで残す。

## TimescaleDB の更新

`timescale/timescaledb` のイメージを新しいタグにしてコンテナを作り直しても、入れ替わるのは共有ライブラリだけで、
既存の DB 内の拡張は古いバージョンのまま残る (`CREATE EXTENSION IF NOT EXISTS` は既存の拡張を更新せず、SQLx の適用済みマイグレーションは再実行されない)。
更新には各 DB で `ALTER EXTENSION timescaledb UPDATE` が要る。

### `timescaledb-upgrade` サービス

Compose の one-shot サービスで、`timescaledb` が healthy になった後、`migration` の前に毎回走る (`migration` は `service_completed_successfully` で依存)。
常駐コンテナは増えない。イメージは `timescaledb` と同じなので、追加のビルドも pull も無い。

- 更新先は `pg_available_extensions.default_version` (= 起動中のイメージが提供するバージョン)。スクリプトにバージョンを書かないので、タグを上げるだけでよい
- 接続を許す全 DB (`datallowconn`) を対象にする。公式イメージはアプリ DB に加えて `postgres` と `template1` にも拡張を作る
- まず全 DB を検証し、1 つでも拒否条件に当たれば**どの DB も変更せず** exit 1 (`migration` と `hrmonitor` は起動しない)。拒否条件:
  メジャー変更 (2.x → 3.x)、ダウングレード、`X.Y.Z` 以外 (プレリリース)、`pg_extension_update_paths` に経路が無い。
  ダウングレードしたイメージでは旧ライブラリが無く DB を読めないので、その旨を出して止まる
- `ALTER EXTENSION` は DB ごとに新しい `psql -X` 接続の最初の文として実行する (旧ライブラリをロード済みのセッションでは正しく更新できない)。
  実行後に `extversion` が更新先と一致することを確かめる
- DB をまたいだ単一トランザクションにはできないので、途中で失敗すると前の DB は更新済みのまま残る。再実行すれば続きから進む (冪等)
- 更新不要なら 3 つのカタログを読むだけで exit 0。通常のデプロイでも毎回走らせてよい
- 同時に 2 つ走らせない前提 (Compose の one-shot)。手で実行するときは
  `docker compose -f docker-compose.yml run --rm timescaledb-upgrade`

イメージ名は `docker-compose.yml` の 2 か所 (`timescaledb` / `timescaledb-upgrade`) と CI の service に直接書く。YAML のアンカーで共通化しないのは、
Renovate の docker-compose マネージャが `image:` 行にイメージ名が書かれたものしか拾わないため。3 か所が食い違うと CI の `docker compose config` ジョブが落ちる。

### Renovate

`renovate.json` の packageRules で `timescale/timescaledb` を扱う。タグは `<TimescaleDB>-pg<PostgreSQL>` で、regex versioning の compatibility を `pg` の数字にしているので:

| 更新 | 扱い |
|---|---|
| `2.29.2-pg18` → `2.29.3-pg18` / `2.30.0-pg18` | PR (compose 2 か所 + CI を 1 本で、自動マージなし)。レビュー後にデプロイすれば `timescaledb-upgrade` が拡張を更新 |
| `2.x` → `3.0.0-pg18` | Dependency Dashboard で承認したときだけ PR。`timescaledb-upgrade` は拒否するので計画的に移行する |
| `-pg18` → `-pg19` | 提案されない (pg_upgrade か dump/restore が必要。タグの書き換えでは移行できない) |
| プレリリース (`-rc1` など) / ダウングレード | 提案されない |

### CI のアップグレード試験

`TimescaleDB upgrade` ジョブ (`scripts/test-timescaledb-upgrade.sh OLD NEW`) は PR の base の `docker-compose.yml` から旧イメージを取り、
旧イメージで DB を作る (マイグレーション、21 日分の心拍、7 日超の圧縮チャンク、`heart_rate_1m` のマテリアライズと圧縮)。
同じボリュームのまま新イメージで起動し直し、Compose と同じ方法で `upgrade-timescaledb.sh` → マイグレーションを実行して次を確かめる:

- 全 DB の拡張が更新先と一致
- 生データ・連続集約・日別集約・hypertable / 連続集約の設定・ポリシー (ジョブ)・インデックスが更新前と同一
- 圧縮チャンクへの ingest と同じ upsert (新しい `received_at` は反映、古いものは no-op、新しいキーの挿入) と UNIQUE の維持
- 書き換えた圧縮範囲の `refresh_continuous_aggregate` 後、`heart_rate_1m` が生データと完全一致
- 各ポリシーのジョブを `run_job` で実行できる
- 2 回目の upgrade が no-op

イメージを変えない PR では旧 = 新になり、データ入りの DB で no-op 経路を確かめる。マイグレーションは PR 側のものを両方のイメージで適用する
(イメージだけを上げる PR では base と同じ)。ローカルでは `MIGRATE_CMD="backend/target/debug/hrmonitor migrate" scripts/test-timescaledb-upgrade.sh OLD NEW`。

### デプロイ手順 (イメージ更新時)

このリポジトリに CD スクリプトは無い。TimescaleDB のイメージを上げるときは短いメンテナンスを取り、順序を手で守る
(`depends_on` は起動順を決めるだけで、稼働中の `hrmonitor` を止めてはくれない):

1. `docker compose -f docker-compose.yml pull timescaledb` / `build`
2. **バックアップを取り、成功を確認する** (失敗したら中止)
3. `docker compose -f docker-compose.yml stop hrmonitor` (graceful。`hrmonitor all` は ingest も含むので、停止中の Pulsoid の心拍は記録されない)
4. `docker compose -f docker-compose.yml up -d` — `timescaledb` が新イメージで作り直され、`timescaledb-upgrade` → `migration` → `hrmonitor` の順に起動
5. `docker compose -f docker-compose.yml logs timescaledb-upgrade` で `updated to` / `nothing to do` を確認し、`hrmonitor` の healthcheck を待つ

フロントエンド / バックエンドだけの更新では DB を作り直さない (`timescaledb-upgrade` は no-op で終わる)。

### ロールバック

`ALTER EXTENSION` の後に旧イメージへ戻すのは安全とは限らない (DB 内の拡張は新バージョンになっていて、旧イメージにそのライブラリは無い)。

| 失敗した所 | 対応 |
|---|---|
| イメージ取得 / バックアップ | 中止。現行のまま |
| `timescaledb-upgrade` が拒否 | 何も変わっていない。タグを戻すか、計画的な移行に切り替える |
| `ALTER EXTENSION` の途中 | アプリは起動しない。ログで各 DB の状態を確認し、原因を直して再実行 |
| 拡張の更新後にアプリが失敗 | DB は新バージョンのまま、互換性のある旧アプリ (`hrmonitor`) に戻す。TimescaleDB のイメージは戻さない |
| DB 自体の復旧が必要 | 更新前のバックアップから復元 |

## 日別統計と `heart_rate_1m`

`GET /api/users/{id}/heart-rates/daily-stats` は生の `heart_rate_records` (1 日最大 86,400 行、7 日超は圧縮チャンクの展開が必要) ではなく、
連続集約 `heart_rate_1m` (1 日最大 1,440 行) から計算する。

- `heart_rate_1m.avg_bpm` は丸めていない `FLOAT8` なので、`ROUND(avg_bpm * sample_count)` で各分の整数合計を正確に復元できる。
  それを `numeric` で合計して 1 回だけ割るので、`.x5` の丸めも含めて生データの `ROUND(AVG(bpm)::numeric, 1)` と完全に一致する
  (`api-backend/tests/daily_stats.rs` が実 DB で検証)。
- 現行の UTC オフセットはすべて分単位なので、分バケットが日付境界をまたぐことはない。
- `materialized_only = false` なので当日の未マテリアライズ分も含まれる。
- 連続集約のリフレッシュポリシーは `start_offset => 48 hours` (25 時間から拡大)。ingest API は 24 時間前までのバックフィルを受け付け、
  JetStream は DB 障害中の履歴を最大 24 時間保持するので、窓が狭いとマテリアライズ済みの分への遅延 INSERT が集約に反映されず、
  日別統計が生データとずれる。窓より古い行は history-writer が明示的にリフレッシュする (上記「連続集約と履歴キャッシュの整合性」)。
  リフレッシュは無効化された範囲だけを再計算し、ライブの行はウォーターマークより先に入るので無効化を生まない。

## Pulsoid OAuth トークンリフレッシュ

pulsoid-ingest に同居する (`backend/pulsoid-ingest/src/refresher/`)。以前は独立サービス `pulsoid-refresher` だった。

- 60 秒ごとに `pulsoid_connections` をスキャンし、`token_expires_at` が 300 秒以内に迫った OAuth 行を事前リフレッシュ
  (`REFRESH_CONCURRENCY`、既定 10 並列)。スキャンは直列 (前のパスの完了を待ってから次を開始)。
- ユーザー単位の排他は Postgres advisory lock (`pg_try_advisory_xact_lock`)。redeploy 時の一瞬の二重起動は安全。
- 成功時は `revision` を bump し `pulsoid.connection.changed` を **NATS 経由で** publish する。同一プロセス内の
  `WorkerManager` を直接呼ぶこともできるが、ingest を複数プロセスにシャードしても担当シャードへ届くよう NATS を使う
  (全シャードが受信し、担当外のシャードでは `reconcile_user` が no-op になる)。
- 失敗時は sticky-error invariant に従い、401 / `invalid_grant` のみ `connection_state = 'error'` (terminal)。
- ワーカー側の「期限に近いトークンでは接続しない」閾値 (60 秒) はリフレッシュ窓 (300 秒) より小さいことをコンパイル時に検証する。
- DB プールはワーカー用 5 本 (`INGEST_DB_MAX_CONNECTIONS`) + リフレッシュ用 `2 × REFRESH_CONCURRENCY + 4` 本を 1 つのプールで共有。
- 終了時 (SIGTERM) は新規候補の投入を止め、実行中のリフレッシュを最後まで待つ (Tx B で `pending` にした行を放置しないため)。
  ワーカー停止 + HistoryPublisher の drain (Publish ACK 待ち) と並行して待つ。Compose の `stop_grace_period: 45s` はこのため。

## pulsoid-ingest の水平シャード

`INGEST_SHARD_COUNT` (既定 1、>= 1) 個の ingest プロセスに `INGEST_SHARD_INDEX` (`0..COUNT`) を 1 つずつ割り当てると、
各プロセスは次を満たすユーザーだけを担当する (`backend/pulsoid-ingest/src/shard.rs`)。範囲外・不正な値は起動時に panic。
`INGEST_SHARD_INDEX` を省略できるのは `COUNT = 1` のときだけ (既定 0)。`COUNT > 1` で未設定なら起動時に panic する
(変数名のタイプミスで 2 台目も shard 0 として起動し、残りのユーザーが黙って無受信になる事故を防ぐ)。

```sql
mod(abs(hashtext(user_id)::bigint), shard_count) = shard_index
```

- **判定は Postgres だけが行う** (唯一の真実源)。`in_shard!` マクロが同じ式を `SPAWNABLE_CONNECTIONS_SQL` / `SPAWNABLE_USER_SQL`
  (WorkerManager) と refresher の候補 SELECT に埋め込む。Rust 側ではユーザー ID をハッシュしない
  (`DefaultHasher` はプロセスごとにシードが変わり、`hashtext` と一致させる手段もないため、二重接続や取りこぼしの原因になる)。
- `hashtext` は `int4` を返し、`abs(-2147483648::int4)` は範囲外エラーになるので `abs` の前に `::bigint` へキャストする。
- `COUNT = 1` では `mod(x, 1) = 0` が全行で真なので、結果はシャード導入前と完全に一致する。
- `pulsoid.connection.changed` は全シャードが受け取るが、担当外のユーザーは `SPAWNABLE_USER_SQL` が行を返さないので何もしない。
  refresher も担当ユーザーだけをスキャンするので、シャード間で advisory lock を取り合わない
  (ロック自体はユーザー単位の排他として残る)。
- すべてのシャードが同じ DB に問い合わせるので、Postgres のメジャーアップグレードで `hashtext` が変わっても割り当ては常に一貫し、
  60 秒の reconcile で一度だけ担当が入れ替わる。
- `COUNT` の変更はほとんどのユーザーを再割り当てする。全シャードをまとめて再起動すること。新旧の設定が混在する間は、
  あるユーザーのワーカーが 2 プロセスにある / どこにもない状態が一時的に起こりうる。
- DB プールはプロセスごと。シャード数ぶんの `INGEST_DB_MAX_CONNECTIONS + 2 × REFRESH_CONCURRENCY + 4` の合計を
  DB の `max_connections` 内に収めること。
- 起動ログに `shard_index` / `shard_count` を出し、`pulsoid_ingest_shard_index` / `pulsoid_ingest_shard_count` gauge にも出す。

## NATS サブジェクト

| サブジェクト | 送信元 → 受信先 | 内容 |
|---|---|---|
| `hr.received.<user_id>` | pulsoid-ingest / api-backend (ingest) → ws-gateway | 心拍データ (WS ブロードキャスト用)。ws-gateway は視聴中のユーザーの分だけ購読 |
| `pulsoid.connection.changed` | api-backend / pulsoid-ingest (refresher) → pulsoid-ingest | トークン変更通知 |
| `perm.changed` | api-backend → ws-gateway | 閲覧権限に関わる変更の通知 (`PermissionChangeEvent`) |
| `hr.history.v1` (JetStream `HR_HISTORY`) | pulsoid-ingest → history-writer | 心拍履歴のバッチ (`HistoryBatch`)。永続・ACK 付き |
| `hr.history.dlq.v1` (JetStream `HR_HISTORY_DLQ`) | history-writer → 運用者 | 保存できなかった行 / メッセージ |

`hr.history.*` 以外は Core NATS (永続化なし、best-effort)。シャード化しても `hr.history.v1` は 1 つの Stream に集まる。

## Redis キー

| キー | 内容 | TTL |
|---|---|---|
| `latest_bpm:v2:{user_id}` | 最新心拍 (JSON) | 6 時間 |
| `auth:session:v2:{sha256(token)}` | ログインセッション (HASH: `user_id`, `created_at`, `expires_at`) | 30 日 (絶対期限) |
| `auth:user_sessions:v2:{user_id}` | ユーザーのセッション索引 (ZSET、score = `expires_at`) | 最大 score まで |
| `auth:oauth:discord:v1:{state}` | OAuth チケット (JSON) | 5 分 |

Pub/Sub チャネル: `auth:session_revoked:v2` (セッション失効通知。api → 全 ws-gateway)。

## 可観測性

### ログ

- ログは `hrmonitor` が起動時に 1 回だけ `common::telemetry::init_tracing` で初期化する (ロールは初期化しない)。
  `RUST_LOG` 未設定時の既定フィルタは `hrmonitor` と起動したロールの crate (`api_backend` / `ws_gateway` / `pulsoid_ingest`) を `info`。
  `LOG_FORMAT=json` で 1 行 1 JSON (本番のログ収集向け)、未指定または `pretty` で従来の人間向け表示。それ以外の値は起動時 panic。
  フィルタは従来どおり `RUST_LOG` が優先。
- api-backend はリクエストごとに `http` span (`request_id`, `method`, `route`) を張り、その中のログすべてに `request_id` が付く。
  - nginx が `X-Request-Id: $request_id` を付けて (クライアント指定値は上書き) プロキシするので、nginx と backend のログを突き合わせられる。
  - nginx を経由しない場合は受け取った `X-Request-Id` を引き継ぐが、`[A-Za-z0-9._-]{1,128}` 以外は捨てて UUID v4 を振り直す (ログ汚染対策)。
  - レスポンスにも `X-Request-Id` を返す (ユーザーからの不具合報告に添えてもらえる)。

### メトリクス (`/metrics`)

- `hrmonitor` は**内部専用の管理リスナー `:9090`** で `/metrics` (Prometheus text) と `/healthz` を提供する。
  プロセスに 1 つだけで、`all` では全ロールのメトリクスが 1 つの `/metrics` に出る (下表の「ロール」列は出力元の目安)。
  Compose では `expose` のみ (`ports` なし)、nginx はこのポートにルーティングしないので、公開経路から到達する手段はない。
  どのモードでも同じポート・同じパスなので scrape 設定も 1 種類で済む。`ADMIN_ADDR` で bind 先を変更可 (開発時に同一ホストで複数起動する場合)。
- ラベル値はすべて固定文字列。ユーザー ID・生パス・エラーメッセージはラベルにしない (カーディナリティと情報漏洩の両対策)。

| ロール | メトリクス | 型 | ラベル |
|---|---|---|---|
| api-backend | `http_requests_total` | counter | `method`, `route` (`MatchedPath`、未マッチは `unmatched`), `status` |
| api-backend | `http_request_duration_seconds` | histogram | `method`, `route` |
| api-backend | `ingest_samples_total` | counter (サンプル数) | `source="http"`, `outcome` = `accepted` / `cache_degraded` / `stale` / `superseded` / `db_error` |
| api-backend / pulsoid-ingest | `latest_bpm_cache_failures_total` | counter | `reason` = `error` / `timeout` (latest_bpm CAS の失敗。ライブ配信は続行) |
| api-backend | `ingest_auth_failures_total` | counter | `reason` = `missing` / `invalid` / `revoked` / `expired` |
| api-backend | `ingest_token_cache_total` | counter | `result` = `hit` / `miss` (ingest トークンのプロセス内キャッシュ。hit は DB 参照なし) |
| ws-gateway | `ws_active_connections` | gauge | `endpoint` = `me` / `users` / `groups` |
| ws-gateway | `ws_hub_watched_users` | gauge | — (`HrHub` のマップサイズ) |
| ws-gateway | `ws_nats_hr_subscriptions` | gauge | — (保持中の `hr.received.<user_id>` 購読数。反映遅延ぶんを除き `ws_hub_watched_users` と一致) |
| ws-gateway | `ws_connections_rejected_total` | counter | `reason` = `rate_limit_429` / `auth` / `origin` / `forbidden` |
| ws-gateway | `ws_disconnects_total` | counter | `endpoint`, `reason` = `client_close` / `shutdown` / `session_expired_4401` / `session_revoked_4401` / `session_unverified_1013` / `perm_revoked_4403` / `idle_timeout` / `write_timeout` / `error` |
| ws-gateway | `ws_broadcast_lagged_total` / `ws_broadcast_lagged_messages_total` | counter | `channel` = `hr` / `perm` / `session` (発生回数 / 欠落件数) |
| ws-gateway | `ws_rollback_suppressed_total` | counter | `source` = `hub` / `self_heal` (送信済みより古い `recorded_at` を送らなかった回数) |
| pulsoid-ingest | `pulsoid_workers_active` | gauge | — |
| pulsoid-ingest | `pulsoid_ingest_shard_index` / `pulsoid_ingest_shard_count` | gauge | — (このプロセスの `INGEST_SHARD_INDEX` / `INGEST_SHARD_COUNT`) |
| pulsoid-ingest | `pulsoid_ws_connected` | gauge | — (Pulsoid WS が接続中のワーカー数) |
| pulsoid-ingest | `pulsoid_disconnects_total` | counter | `reason` = `server_close` / `read_error` / `stream_ended` / `idle_timeout` / `ping_failed` / `ping_timed_out` |
| pulsoid-ingest | `pulsoid_connect_failures_total` | counter | — |
| pulsoid-ingest | `pulsoid_samples_received_total` | counter | — |
| pulsoid-ingest / history-writer | `pulsoid_history_*` | — | 履歴保存経路。一覧は「履歴保存 (JetStream)」の「監視すべきメトリクス」。旧 `pulsoid_batch_*` は廃止 |
| pulsoid-ingest | `pulsoid_token_refreshes_total` | counter | `outcome` = `ok` / `skipped` / `retryable_err` / `terminal_err` (起動時に全 outcome を 0 で登録) |

- ws-gateway の拒否理由は、Origin 検証・認証の各ガードを「内側でスタンプ、外側でスタンプ無しのエラーを数える」層で挟んで判定する
  (Origin の 403 とハンドラの閲覧権限 403 をステータスだけでは区別できないため)。
- `ws_disconnects_total` は接続ごとのドロップガードで数えるので、早期 return やパニックでも漏れない (理由未設定なら `error`)。

### Healthcheck

- Compose の `healthcheck` はどのモードでも `:9090/healthz` (ingest ロールには公開ポートが無いため、全モードで揃えた)。
  api / ws ロールの `:3001` / `:3002` の `/healthz` も残している。いずれも liveness のみ (依存先の再接続中に unhealthy にしてもリスタートを招くだけ)。

## キャッシュとセキュリティヘッダ (nginx)

- `/assets/*` — Vite のハッシュ付き成果物なので `immutable`、365 日。
- index.html (`/` と全クライアントルート) — `no-store`。`no-cache` では「戻る」やタブ復元のときにブラウザが再検証せず
  古い HTML (= 前のデプロイの SPA) を表示しうるため、保存自体をさせない。アイコンなどハッシュ無しの静的ファイルは `no-cache`。
- 開いたままのタブ: タブに戻ったとき (`visibilitychange` / BFCache 復帰、60 秒に 1 回まで) に `useAppUpdate` が `/` を取得し、
  ハッシュ付きアセット名が違えばリロードする。`/settings`・`/invite/*`・ダイアログ表示中・入力中・保存中は次の画面遷移か復帰まで延期。
  同じタイミングで `useRefreshOnReturn` が心拍プロフィール / グループ / (グループ画面のみ) 自分の設定を取り直す
  (一時的な失敗では表示を維持)。どちらも定期ポーリングはしない。
  取得は復帰の 500ms 後に始め、失敗・5 秒無応答なら 2 / 5 / 15 秒の間隔で再試行する (`lib/page-return.ts`)。iOS Safari は復帰と同時に始めた
  `fetch` が失敗することがあるため。60 秒の間隔は成功時だけ数え、時計は `Date.now()` (WebKit の `performance.now()` はスリープ中に進まない)。
- `/api/auth/*`, `/api/ingest/*` — 常に `no-store` (資格情報。api-backend も付ける二重の防御)。
- `/api/*` (WS 以外) — api-backend の `Cache-Control` をそのまま通し、**上流が何も返さなかったときだけ** nginx が `no-store` を補う
  (`map $upstream_http_cache_control $api_cache_control`)。無条件の `add_header` だと `Cache-Control` が 2 行になり、
  最も厳しい `no-store` が勝ってキャッシュ可能な応答を作れないため。nginx 自身の 429 / 502 / 504 は上流ヘッダが無いので `no-store`。
  api-backend は認証必須ルート全体で `no-store` を既定にし (`cache_control::no_store`、ハンドラが `Cache-Control` を決めた応答だけは上書きしない)、
  例外は 36h より前に終わる確定済み過去データ (`cache_control::finalized_json`: `private, max-age=3600` + `ETag` / 304 + `Vary: Cookie`) のみ。
  logout / logout-all の 204 は `Clear-Site-Data: "cache"` で共有端末にも残さない。詳細は docs/api.md「確定済み過去データのキャッシュ」。
- CSP の `connect-src` は `'self'` のみ (同一ホストの `ws:`/`wss:` を含む)。任意ホストへの WebSocket は許可しない。
- レート制限 (クライアント IP 単位、超過は **429**): `/api/auth/` 30 req/分 (burst 20)、`/api/` 10 req/秒 (burst 40)、
  `/api/ingest/` 5 req/秒 (burst 10, `client_max_body_size 16k`)、`/api/ws/` 同時接続 10。クライアント IP は cloudflared 経由の `CF-Connecting-IP` を、プライベートアドレスからの
  接続に限って信頼する (`set_real_ip_from`)。これが無いと全ユーザーが cloudflared の 1 アドレスに集約される。
- `Strict-Transport-Security` は HTTPS 経由 (`X-Forwarded-Proto: https`) の応答にのみ付与 (1 年, `includeSubDomains`, preload なし)。`server_tokens off`。
- セキュリティヘッダは `config/security-headers.json` で管理する。nginx は同じ階層に `add_header` があると上位の設定を継承しないため、**`add_header` を持つすべての location で生成済みの `/etc/nginx/security-headers.conf` を include する**。
- CSP の `img-src` は Discord のアバター、`style-src 'unsafe-inline'` は Recharts の SVG 用。`connect-src 'self'` で同一ホストの API と WebSocket に限定する。

## フロントエンド配信 (Cloudflare Workers)

SPA (`frontend/dist`) は Cloudflare Workers の Static Assets で配信し、`/api/*` は Worker を通さずオリジン (cloudflared → nginx) へ流す。
同じホストのままなので Cookie (`__Host-`)・Origin 検証・CSP `connect-src 'self'` は変わらない。

- **Worker** (`frontend/wrangler.jsonc`): Worker スクリプトの無い assets だけの Worker。`not_found_handling: "single-page-application"` で
  未知のパスは index.html (200)。`workers_dev` / `preview_urls` は無効 (`*.workers.dev` には `/api/` が無く、`PUBLIC_ORIGIN` とも違うため)。
  デプロイは `cd frontend && npm run deploy` (ビルド + `wrangler deploy`)。Workers Builds (Git 連携) を使う場合はルートディレクトリ `frontend`、
  ビルド `npm run build`、デプロイ `npx wrangler deploy`。
- **ルート** (ダッシュボードの Workers Routes。リポジトリ外の設定):
  1. `<host>/*` → `hrmonitor-frontend`
  2. `<host>/api/*` → **Worker なし (None)**。必須。無いと assets の SPA フォールバックが `/api/...` にも index.html (200) を返し、
     API・WebSocket・OAuth コールバックがすべて壊れる
  3. `<host>/healthz` → Worker なし (外部から死活監視する場合)。無いと SPA の HTML が 200 で返る
  - より具体的なパターンが優先される。Custom Domain ではなく Route で割り当てること (Custom Domain は Worker がオリジンになり、
    除外ルートでオリジンへ流せない)。DNS はトンネルの CNAME (Proxied) のまま。
  - 確認: `curl -sI https://<host>/api/auth/session` が `401` + `application/json` (HTML なら除外ルートが効いていない)。
- **ヘッダ**は `frontend/build/headers.ts` が共通 JSON から生成する。Vite は `dist/_headers` を出力し、nginx イメージのビルドでは
  `generate-nginx.ts` が公開ディレクトリの外に `security-headers.conf` と HTTPS 時だけ HSTS を有効にする `hsts.conf` を出力する。
  Cache-Control は配信環境ごとに設定する。`/assets/*` は 1 年 `immutable`、
  `public/` のハッシュ無しファイルは `no-cache`、それ以外 (index.html と全クライアントルート) は `no-store`。
  `_headers` は request path で照合され、規則はパスのバイト順に適用されるので、`/*` の `no-store` を狭い規則が `! Cache-Control` で外して置き換える。
- nginx イメージには `_headers` を含めない。CI では `wrangler deploy --dry-run` に加え、nginx イメージと `wrangler dev` を起動し、
  `frontend/build/compare-headers.ts` で SPA、アイコン、JS、CSS の実レスポンスを共通 JSON とキャッシュ要件に照らして検査する。
  nginx には `X-Forwarded-Proto: https` を送り、通常の HTTP では HSTS が付かないことも確認する。
- Cloudflare Access でホストを保護している場合も Worker の前で効くので、SPA の配信も従来どおり Access の内側。

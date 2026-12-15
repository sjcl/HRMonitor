# アーキテクチャ

## 概要

Pulsoid から心拍数を取り込み、TimescaleDB に保存し、WebSocket でブラウザへプッシュ配信する。認証は Rust バックエンドが所有し、フロントエンドは静的な SPA として配信される。

```
                      ┌─────────────────┐
   ブラウザ ──────────▶│  cloudflared    │  (prod プロファイルのみ)
                      └────────┬────────┘
                               ▼
                      ┌─────────────────┐
                      │  nginx :80      │  唯一の公開エントリポイント
                      └────────┬────────┘
        ┌──────────────────────┼──────────────────────┐
        ▼                      ▼                      ▼
  /assets/*, /*         /api/auth/*, /api/*      /api/ws/*
  静的 SPA (dist)       API_UPSTREAM             WS_UPSTREAM
                        (既定 hrmonitor:3001)    (既定 hrmonitor:3002)
                      ┌────────┴──────────────────────┴───────┐
                      │ hrmonitor all (1 プロセス)             │
                      │   api ロール  (api-backend)    :3001   │
                      │   ws ロール   (ws-gateway)     :3002   │
                      │   ingest ロール (pulsoid-ingest)       │──── Pulsoid WebSocket / OAuth
                      │   :9090 /metrics /healthz (全ロール共通)│
                      └────────┬──────────────────────────────┘
                               ├── TimescaleDB
                               ├── Redis
                               └── NATS (ロール間通信はプロセス内でも NATS 経由)
```

## サービス

| サービス | 役割 |
|---|---|
| `nginx` | SPA のビルドと配信、リバースプロキシ、セキュリティヘッダ |
| `hrmonitor` | バックエンド全ロール (`hrmonitor all`)。下表のロールを 1 プロセスで並列起動 |
| `migration` | `hrmonitor` と同じイメージで `hrmonitor migrate` を一度だけ実行 |
| `timescaledb` | 心拍時系列 (hypertable) とユーザー / グループ |
| `redis` | 最新心拍キャッシュ + リフレッシュセッション (AOF 有効) |
| `nats` | サービス間メッセージング (Core NATS、JetStream 不使用) |

`nginx` 以外はすべて Docker 内部ネットワークのみ (`expose` のみで `ports` なし)。本番に Node.js プロセスは存在しない — SPA は nginx イメージのビルド段階で生成される。

### ロールと単一バイナリ

バックエンドは単一バイナリ `hrmonitor` (`backend/hrmonitor`) で、サブコマンドで起動するロールを選ぶ。
各ロールの実装は従来どおり別 crate (ライブラリ) で、モジュール境界は変わらない。

| コマンド | ロール crate | 内容 | ポート |
|---|---|---|---|
| `hrmonitor all` | 下 3 つ | api + ws + ingest を 1 プロセスで並列起動 | 3001, 3002, 9090 |
| `hrmonitor api` | `api-backend` | REST API、Discord OAuth、JWT 発行、リフレッシュセッション、自前クライアント ingest | 3001, 9090 |
| `hrmonitor ws` | `ws-gateway` | WebSocket 配信専用。`JWT_PRIVATE_KEY` を読まない | 3002, 9090 |
| `hrmonitor ingest` | `pulsoid-ingest` | Pulsoid WS ワーカー + トークンリフレッシャー + BatchWriter | 9090 |
| `hrmonitor migrate` | `migration` | マイグレーションを適用して終了 | — |
| `hrmonitor gen-keys` / `gen-jwt-key --kid <kid>` | `api-backend` | 鍵の生成 (標準出力のみ、リスナーを開かない) | — |

- **プロセス共通の初期化は `hrmonitor` だけが行う**: ログ初期化、Prometheus recorder、`:9090` 管理リスナー、
  SIGTERM/SIGINT の受信。各ロールは `run(shutdown: CancellationToken)` を公開し、トークンが cancel されたら
  自分のドレインを終えて return する。`all` でも管理リスナーとトークンはプロセスに 1 つだけ。
- **ロール間は同一プロセスでも NATS 経由**。`all` と、`api` / `ws` / `ingest` を別コンテナで立てた構成は
  同じコードパスを通る。分割時は nginx の `API_UPSTREAM` / `WS_UPSTREAM` を向け直すだけで、nginx の設定ファイルは変えない
  (`nginx/templates/upstreams.conf.template` を公式イメージの envsubst が起動時に展開する)。
- **終了**: シグナルで共通トークンを cancel → 全ロールのドレイン完了を待つ → 最後に管理リスナーを止める
  (ドレイン中の scrape にも応答する)。api / ws は数秒以内、ingest は実行中のトークンリフレッシュを待つため最大 ~30 秒。
  Compose の `stop_grace_period: 45s` はこのため。ingest は先にワーカーを生み得るタスク (NATS 購読・定期 reconcile) を止めてから
  ワーカーを止める (`all` では他ロールのドレイン中もプロセスが生きているため)。
- **障害時**: ロールが起動時に panic した (環境変数の欠落など) 場合、またはトークン cancel 前に return した場合はプロセス全体を
  exit 1 で落とす (`spawn_critical_task`)。`all` が一部のロール欠けのまま動き続けることはない。
- **DB プールはロールごとに独立**: api 5 (`API_DB_MAX_CONNECTIONS`)、ws 10 (`WS_DB_MAX_CONNECTIONS`)、
  ingest 5 (`INGEST_DB_MAX_CONNECTIONS`) + リフレッシュ用 `2 × REFRESH_CONCURRENCY + 4`。`all` の既定合計は 44 本で、
  PostgreSQL 既定の `max_connections` (100) に収まる。互いにプールを食い合わない。
- **Cargo feature**: `hrmonitor` は `api` / `ws` / `ingest` / `migrate` の feature を持ち、既定は全部入り (Docker イメージもこれ)。
  `--no-default-features --features ws` でビルドすると `api-backend` がリンクされず `common` も `jwt-issue` 無しでコンパイルされるので、
  署名コードがバイナリに存在しない (下記「鍵の分離」)。CI がこれを検査する。

## 認証アーキテクチャ

### 設計の要点

認証 (このリクエストは誰か) と認可 (この人はこれを見てよいか) を分離している。

- **認証**は Ed25519 JWT のローカル署名検証のみ。データベースにも Redis にも触れない。
- **認可**は毎回データベースを参照する。グループ所属や心拍公開範囲は変わりうるので、最長 30 分有効なトークンの内容を信用してはならない。

この分離のため、JWT には `iss` / `aud` / `sub` / `sid` / `iat` / `exp` / `jti` しか入らない。メール、Discord トークン、権限、心拍データは**含めない**。

### トークン

| | アクセストークン | リフレッシュトークン |
|---|---|---|
| 形式 | Ed25519 (EdDSA) JWS | CSPRNG 32 バイト |
| Cookie | `__Host-hrmonitor_session` | `__Host-hrmonitor_refresh` |
| 値 | JWT | `{sid}.{secret}` |
| 有効期限 | 30 分 | 30 日 (ローテーションで延長されない) |
| サーバー側の保存 | なし | Redis に HMAC-SHA256 のみ |

Cookie は本番で `Secure; HttpOnly; SameSite=Lax; Path=/`、`Domain` なし。開発時は `__Host-` が平文 HTTP で使えないため別名 (`hrmonitor_session_dev` など) に切り替わるが、これは明示的な `AUTH_INSECURE_DEV_COOKIES=1` と、`PUBLIC_ORIGIN` がループバックであることの両方を満たす場合に限られる。それ以外では起動を拒否する。ビルドプロファイル (debug/release) では判定しない — Dockerfile は開発用 compose でも `--release` でビルドするためである。

### 鍵配布

`JWT_PUBLIC_KEYS` は標準の JWK Set (`kty=OKP`, `crv=Ed25519`, `alg=EdDSA`, `use=sig`)。起動時に検証し、`kid` の重複・空文字・秘密要素 `d` の混入をすべて拒否する。

- 秘密鍵 (`JWT_PRIVATE_KEY`) を読むのは api ロールのみ。`hrmonitor ws` は秘密鍵が未設定でも起動する。
- ws-gateway crate は `common` の `jwt` feature だけを有効にするため、crate として署名コードに依存できない。
  - 既定の `hrmonitor` バイナリ (全ロール入り) には api ロール経由で署名コードが含まれるので、ws 分離デプロイでの保証は
    「`hrmonitor ws` は秘密鍵を読まない + 環境変数に渡さない」という実行時の分離になる。
  - コンパイル時の保証が欲しい場合は `cargo build -p hrmonitor --no-default-features --features ws` で ws 専用バイナリを作る。
    このバイナリには**署名側のコードが存在しない** (CI で `cargo tree` により検査)。
- api-backend は起動時に、秘密鍵から導出した公開鍵が `JWT_ACTIVE_KID` の JWK と一致することを確認する。

`kid` はメモリ上の `HashMap` のキーとしてのみ使い、ファイルパス・URL・DB クエリには使わない。

検証時には RFC 8725 に沿って、`alg` を `EdDSA` に固定 (`kid` を見る前に確認)、ヘッダの未知パラメータ (`crit` / `b64` / `jku` / `jwk` など) を一括拒否、トークンとセグメントの長さ上限、`iat` が未来すぎないこと、`iat <= exp`、最大有効期間の超過を確認する。`exp` の判定は RFC 7519 §4.1.4 に従い `now >= exp + leeway` (境界を含めて失効)。

### Discord OAuth フロー

```
GET /api/auth/login/discord
  ├─ PKCE verifier / challenge (S256) を生成
  ├─ state と nonce を CSPRNG で生成
  ├─ Redis: auth:oauth:discord:v1:{state} = {verifier, HMAC(nonce), return_to, tz}  TTL 5分
  ├─ Set-Cookie: __Host-hrmonitor_oauth = nonce  (Max-Age 300)
  └─ 302 → Discord

GET /api/auth/callback/discord?code&state
  ├─ nonce Cookie を読む (無ければ失敗)
  ├─ Redis: GETDEL で state を 1 回限り消費
  ├─ nonce の HMAC を定数時間で照合 ← ここが login CSRF 対策 (RFC 9700 §2.1)
  ├─ code + verifier を交換 → identify で Discord プロフィール取得
  ├─ users / accounts を upsert (advisory lock で同時初回ログインを直列化)
  ├─ Redis にリフレッシュセッションを作成
  └─ 302 → return_to  (アクセス / リフレッシュ Cookie を発行、oauth Cookie を削除)
```

Discord のアクセストークンは `identify` 呼び出し後に破棄し、保存しない。スコープは `identify` のみで、メールアドレスは要求しない。

`return_to` は `PUBLIC_ORIGIN` をベースに URL としてパースし、origin の完全一致を確認する。バックスラッシュや制御文字を含む入力は事前に拒否する (ブラウザ間のパース差異による bypass 対策)。

初回ログイン時のみ、クエリ `?tz=` で渡された IANA タイムゾーンを検証して `users.timezone` に設定する (不正・欠落なら `UTC`)。既存ユーザーのタイムゾーンはログインで上書きしない。

### リフレッシュのローテーション

`POST /api/auth/refresh` は Lua スクリプト 1 往復でアトミックに処理する。

```
current_hash と一致            → ローテーション           (200, 新 Cookie)
previous_hash と一致 & grace内 → 正当な並行アクセス       (200, 勝者と同じ Cookie)
previous_hash と一致 & grace外 → 再利用検知、セッション削除 (401)
どれとも一致しない             → セッションは残す          (401)
```

grace 窓 (10 秒) が必要な理由は 2 つある。複数タブの同時リフレッシュと、**ローテーションは成功したがレスポンスが届かなかった**場合である。後者に対応するため、新しい secret の AES-256-GCM 暗号文を grace と同じ寿命の Redis キーに置き、grace 経路で復号して勝者と同一のトークンを返す。AAD は `(version, sid, new_current_hash)` — いずれも Lua 実行前に確定するため、1 往復・原子的という性質を壊さずに済む (新しい `rotation` 値は Lua 内でしか決まらないので AAD には使えない)。

「未知の secret ではセッションを消さない」のは意図的である。`sid` は JWT にもリフレッシュ Cookie にも入っており秘密ではないため、任意の不正値で失効できると他人を強制ログアウトさせられてしまう。代償として、2 世代以上前のトークンの遅い再生はファミリー失効まで至らず 401 のみになる。

リフレッシュ Cookie の `Max-Age` はセッションの残り時間 (`exp - now`) に合わせ、ローテーションで 30 日にリセットしない。

### ログアウト

`POST /api/auth/logout` は有効なアクセストークンを要求しない。期限切れのタブからでもログアウトできる必要があるためである。ただし `sid` を名乗るだけでは失効させない。失効の根拠になるのは次のいずれかで、どちらも「そのセッションを保持している証明」である:

1. **有効なアクセス JWT** — 署名検証済みなので、その `sid` クレームをそのまま権限として扱う。
2. **リフレッシュ Cookie** — secret の HMAC が Redis 上の `current_hash` / `previous_hash` と一致した場合のみ。判定と削除は Lua (`REVOKE_SCRIPT`) で原子的に行うので、同時実行中のローテーションに割り込まれない。

これは上の「未知の secret ではセッションを消さない」と同じ理由による。`sid` の提示だけで消せると、`sid` を知った者が誰でも対象ユーザーを強制ログアウトさせられる。どちらの根拠も無い場合は Redis に触れず、それでも 204 を返して Cookie を消す (セッションの存在を探る手掛かりを与えないため)。

なお失効側では `previous_hash` を grace 窓の期限に関係なく受け付ける。失効は fail-safe 方向の操作であり、ローテーション直後にログアウトしたタブを取り残さないためである (grace 経過後の旧世代提示はリフレッシュ側でも再利用検知として失効するので、結果は一致する)。

Redis の削除に失敗した場合は **503 を返し、認証 Cookie を残す**。成功したように見せるとリフレッシュトークンが最大 30 日生き残るためで、SPA は成功するまで再試行する。

### 障害時の挙動

Redis が落ちている間も、既存のアクセス JWT は最大 30 分そのまま有効である (ローカル検証のため)。リフレッシュとログインだけが 503 で失敗し、SPA はログイン画面へ飛ばさずに再試行する。

AOF (`appendfsync everysec`) を有効にしているため Redis の再起動でセッションは概ね残るが、直近 1 秒以内に作成・回転されたものは失われうる。

Redis 接続は `redis::aio::ConnectionManager` (`common::redis_conn`) で、接続断を検出すると背後で再接続する。**Redis を再起動してもサービスの再起動は不要**である。以前使っていた `MultiplexedConnection` には自動再接続が無く、Redis 再起動後はプロセスを再起動するまで Redis 処理が失敗し続けていた (`/healthz` は静的な `"ok"` なので、その間もコンテナは正常扱いだった)。

失敗したコマンドは再実行せず呼び出し元に返す。ローテーションの Lua スクリプトを盲目的に再適用しないためであり、再試行は本来それを持つべき層 — 503 を再試行する SPA、10 秒ごとの WS self-heal、次の Pulsoid フレーム — が担う。再接続の再試行回数を既定の 6 回から 1 回に絞っているのも同じ理由で、この再試行予算は待っているコマンドのレイテンシにそのまま乗るため、Redis 断中の `/api/auth/refresh` は粘らず数秒で 503 を返す。

`/healthz` が Redis を見ないのは意図的である。manager が自力で復帰する以上、復帰中の窓でコンテナを unhealthy にするのは何もしないより悪い。接続の確立自体も遅延評価なので、Redis が落ちている状態でも各サービスは起動する。

アクセス JWT は即時失効できない。ログアウトや再利用検知の後も、発行済みの JWT は最大 30 分間有効である。

## CSRF / Origin

すべてのブラウザ通信は nginx を通じて単一オリジンになるため、CORS レイヤーは存在しない。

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
                               └─(try_send)→ BatchWriter (全ワーカー共有) ─(500 件 or 5 秒)→ TimescaleDB へ一括 INSERT
```

pulsoid-ingest はライブ経路と履歴の永続化を分離している (以前は 1 フレームごとに 1 トランザクションで、ユーザー数 × 1 Hz が
5 接続のプールに流れていた):

1. フレームをパースしたら、まず `common::ingest::record_live` (latest_bpm CAS → `hr.received`) を実行する。
   WS 配信のレイテンシは従来どおり。Redis が失敗・200ms 以内に応答しなくてもライブ配信は止めない (下記「Redis 障害時」)。
2. 履歴行は `BatchSender::enqueue` (`try_send`、容量 4096) で共有 `BatchWriter` に渡す。チャネルが満杯ならブロックせず捨てて
   `pulsoid_batch_dropped_total` を加算し警告する (過負荷が続いても警告は 1 回、次のフラッシュ成功で再アーム)。
   ワーカーの読み取りループや Ping/Pong は DB の速度に左右されない。Redis 失敗時も履歴は投入し、フレームのエラー扱いにもしない。
3. `BatchWriter` はバッファが 500 件に達するか、最古の行から 5 秒経つかの早い方で `insert_samples_multi`
   (複数ユーザー混在の `UNNEST` 1 クエリ) を実行する。DB エラーは 200ms → 400ms のバックオフで最大 2 回リトライし、
   それでも失敗したらそのバッチを破棄して `pulsoid_batch_flush_errors_total` を記録する (メモリを無制限に膨らませない)。
4. 終了時は `shutdown_all()` (全ワーカー停止) → `flush_and_join()` (受付停止 → チャネルを drain → 残りをフラッシュ) の順なので、
   終了直前の最大 5 秒分の履歴も失わない。

そのため `heart_rate_records` は最大 5 秒程度遅れて反映される (ライブ値と `latest_bpm` は即時)。

pulsoid-ingest の Pulsoid WS ワーカーは接続中、30 秒ごとに WebSocket Ping を送る。Text / Binary / Ping / Pong を 90 秒間ひとつも受信しなければ transport がサイレントに停止したとみなし、接続を捨てて既存の再接続経路 (状態を `pending` に戻してバックオフ後に再接続) へ合流する。これは terminal な `error` ではないので再認可は不要。Pong が返らないこと単独では切断しない — 心拍 Text が流れていれば接続は維持され、逆にセンサーが offline でも Pong が届く限り維持される。

自前クライアントの `POST /api/ingest/heart-rates` (api-backend) は一括版の `common::ingest::record_samples` を通る
(クライアントのリクエスト自体がバッチで、履歴が保存されたかを応答で知る必要があるため同期書き込みのまま)。
最新値の判定 (2〜4) は pulsoid-ingest と同じ `record_live` なので、staleness / 巻き戻り防止のルールは 1 か所:

1. 全サンプルを `UNNEST` で 1 クエリにまとめて `heart_rate_records` へ INSERT (失敗したら何も保存されずエラー)。
   `(user_id, recorded_at)` は一意 (`idx_hr_user_time`) で、書き込みは `ON CONFLICT DO UPDATE` の冪等な upsert。
   同一バッチ内の同じ秒は `WITH ORDINALITY` + `DISTINCT ON` で最後の 1 件に絞る (同じ行を 1 文で 2 回更新するとエラーになるため)。
   同じ値の再送は何もしない (`received_at` も連続集約も触らない)。pulsoid-ingest の `insert_samples_multi` も同じ規則なので、
   コミット済みのフラッシュをリトライしても履歴は重複しない。
2. バッチ中で `recorded_at` が最大のサンプルだけを最新値の候補にする。`latest_bpm_ttl_secs` で 6 時間以上前なら最新値を更新しない。
3. Redis の Lua (`UPDATE_LATEST_SCRIPT`) で「キャッシュの `recorded_at` の方が**厳密に**新しければ何もしない、そうでなければ `SET EX`」を原子的に行う。
   同じ秒の値は上書きする (Pulsoid の `measured_at` は秒に切り捨てるため、同じ秒に 2 つの実測値が来うる)。
4. 3 で書き込んだときに `hr.received.<user_id>` を publish (100ms のタイムアウト付き best-effort)。
   2 で Stale と判定したとき (Redis に問い合わせる前にローカルで判定) と、3 が「キャッシュの方が新しい」(Superseded) と答えたときは publish しない。

これによりバックフィルや到着順の入れ替わりで現在値が巻き戻ることはない。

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

WebSocket はアップグレード時に一度だけ認証されるため、トークンの `exp` に達したら close code **4401** で切断する。SPA はリフレッシュしてから再接続する。

他人のデータやグループを見る接続の再認可は、api-backend が DB コミット後に publish する `perm.changed` を契機に即時に行う。イベントは「何が変わったか」だけを伝えるヒントで、ws-gateway は必ず DB を引き直して判断する (イベント自体が権限を与えたり奪ったりすることはない)。権限を失っていれば close code **4403** で切断する。NATS は at-most-once なので、30 秒ごとの再認可もセーフティネットとして残している。

| イベント (`kind`) | 発生元 | 単一ユーザー接続 | グループ接続 |
|---|---|---|---|
| `user_visibility_changed` | `PATCH /api/users/me` で `heart_rate_visibility` 指定時 | 対象ユーザー本人なら再確認 | 表示中のメンバーなら差分更新 |
| `group_membership_changed` | 共有設定変更 / 退出 / 招待受諾 | 閲覧者か対象ユーザーなら再確認 | 同じグループなら差分更新 |
| `group_deleted` | グループ削除 / オーナー単独退出 | 常に再確認 (所属が消えていて絞り込めないため) | 同じグループなら再確認 → `4403` |

ws-gateway は 30 秒ごとに Ping を送り、クライアントから 90 秒間何も届かなければ (Pong 含む) 切断する。1 ユーザーの同時接続数は `WS_MAX_CONNECTIONS_PER_USER` (既定 10) で制限し、超過時はアップグレード前に 429 を返す。

ブラウザは失敗した WebSocket アップグレードのステータスや本文を読めないため、SPA は接続前に `GET /api/auth/session` でトークンの鮮度を確認する。

## 日別統計と `heart_rate_1m`

`GET /api/users/{id}/heart-rates/daily-stats` は生の `heart_rate_records` (1 日最大 86,400 行、7 日超は圧縮チャンクの展開が必要) ではなく、
連続集約 `heart_rate_1m` (1 日最大 1,440 行) から計算する。

- `heart_rate_1m.avg_bpm` は丸めていない `FLOAT8` なので、`ROUND(avg_bpm * sample_count)` で各分の整数合計を正確に復元できる。
  それを `numeric` で合計して 1 回だけ割るので、`.x5` の丸めも含めて生データの `ROUND(AVG(bpm)::numeric, 1)` と完全に一致する
  (`api-backend/tests/daily_stats.rs` が実 DB で検証)。
- 現行の UTC オフセットはすべて分単位なので、分バケットが日付境界をまたぐことはない。
- `materialized_only = false` なので当日の未マテリアライズ分も含まれる。
- 連続集約のリフレッシュポリシーは `start_offset => 25 hours`。ingest API は 24 時間前までのバックフィルを受け付けるので、
  旧設定 (5 分) のままだとマテリアライズ済みの分への遅延 INSERT が集約に反映されず、日別統計が生データとずれる。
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
- DB プールはワーカー / BatchWriter 用 5 本 (`INGEST_DB_MAX_CONNECTIONS`) + リフレッシュ用 `2 × REFRESH_CONCURRENCY + 4` 本を 1 つのプールで共有。
- 終了時 (SIGTERM) は新規候補の投入を止め、実行中のリフレッシュを最後まで待つ (Tx B で `pending` にした行を放置しないため)。
  ワーカー停止 + BatchWriter の flush と並行して待つ。Compose の `stop_grace_period: 45s` はこのため。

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

## Redis キー

| キー | 内容 | TTL |
|---|---|---|
| `latest_bpm:v2:{user_id}` | 最新心拍 (JSON) | 6 時間 |
| `auth:session:v1:{sid}` | リフレッシュセッション (JSON) | 30 日 |
| `auth:rotation:v1:{sid}` | 直近発行 secret の AEAD 暗号文 | 10 秒 |
| `auth:oauth:discord:v1:{state}` | OAuth チケット (JSON) | 5 分 |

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
| ws-gateway | `ws_active_connections` | gauge | `endpoint` = `me` / `users` / `groups` |
| ws-gateway | `ws_hub_watched_users` | gauge | — (`HrHub` のマップサイズ) |
| ws-gateway | `ws_nats_hr_subscriptions` | gauge | — (保持中の `hr.received.<user_id>` 購読数。反映遅延ぶんを除き `ws_hub_watched_users` と一致) |
| ws-gateway | `ws_connections_rejected_total` | counter | `reason` = `rate_limit_429` / `auth` / `origin` / `forbidden` |
| ws-gateway | `ws_disconnects_total` | counter | `endpoint`, `reason` = `client_close` / `shutdown` / `token_expired_4401` / `perm_revoked_4403` / `idle_timeout` / `write_timeout` / `error` |
| ws-gateway | `ws_broadcast_lagged_total` / `ws_broadcast_lagged_messages_total` | counter | `channel` = `hr` / `perm` (発生回数 / 欠落件数) |
| ws-gateway | `ws_rollback_suppressed_total` | counter | `source` = `hub` / `self_heal` (送信済みより古い `recorded_at` を送らなかった回数) |
| pulsoid-ingest | `pulsoid_workers_active` | gauge | — |
| pulsoid-ingest | `pulsoid_ingest_shard_index` / `pulsoid_ingest_shard_count` | gauge | — (このプロセスの `INGEST_SHARD_INDEX` / `INGEST_SHARD_COUNT`) |
| pulsoid-ingest | `pulsoid_ws_connected` | gauge | — (Pulsoid WS が接続中のワーカー数) |
| pulsoid-ingest | `pulsoid_disconnects_total` | counter | `reason` = `server_close` / `read_error` / `stream_ended` / `idle_timeout` / `ping_failed` / `ping_timed_out` |
| pulsoid-ingest | `pulsoid_connect_failures_total` | counter | — |
| pulsoid-ingest | `pulsoid_samples_received_total` | counter | — |
| pulsoid-ingest | `pulsoid_batch_dropped_total` | counter | `reason` = `full` / `closed` |
| pulsoid-ingest | `pulsoid_batch_flush_errors_total` / `pulsoid_batch_rows_discarded_total` | counter | — (リトライ後に破棄したバッチ数 / 行数) |
| pulsoid-ingest | `pulsoid_batch_rows_written_total` | counter | — |
| pulsoid-ingest | `pulsoid_batch_flush_duration_seconds` | histogram | — (リトライ込み) |
| pulsoid-ingest | `pulsoid_token_refreshes_total` | counter | `outcome` = `ok` / `skipped` / `retryable_err` / `terminal_err` (起動時に全 outcome を 0 で登録) |

- ws-gateway の拒否理由は、Origin 検証・認証の各ガードを「内側でスタンプ、外側でスタンプ無しのエラーを数える」層で挟んで判定する
  (Origin の 403 とハンドラの閲覧権限 403 をステータスだけでは区別できないため)。
- `ws_disconnects_total` は接続ごとのドロップガードで数えるので、早期 return やパニックでも漏れない (理由未設定なら `error`)。

### Healthcheck

- Compose の `healthcheck` はどのモードでも `:9090/healthz` (ingest ロールには公開ポートが無いため、全モードで揃えた)。
  api / ws ロールの `:3001` / `:3002` の `/healthz` も残している。いずれも liveness のみ (依存先の再接続中に unhealthy にしてもリスタートを招くだけ)。

## キャッシュとセキュリティヘッダ (nginx)

- `/assets/*` — Vite のハッシュ付き成果物なので `immutable`、365 日。
- `/` (index.html) — `no-cache`。ハッシュ付きアセットを指すため常に再検証が必要。
- `/api/auth/*`, `/api/*` (WS 以外) — `no-store`。心拍履歴などユーザー固有データをブラウザ・中間プロキシに残さない。api-backend も認証必須ルート全体に `no-store` を付ける (二重の防御)。
- CSP の `connect-src` は `'self'` のみ (同一ホストの `ws:`/`wss:` を含む)。任意ホストへの WebSocket は許可しない。
- レート制限 (クライアント IP 単位、超過は **429**): `/api/auth/` 30 req/分 (burst 20)、`/api/` 10 req/秒 (burst 40)、
  `/api/ingest/` 5 req/秒 (burst 10, `client_max_body_size 16k`)、`/api/ws/` 同時接続 10。クライアント IP は cloudflared 経由の `CF-Connecting-IP` を、プライベートアドレスからの
  接続に限って信頼する (`set_real_ip_from`)。これが無いと全ユーザーが cloudflared の 1 アドレスに集約される。
- `Strict-Transport-Security` は HTTPS 経由 (`X-Forwarded-Proto: https`) の応答にのみ付与 (1 年, `includeSubDomains`, preload なし)。`server_tokens off`。
- セキュリティヘッダ (CSP, HSTS, `X-Content-Type-Options`, `Referrer-Policy`, `X-Frame-Options`) は `nginx/security-headers.conf` に置き、**`add_header` を持つすべての location で `include` する**。nginx は同一階層に `add_header` が 1 つでもあると上位階層のものを継承しないため、`server` レベルに書くだけでは HTML と JS から消えてしまう。

# API 仕様

すべてのエンドポイントは同一オリジン (`PUBLIC_ORIGIN`) から nginx 経由で提供される。認証は Cookie (`__Host-hrmonitor_session`) に載った不透明なセッショントークンで行い、`Authorization` ヘッダは使わない。サーバーは毎リクエスト Redis でセッションを確認する。
唯一の例外は [自前クライアントからの心拍送信](#自前クライアントからの心拍送信-ingest) (`/api/ingest/*`) で、こちらは Bearer トークンのみで認証し、Cookie も `Origin` も見ない。

- `{id}` には `me` を指定できる (認証ユーザー自身に解決される)。
- 状態を変更するメソッド (GET/HEAD/OPTIONS 以外) は `Origin` ヘッダが `PUBLIC_ORIGIN` と完全一致しなければ **403**。ヘッダ欠落も 403。
- エラーは `{"error": "..."}` の JSON で返る。
- 認証必須のエンドポイントは `Cache-Control: no-store` を返す (エラー応答を含む)。
  例外は[確定済みの過去データ](#確定済み過去データのキャッシュ)だけで、`private, max-age=3600` + `ETag` を返す。
- 認証必須のエンドポイントは、Cookie なし・不正・存在しない・期限切れのセッションで **401**、セッションストア (Redis) に到達できなければ **503** (Cookie は変更しない。一時障害として再試行すること)。
- 閲覧権限の無いリソースには 200 を返さない。存在しないものは **404**、権限が無いものは **403** (グループ非所属は存在を隠すため **404**)。

### 確定済み過去データのキャッシュ

次の 4 本は、対象範囲がもう変わり得ない (範囲の終端が `now - 36h` より前。ingest API のバックフィル上限 24h と
Pulsoid 履歴の JetStream 保持 24h の大きい方に、遅延・DB 復旧・連続集約の再計算の余裕 12h を足したもの) ときに限り `Cache-Control: private, max-age=3600`、`ETag`、`Vary: Cookie` を返し、
`If-None-Match` が一致すれば本文なしの **304** を返す。それ以外 (当日・直近 36 時間を含む、`to` 省略など) は従来どおり `no-store`。

| エンドポイント | 範囲の終端 |
|---|---|
| `GET /api/users/{id}/heart-rates/by-date?date=` | `date` の翌日 0 時 (UTC) + 14h (最も遅い地域の日付の終わり。タイムゾーンは引かない) |
| `GET /api/users/{id}/heart-rates/minute-stats/by-date?date=` | 同上 |
| `GET /api/users/{id}/heart-rates/daily-stats?date=` | 同上 |
| `GET /api/users/{id}/heart-rates/minute-stats?period=&to=` | `to` + 60 秒 (最後の 1 分バケット) |

- `private` なので共有キャッシュ (Cloudflare 等) には載らない。ブラウザのキャッシュは `Vary: Cookie` でセッションごとに分かれ、
  logout / logout-all の `Clear-Site-Data: "cache"` で消える。
- 最大 1 時間は再検証しないため、閲覧権限を失った閲覧者・タイムゾーンを変えたユーザーのブラウザに、取得済みの応答が最長 1 時間残る。

## 認証

### `GET /api/auth/login/discord`

Discord の認可画面へリダイレクトする。

| クエリ | 説明 |
|---|---|
| `return_to` | 認証後の遷移先。同一オリジンの絶対パスのみ。不正な値は `/me` に落とす |
| `tz` | ブラウザの IANA タイムゾーン。**初回ログイン時のみ** `users.timezone` の初期値に使う |

`__Host-hrmonitor_oauth` Cookie (Max-Age 300) を発行する。**302**。

### `GET /api/auth/callback/discord`

Discord からのコールバック。`code` と `state` を受け取る。`state` は 1 回限り消費され、`__Host-hrmonitor_oauth` Cookie の nonce と照合される。

成功時は**新しい**セッショントークンを発行して (同時セッション数が上限 30 を超える場合は最も古いセッションを失効させ、その WebSocket も `4401` で切る) `__Host-hrmonitor_session` Cookie (Max-Age = 30 日の残り) に載せ、旧リフレッシュ Cookie (`__Host-hrmonitor_refresh`) を削除し、リクエストに既存のセッション Cookie があればそのセッションを失効させてから `return_to` へ **302**。失敗時は `/login?error=<code>` へ **302** (`denied` / `invalid_state` / `missing_state_cookie` / `exchange_failed` / `unavailable`)。成功・失敗いずれでも oauth Cookie を削除する。

### `POST /api/auth/logout`

現在のセッションを失効させる (Redis のセッションとユーザー索引から削除し、WebSocket に失効を通知する)。冪等で、Cookie が無い・不正・既に失効済みでも 204。

| ステータス | 意味 |
|---|---|
| **204** | 失効済み、または失効すべきものが無かった。いずれもセッション Cookie (と旧リフレッシュ Cookie) を削除し、`Clear-Site-Data: "cache"` でブラウザの HTTP キャッシュも消す |
| **503** | Redis に到達できない。**セッション Cookie は残る** — ログアウトは完了していない。再試行すること |
| **403** | Origin 不一致 |

成功後、同じトークンは HTTP でも WebSocket でも 401 になる。

### `POST /api/auth/logout-all`

現在のユーザーの**全セッション** (このリクエストのセッションを含む) を失効させ、そのユーザーのすべての WebSocket を `4401` で切断する。他のユーザーには影響しない。

| ステータス | 意味 |
|---|---|
| **204** | 全セッションを失効。Cookie を削除し、`Clear-Site-Data: "cache"` を付ける |
| **401** | このリクエストのセッションが既に無効。**何も失効していない** (他端末のセッションは残っている)。SPA は「完了していない」旨を表示してログイン画面へ送り、再ログイン後に設定画面へ戻す |
| **503** | Redis に到達できない。何も失効していない可能性がある。Cookie は残る |
| **403** | Origin 不一致 |

### `GET /api/auth/session`

セッションの有効性を確認する (Redis を参照)。`Cache-Control: no-store`。

WebSocket 接続前の事前確認に使う (失敗したアップグレードはブラウザから詳細を取得できないため)。

- **200** `{"authenticated": true, "expires_at": <unix秒>}` (`expires_at` はログインから 30 日の絶対期限で、延長されない)
- **401** 未認証。**セッション Cookie は変更しない** (複数タブで、古いセッションに対する遅れた 401 が別タブで取得したばかりの新しい Cookie を消さないため。Cookie を消すのは logout / logout-all だけ)
- **503** Redis に到達できない。Cookie は変更しない

## ユーザー

| メソッド | パス | 説明 |
|---|---|---|
| `GET` | `/api/users/me` | 自分のプロフィール (`id`, `display_name`, `avatar_url`, `timezone`, `heart_rate_visibility`, `heart_rate_zones`) |
| `PATCH` | `/api/users/me` | `display_name` / `timezone` / `heart_rate_visibility` / `heart_rate_zones` を更新 |
| `GET` | `/api/users/{id}/heart-rate-profile` | 表示用プロフィール (`heart_rate_zones` を含む)。閲覧権限が無ければ **403** |

`heart_rate_visibility` は `group_default` または `private`。

`heart_rate_zones` は心拍ゾーンの名前としきい値。`null` = 既定値 (安静 / 通常 / 有酸素 / 高強度、境界 80 / 110 / 150。既定値は SPA の `lib/zones.tsx` が持つ)。

```json
{"labels": ["安静", "通常", "有酸素", "高強度"], "thresholds": [80, 110, 150]}
```

- `labels` は低い方から 4 つ (前後の空白を除いて 1〜16 文字、制御文字不可)。`thresholds` はゾーン間の境界 3 つ (BPM の整数、30〜250、狭義単調増加)。
  `labels[i]` は `thresholds[i-1] <= bpm < thresholds[i]`。不正なら **400** (小数・文字列など型の違う JSON も 422 ではなく 400)
- `PATCH` では省略 = 変更しない、`null` = 既定値に戻す。SPA は既定値と同じ内容を `null` で保存する
- グループ詳細の `members[]` にも各メンバーの `heart_rate_zones` が入る。ただし閲覧者が心拍を見られるメンバー (本人、またはこのグループで共有中かつ `private` でない) だけで、それ以外は `null`。心拍は常に**その人の設定**で色分けし、複数人を重ねるグループのグラフの帯だけは閲覧者自身の設定を使う

## 心拍データ

| メソッド | パス | 説明 |
|---|---|---|
| `GET` | `/api/users/{id}/heart-rates?period=&to=` | 生データ (期間指定) |
| `GET` | `/api/users/{id}/heart-rates/by-date?date=` | 生データ (日付指定、最大 86400 件) |
| `GET` | `/api/users/{id}/heart-rates/daily-stats?date=` | 日別統計 |
| `GET` | `/api/users/{id}/heart-rates/minute-stats?period=&to=` | 分単位集計 |
| `GET` | `/api/users/{id}/heart-rates/minute-stats/by-date?date=` | 分単位集計 (日付指定) |
| `GET` | `/api/groups/{id}/heart-rates?period=&to=` | グループメンバーの生データ (`10m` / `30m` / `1h` のみ) |
| `GET` | `/api/groups/{id}/heart-rates/minute-stats?period=&to=` | グループメンバーの分単位集計 |

`period` 系の 4 エンドポイントは任意の `to` (Unix 秒) で窓の右端を指定でき、`[to - period, to]` を返す (両端を含む)。
省略時は現在時刻 (従来どおり)。現在より未来の `to` は現在時刻に丸め、0 以下は **400**。
両端で絞るので TimescaleDB は窓に重なる chunk (圧縮済みなら該当 `user_id` のセグメント) だけを読む。

`GET /api/groups/{id}/heart-rates` は 1h を超える `period` を **400** で拒否する (長い期間は `minute-stats` を使う)。
結果は最大 50000 件で、超えた場合は**新しい側**を残して時系列順に返す。
`GET /api/users/{id}/heart-rates/by-date` は時系列順に最大 86400 件 (1 Hz で丸 1 日分)。
上限で切り詰めた場合は `X-Result-Truncated: true` ヘッダを付ける (切り詰めていなければヘッダ自体が無い)。
本文は従来どおり JSON 配列のまま。

閲覧可否はリクエストごとに DB を参照して判定する (セッションには権限情報を持たせない)。

## グループと招待

| メソッド | パス | 説明 |
|---|---|---|
| `GET` / `POST` | `/api/groups` | 一覧 / 作成 |
| `GET` / `PATCH` / `DELETE` | `/api/groups/{id}` | 取得 / 更新 / 削除 |
| `PATCH` / `DELETE` | `/api/groups/{id}/members/me` | 共有設定の変更 / 退出 |
| `GET` / `POST` | `/api/groups/{id}/invites` | 招待の一覧 / 作成 |
| `DELETE` | `/api/groups/{id}/invites/{invite_id}` | 招待の失効 |
| `GET` | `/api/invites/{token}` | 招待情報の取得 |
| `POST` | `/api/invites/{token}/accept` | 招待の受諾 |

招待トークンは SHA-256 でハッシュ化して保存される。

`GET /api/invites/{token}` は、招待が使える場合か呼び出し元が既にそのグループのアクティブメンバーである場合のみ
200 でグループ情報 (`group_id`, `group_name`, `group_display_name`, `inviter_name`, `expires_at`, `already_member`) を返す。
それ以外は受諾 (`POST .../accept`) と同じステータスでエラーを返し、グループについて何も開示しない:
無効化・期限切れ・使用回数上限は **410**、他人宛ての招待は **403**、存在しないトークンは **404**。

## Pulsoid 連携

| メソッド | パス | 説明 |
|---|---|---|
| `GET` / `PUT` / `DELETE` | `/api/users/me/pulsoid-token` | 接続状態の取得 / 手動トークン設定 / 解除 |
| `POST` | `/api/oauth/pulsoid/connect` | 接続リクエストを作成し `request_id` を返す |
| `GET` | `/api/oauth/pulsoid/connect/{request_id}` | Pulsoid の認可画面へリダイレクト |
| `GET` | `/api/oauth/pulsoid/callback` | OAuth コールバック |

`GET /api/users/me/pulsoid-token` は未接続なら **404**。

## 自前クライアントからの心拍送信 (ingest)

Pulsoid を経由しない自前のクライアント (スマホアプリ、BLE ストラップの横で動くスクリプトなど) から心拍を送るための API。
書き込みは Pulsoid と同じ共通パイプライン (`common::ingest`) を通るので、履歴・最新値・リアルタイム配信の挙動は同一。

### トークン管理 (ブラウザ / Cookie 認証)

| メソッド | パス | 説明 |
|---|---|---|
| `GET` | `/api/users/me/ingest-tokens` | 失効していないトークン一覧 (期限切れを含む) |
| `POST` | `/api/users/me/ingest-tokens` | 発行。body: `{"name": "...", "expires_in_days": 30}` (`expires_in_days` は省略 / `null` で無期限、1〜365) |
| `DELETE` | `/api/users/me/ingest-tokens/{id}` | 失効。**204**。既に失効済み・他人のものは **404** |

- 一覧の要素: `id`, `name`, `token_prefix` (`hrm_` + 8 文字、表示用), `created_at`, `last_used_at`, `expires_at` (いずれも Unix 秒、未設定は `null`)。
- 発行のレスポンスは一覧の要素に `token` (生のトークン) を加えたもの。**生の値はこのレスポンスでしか返らない**。サーバーは SHA-256 のみ保存する。
- 有効 (未失効かつ期限内) なトークンは 1 ユーザー **10 本**まで。超えると **409**。
- トークン形式: `hrm_` + base64url(32 バイトの CSPRNG) = 47 文字。

### `POST /api/ingest/heart-rates`

```http
POST /api/ingest/heart-rates
Authorization: Bearer hrm_...
Content-Type: application/json

{"samples": [{"bpm": 72, "recorded_at": 1800000000}, {"bpm": 74}]}
```

- 認証は `Authorization: Bearer hrm_...` **のみ**。Cookie は読まない。`Origin` の検証は行わない (ブラウザ以外のクライアント向けで、相乗りできる ambient な資格情報が無いため)。
- `samples` は 1〜60 件。`bpm` は 20〜250。`recorded_at` は Unix 秒で、省略時はサーバーの受信時刻。
  現在時刻より 30 秒を超えて未来、または 24 時間を超えて過去なら **400**。1 件でも不正ならバッチ全体を拒否する (部分的な保存はしない)。
- 成功時は **200** `{"accepted": N}`。全サンプルは履歴に保存される。最新値 (`latest_bpm`) とリアルタイム配信はバッチ中で最も新しいサンプルだけが対象で、
  既にそれより新しい値がキャッシュにあれば更新しない (過去データのバックフィルで現在値が巻き戻らない)。
- トークンが無い / 不正 / 失効 / 期限切れは **401** (`WWW-Authenticate: Bearer`)。本文が 16 KiB を超えると **413**。nginx のレート制限超過は **429**。
- 履歴の書き込みは `(ユーザー, recorded_at)` 単位で冪等。同じサンプルの再送では行は増えない。同じ秒への書き込みは
  **サーバーの受信時刻が新しい方が勝つ** (後から受け付けたリクエストが上書きし、先に受け付けたリクエストが遅れて DB に届いても巻き戻らない)。
  バッチ内に同じ `recorded_at` が複数あれば最後の 1 件だけが保存される。`accepted` は常に送ったサンプル数。
  5xx やネットワークエラーのときは安全に再送できる。
- `last_used_at` は 5 分に 1 回まで更新される。
- 有効なトークンは api-backend のプロセス内に 30 秒キャッシュされる (DB を引かずに通す)。失効 (`DELETE /api/users/me/ingest-tokens/{id}`) は
  受け付けたインスタンスでは即時、api-backend を複数動かしている場合の他インスタンスでは最長 30 秒で反映される。期限切れはキャッシュ中も即時に拒否する。

## WebSocket

| パス | 説明 |
|---|---|
| `/api/ws/me` | 自分の心拍 |
| `/api/ws/users/{id}` | 特定ユーザーの心拍 |
| `/api/ws/groups/{id}` | グループ全員の心拍 |

アップグレードには `Origin` ヘッダの完全一致が**必須** (メソッドに関わらず検証される)。
アップグレード時にセッションを Redis で検証する。未認証は **401**、Redis に到達できなければ **503**。

サーバーからのメッセージ:

```json
{"type": "snapshot", "data": {"<user_id>": {"user_id": "...", "bpm": 72, "recorded_at": 0, "received_at": 0} | null}}
{"type": "update",   "data": {"user_id": "...", "bpm": 72, "recorded_at": 0, "received_at": 0}}
```

close code:

| コード | 意味 |
|---|---|
| `1001` | サーバー停止中 |
| `1013` | 一時障害 (セッションストアで再確認できない状態が続いた)。バックオフして再接続すること |
| `4401` | セッション終了 (ログアウト・全端末ログアウト・30 日の期限到達)。SPA は `/api/auth/session` を確認し、401 ならログイン画面へ |
| `4403` | 閲覧権限の喪失 (公開範囲が private になった、共有が切られた、グループを抜けた / 削除された)。再接続しても戻らないため、SPA は同じパスへの再接続を止める |

他人やグループを見る接続では、権限に関わる変更 (公開範囲・グループ所属・共有設定・グループ削除) が起きた時点で閲覧権限を DB で再確認し、失われていれば `4403` で切断する。NATS イベントが失われた場合に備え、5 分ごと (`WS_REAUTH_INTERVAL_SECS`) の再確認も続ける。セッションの再確認は別に 30 秒ごと。

セッションの失効 (logout / logout-all) は Redis Pub/Sub で全 gateway インスタンスに届き、該当セッションの接続だけを `4401` で切断する。30 秒ごとにセッションも Redis で再確認し (`/api/ws/me` を含む)、通知を取りこぼしても最長 30 秒で切断する。再確認が 2 回続けて Redis 障害で失敗すると `1013` で切断する。

サーバーは 30 秒ごとに WebSocket Ping を送る。クライアントから Text / Binary / Ping / Pong のいずれも 90 秒間届かなければ切断する (ブラウザは Ping に自動で Pong を返すため、通常の接続には影響しない)。

1 ユーザーが同時に開ける WebSocket は 3 エンドポイント合計で `WS_MAX_CONNECTIONS_PER_USER` 本 (既定 10) まで。超えるとアップグレード前に `429 Too Many Requests` を返す。

## ヘルスチェック

| パス | 説明 |
|---|---|
| `/healthz` | api-backend の死活 (nginx がプロキシ) |
| `/nginx-health` | nginx 自身の死活 |

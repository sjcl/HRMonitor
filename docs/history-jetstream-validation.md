# 履歴保存 (JetStream) の検証結果

docs/architecture.md「履歴保存 (JetStream)」の設計を、実際の NATS JetStream と TimescaleDB に対して検証した記録。
ここでの数字は**単一ホストの開発環境での実測**で、本番の性能を保証するものではない。「推定」と書いたものは実測からの外挿。

## 環境

| 項目 | 値 |
|---|---|
| NATS | `nats:2.15.4-alpine` (`-js`、File storage、単一ノード) |
| DB | `timescale/timescaledb:2.29.2-pg18` (マイグレーション適用済み、他の負荷なし) |
| バイナリ | `cargo build --release` の `hrmonitor history-writer` (本番と同じコード) |
| 負荷 | `cargo run --release -p history-writer --example history_load` |

`history_load` は pulsoid-ingest の履歴経路を再現する: N ユーザー × 1 Hz の行を実物の `HistoryPublisher` (専用 NATS 接続) で本番名の
`HR_HISTORY` に publish し、別の「ライブ」接続で Core NATS の往復時間を 100ms ごとに測る (`hr.received` と同じ経路)。
各行の `(user_id, recorded_at)` は一意なので、**最後に DB の行数 = Publish に受理された行数なら欠損ゼロ**。

```bash
# 例: 100 ユーザー × 200 秒。別端末で hrmonitor history-writer を起動しておき、障害を注入する
DATABASE_URL=... NATS_URL=... LOAD_USERS=100 LOAD_SECONDS=200 \
  cargo run --release -p history-writer --example history_load
```

## 自動テスト (CI で毎回実行)

`history-writer/tests/jetstream.rs`、`tests/isolation.rs`、`tests/resilience.rs` (実 NATS + 実 DB。CI では未設定ならスキップせず失敗):

| テスト | 検証内容 |
|---|---|
| `setup_is_idempotent_concurrent_and_never_rewrites_a_stream` | Stream / Consumer の並行作成、既存設定の差分検出、自動で書き換えないこと |
| `publisher_to_writer_end_to_end` | 実 publisher → 実 writer → DB、ACK 後に WorkQueue から消えること、1 行でも数秒以内に保存 |
| `a_small_batch_is_published_after_max_delay` | 200ms での封 |
| `a_republished_batch_id_is_stored_once` | `Nats-Msg-Id` の重複排除 |
| `a_full_stream_refuses_new_messages_and_keeps_old_ones` | DiscardNew: 満杯時は新規を拒否し既存を消さない、空けば再送で保存 |
| `database_errors_are_retried_not_discarded` | DB の一時障害で破棄せず再試行 |
| `commit_without_ack_is_redelivered_and_is_a_no_op` | コミット後の ACK 喪失 → 再配信 → upsert が no-op |
| `unreadable_messages_are_dead_lettered_and_good_data_continues` | 不正 JSON → DLQ、後続は処理継続 |
| `invalid_rows_are_isolated_and_the_rest_is_stored` | `22`/`23` の行だけ DLQ、残りは保存 |
| `a_dead_letter_that_cannot_be_stored_keeps_the_original` | DLQ 失敗時は元メッセージを ACK しない |
| `several_writers_share_the_consumer_and_out_of_order_batches_converge` | 複数 writer + 逆順のバッチでも最終値が収束 |
| `rows_older_than_the_refresh_window_are_reaggregated` | 48h 窓より古い行の明示的な集約リフレッシュ (無効化すると失敗することを確認済み) |
| `live_messages_are_not_delayed_while_history_cannot_be_published` | 履歴の接続先が存在しない状態で 20,000 行を投入してもライブが遅れない |
| `rows_published_before_the_stream_exists_are_stored_once_it_does` | Stream 作成前の publish が再試行され、作成後に保存される |
| `a_panicking_consumer_is_restarted_and_nothing_is_lost` | 消費タスクが panic しても監視タスクが再起動し、抱えていたメッセージは再配信されて保存される |
| `an_unsafe_stream_is_not_used_until_it_is_fixed` | 既存 Stream が DiscardOld なら消費せず (削除もしない)、運用者が直すと自動で再開 |
| `a_stream_made_unsafe_at_runtime_stops_consumption_until_fixed` | 消費中に Stream が危険な設定に変わったら消費を止め、直れば再開 |
| `a_consumer_with_finite_max_deliver_is_not_used_until_fixed` | `max_deliver` が有限の Consumer は使わず、直れば再開 |
| `the_ingest_guard_gates_publishing_on_the_stream_configuration` | ingest のガードが Memory storage の Stream で publish を止め、作り直されると再開 |
| `messages_waiting_in_a_slow_batch_are_kept_in_progress` | 1 バッチの処理が AckWait を大きく超えても、順番待ちのメッセージが再配信されない (通知を 1 秒で止めると再配信が起きることも確認済み) |
| `a_consumer_that_does_not_drain_is_aborted_before_a_new_one_starts` | 停止要求後に DB 処理が終わらない消費タスクは `drain_timeout` で abort され、終了を待ってから新しい Consumer が起動する (新旧が同時に動かない)。未 ACK メッセージは再配信されて 1 回だけ保存される (タイムアウト時に `JoinHandle` を drop するだけの実装ではこのテストが失敗することを確認済み) |
| `measure_stored_bytes_per_row` | 容量見積もり用の実測 (下記) |

## 障害注入 (手動、`history_load` + 実バイナリ)

| # | シナリオ | 受理 / 保存 | 欠損 | ライブ経路 | 備考 |
|---|---|---|---|---|---|
| S1 | 平常時 (100 ユーザー × 90 秒) | 9,000 / 9,000 | 0 | RTT p50 0.45–0.52ms、p99 0.7–2.9ms | 保存遅延 平均 0.65 秒、85% が 1 秒以内、全件 2 秒以内 |
| S2 | DB 停止 90 秒 (`docker stop` → `start`、100 ユーザー × 200 秒) | 20,000 / 20,000 | 0 | p99 0.7–2.4ms (最大 6.1ms)。停止中も変化なし | 再配信 5 件のみ (NAK 嵐なし)。DB 起動から 15 秒で保存再開 (PG の起動 + バックオフ) |
| S3 | NATS 正常再起動 → 60 秒後に SIGKILL → 5 秒後に起動 (100 × 150 秒) | 15,000 / 15,000 | 0 | 再起動時に 1 回 256ms。SIGKILL 中の約 5 秒はライブの probe 13 件が届かず | ACK 済みメッセージはプロセス強制終了を越えて残った。再配信 1 件 |
| S4 | NATS SIGKILL 5 秒 (100 × 70 秒) | 7,000 / 7,000 | 0 | probe 12 件が届かず (Core NATS は永続化しないので従来と同じ) | |
| S5 | writer を SIGKILL、15 秒後に再起動 (100 × 90 秒) | 9,000 / 9,000 | 0 | 影響なし | 未 ACK 分は再配信 (1 件) |
| S6 | writer 2 台、片方を 40 秒目に SIGKILL (200 × 90 秒) | 18,000 / 18,000 | 0 | 影響なし | 残った 1 台が引き継いだ |
| S7 | writer 停止中に 2,000 ユーザー × 60 秒 (120,000 行) を蓄積 → writer 起動 | 120,000 / 120,000 | 0 | p99 2.2–2.5ms | 起動から約 6.7 秒で消化 (≈18,000 行/秒)。1 文平均 13.6ms / 約 460 行 |
| — | `hrmonitor all` (4 ロール) の起動と SIGTERM | — | — | — | 全ロールが起動し、Stream / Consumer を作成、SIGTERM で全ロールが正常終了 (exit 0) |
| — | Compose の `nats` サービス | — | — | — | `nats.conf` で JetStream が有効 (Max Storage 2.00 GB、`/data/jetstream`)、healthcheck が healthy |

「ライブの probe が届かない」のは NATS サーバー自体が止まっている間だけで、これは移行前から同じ (Core NATS は best-effort)。
**DB 停止や JetStream の publish 失敗がライブ経路を遅らせたケースは観測されなかった**。

## 性能

| 項目 | 実測 | 推定・前提 |
|---|---|---|
| ライブ往復 (Core NATS、履歴経路あり) | p50 ≈ 0.5ms、p99 ≈ 1–3ms (S1・S2・S7) | 移行前と同じ経路。履歴の接続が死んでいても p99 2.2ms (テストの基準値 0.86ms) |
| `enqueue` の最大所要時間 | 112µs (20,000 行を一気に投入) | ブロックしない (`try_send`) |
| 受信 → DB コミット | 平均 0.65 秒、最大 < 2 秒 (100 ユーザー) | 200ms の封 + fetch の待ち (≤1 秒) + 1 文 |
| writer の CPU / メモリ (100 ユーザー) | CPU ≈ 0.13%、RSS ≈ 12 MB | ユーザー数にほぼ比例して CPU が増える (推定) |
| publisher 側 (負荷生成器全体、100 ユーザー) | CPU ≈ 0.7%、RSS ≈ 7.5 MB | 上限は 4,096 行 + 900 行ぶんのバッファ |
| バックログの消化速度 | ≈ 18,000 行/秒 (writer 1 台、DB に他の負荷なし) | 100 ユーザー × 24 時間 = 864 万行 → **約 8 分 (推定)**。本番の DB 負荷・圧縮済みチャンクへの書き込みでは遅くなりうる |
| JetStream の 1 行あたりの容量 | 100 行/メッセージ: 120.8 B、10 行: 137.4 B、1 行: 303 B | 1 GiB ≒ 100 ユーザーで約 23 時間 (architecture.md「容量の見積もり」) |

## 検証していないこと

- **OS クラッシュ・電源断**: JetStream の fsync は `sync_interval` (既定 2 分) ごとなので、ACK 済みでも直近の未同期分は失われうる。
  プロセスの SIGKILL (S3・S4) はページキャッシュが残るので、この保証範囲の確認にはならない。
- ディスク故障・ディスク満杯時の NATS の挙動 (単一ノード、レプリカ 1)。
- 本番規模・本番 DB 負荷での消化速度と遅延 (上の数字は開発機)。
- 実際の Pulsoid トークンでの E2E (従来どおり未実施)。
- HTTP ingest (`POST /api/ingest/heart-rates`) は経路を変えていないので、追加の障害試験はしていない (既存テストのみ)。

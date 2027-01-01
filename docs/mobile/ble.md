# BLE 計測

[設計目次](README.md) · [実機試験](testing.md)

## 接続と計測

標準 Heart Rate Service（`0x180D`）の Heart Rate Measurement（`0x2A37`）通知を対象とする。独自プロトコルの機器は個別対応とする。

1. ユーザーがデバイス画面を開いて検索を開始したら、必要な権限と Bluetooth の状態を確認する。拒否・無効・未検出を区別して案内する。
2. ユーザーが選択した機器を記憶し、検索を停止する。接続してサービスを探索し、通知を購読する。
3. 最初の有効な通知を受けるまでは「データ待ち」とする。受信時点の Unix 秒を記録し、現在値表示、[OSC](osc.md)、[クラウド同期](power-management.md) に渡す。
4. 予期しない切断では現在値を無効にし、待機時間を段階的に延ばして選択済み機器に再接続する。再接続時は通知を再購読する。
5. 明示的に停止したら検索、再接続予約、購読、接続を終了する。遅れて届いた前セッションの通知を破棄する。

接続中でも通知が途絶える場合がある。最終受信からの経過時間を監視し、古い BPM を繰り返し送信しない。タイムアウト値は実機で決める。

## 通知の解釈

- 先頭フラグの bit 0 に従い BPM を符号なし 8 bit または 16 bit（リトルエンディアン）で読む。
- オプションの消費エネルギーや RR 間隔を考慮し、参照前に長さを確認する。RR 間隔の保存・表示は拡張候補。
- 不完全な通知はスキップして次を待つ。クラウドの受理範囲は送信側で検査し、BLE パケット自体の妥当性と区別する。

## OS ごとの継続処理

**Android** では画面上の開始操作から `connectedDevice` 型 Foreground Service を起動し、計測状態と停止操作を通知に出す。画面の破棄や再作成からサービスを独立させる。[Android の BLE バックグラウンド処理](https://developer.android.com/develop/connectivity/bluetooth/ble/background)

**iOS** では Core Bluetooth の `bluetooth-central` を使い、通知を契機に必要な処理を短時間で行う。長時間のタイマー実行を前提にしない。状態の保存・復元、ロック中の UDP 送出と HTTP 同期は実機で確認する。[Apple の Core Bluetooth バックグラウンド処理](https://developer.apple.com/library/archive/documentation/NetworkingInternetWeb/Conceptual/CoreBluetooth_concepts/CoreBluetoothBackgroundProcessingForIOSApps/PerformingTasksWhileYourAppIsInTheBackground.html)

画面消灯、OS によるプロセス終了、ユーザーによる強制終了は別の条件として扱う。自動復帰や連続送信の保証範囲は試験後に明示する。

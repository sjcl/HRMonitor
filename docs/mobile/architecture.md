# 構成と責務

[設計目次](README.md)

## リポジトリ構成案

```text
HRMonitor/
├── backend/                  既存 Rust サーバー
├── frontend/                 既存 React Web UI
├── android/                  Android Studio で開く Gradle プロジェクト
│   ├── app/src/
│   │   ├── main/
│   │   ├── test/
│   │   └── androidTest/
│   ├── gradle/               Wrapper と libs.versions.toml
│   └── settings.gradle.kts
├── ios/
│   ├── HRMonitor.xcodeproj/
│   ├── HRMonitor/
│   ├── HRMonitorTests/
│   └── HRMonitorUITests/
├── shared/
│   ├── fixtures/             ble, osc, api, websocket
│   ├── openapi/              API 定義を導入する場合の配置先
│   └── assets/branding/      ロゴなどの原本
├── docs/mobile/
└── .github/workflows/        ci.yml, android.yml, ios.yml
```

Android は当初 app 単一モジュール、iOS は単一アプリターゲットとテストターゲットで始める。各 OS を個別にビルド・リリースできるようにする。Gradle Wrapper、Xcode プロジェクトと共有 Scheme は追跡し、個人設定、ビルド出力、署名鍵は各プロジェクトの .gitignore で除外する。

既存の Docker ビルドはルートを参照するため、アプリ追加時に [ルートの除外設定](../../.dockerignore) からモバイルのソース・成果物を除外する。Web が参照する共有資産はビルド対象に残す。

## 技術選定

| 用途 | Android | iOS |
|---|---|---|
| 言語・UI | Kotlin、Jetpack Compose、Material 3 | Swift、SwiftUI |
| 状態管理・非同期 | ViewModel、StateFlow、Coroutines | Observation、Swift Concurrency |
| グラフ | Vico | Swift Charts |
| BLE | BluetoothGatt | Core Bluetooth |
| 計測の継続 | connectedDevice Foreground Service | bluetooth-central バックグラウンドモード |
| HTTP・WebSocket | OkHttp、必要に応じて Retrofit | URLSession |
| UDP・ネットワーク監視 | DatagramSocket、ConnectivityManager | Network.framework、NWPathMonitor |
| キュー・設定 | Room、DataStore | SwiftData または GRDB、UserDefaults |
| 秘密情報 | Android Keystore の鍵で暗号化して保存 | Keychain |

## データの流れ

```mermaid
flowchart TD
    BLE[BLE 通知] --> M[Monitoring]
    M --> UI[ホーム]
    M --> OSC[OSC Sender]
    OSC --> V[VRChat]
    M --> Q[永続送信キュー]
    Q --> H[HRMonitor ingest]
    N[通信状態と設定] --> P[省電力ポリシー]
    P --> OSC
    P --> Q
    R[REST / WebSocket] --> D[Repository]
    D --> F[履歴・グループ画面]
```

- **App / Navigation** が依存関係の組み立てと画面遷移を担当する。
- **Feature / Features** は Home、Devices、History、Groups、Profile、Settings、OSC、Login に分ける。画面ごとに表示状態、操作、部品をまとめる。
- **Monitoring** が計測セッションを所有する。開始・停止を一元化し、画面再生成で二重に購読しない。UI は状態を購読し、再表示時に最新状態を取得する。
- **Core** に BLE、OSC、通信、認証、DB、設定、省電力判定、共通 UI を置く。OSC は最新値を直接送り、同期キューの処理完了を待たない。
- **Data / Repositories** が閲覧用の REST 取得、WebSocket 更新、キャッシュを統合する。閲覧画面を閉じても計測は継続する。

共通化するのは仕様、テストデータ、ブランド資産。OpenAPI を導入する場合は定義の生成元を一つに決め、両言語の API 型を生成する。初期構成に KMP や Rust の共通ランタイムは含めない。重複実装の保守負担が大きくなった段階で Rust crate と UniFFI の導入を再評価する。

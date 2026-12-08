# Tsumami Studio ドキュメント

P2Pで動作する、録音・録画機能付きのWeb会議アプリケーション「Tsumami Studio」の仕様・設計・残課題をまとめます.

| ドキュメント | 内容 |
|---|---|
| [01-requirements.md](01-requirements.md) | 要件(機能・非機能・対象プラットフォーム) |
| [02-architecture.md](02-architecture.md) | 全体アーキテクチャとリポジトリ構成 |
| [03-media-engine.md](03-media-engine.md) | 音声・映像パイプライン(チャネル、ミキサー、バス) |
| [04-network.md](04-network.md) | P2P通信、シグナリング、ID、友達リスト、補助サーバー |
| [05-recording.md](05-recording.md) | 分離録音・録画と、データの送受信 |
| [06-broadcast.md](06-broadcast.md) | WHIP / RTMP配信 |
| [07-platforms.md](07-platforms.md) | プラットフォーム別の対応範囲 |
| [08-decisions.md](08-decisions.md) | 決定事項 |
| [09-video-display.md](09-video-display.md) | 映像の表示(wgpu と WebView の重ね方) |
| [10-development.md](10-development.md) | 開発環境・ビルド・動作確認 |
| [11-server.md](11-server.md) | 補助サーバー(TURN・配信の受け取りと視聴・API・Webhook) |
| [12-remaining.md](12-remaining.md) | 残課題 |

## 用語

| 用語 | 意味 |
|---|---|
| 参加者 (Peer) | 会議に参加している1台のアプリ |
| ソース (Source) | 音声・映像の入力元. マイク、カメラ、画面、SE/BGMプレイヤーなど |
| チャネル (Channel) | ソース1つ分の音声または映像の流れ. 参加者ごとに複数持てる |
| バス (Bus) | 複数のチャネルを混ぜた出力. モニター用、配信用、録音用がある |
| モニター (Monitor) | 自分が聞く・見るためのミックス |
| 配信ミックス (Program) | WHIP / RTMPで外部に送るミックス |
| 分離録音 (Isolated Recording) | 各参加者が自分のチャネルを、ネットワークを通す前の高品質な状態で個別に記録すること |

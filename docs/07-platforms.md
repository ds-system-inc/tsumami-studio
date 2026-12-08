# 07. プラットフォーム別の対応範囲

## 対応表

| 機能 | macOS | Windows | Linux | iOS / iPadOS | Android |
|---|:-:|:-:|:-:|:-:|:-:|
| 通話(音声) | ○ | ○ | ○ | ○ | ○ |
| 通話(カメラ) | ○ | ○ | ○ | ○ | ○ |
| 複数の音声入力デバイス | ○ | ○ | ○ | △ ¹ | △ ¹ |
| 画面全体の配信 | ○ | ○ | ○ ² | △ ³ | △ ⁴ |
| ウィンドウ・範囲指定の配信 | ○ | ○ | △ ² | × | × |
| SE・BGM | ○ | ○ | ○ | ○ | ○ |
| チャネルごとのエフェクト | ○ | ○ | ○ | △ ⁵ | △ ⁵ |
| 分離録音・録画 | ○ | ○ | ○ | ○ | ○ |
| WHIP / RTMP配信 | ○ | ○ | ○ | △ ⁵ | △ ⁵ |

- ¹ モバイルでは同時に使える入力が基本的に1つ(USBオーディオインターフェースの複数チャネルは可能な場合あり)
- ² Wayland では xdg-desktop-portal(PipeWire)を使い、選択は OS のダイアログで行う. 範囲指定はキャプチャ後に切り抜く. X11 では一定間隔で撮る([03-media-engine.md](03-media-engine.md) の「画面の取り込み」)
- ³ iOS は ReplayKit の Broadcast Upload Extension が必要. 別プロセスになるため実装が重い
- ⁴ Android は MediaProjection. 画面全体のみ
- ⁵ 処理の重さ・バッテリーを見て、機能を絞る可能性あり

## OS ごとの主な API

| 機能 | macOS / iOS | Windows | Linux | Android |
|---|---|---|---|---|
| 音声入出力 | Core Audio | WASAPI | ALSA / PipeWire / PulseAudio | AAudio / Oboe |
| カメラ | AVFoundation | Media Foundation | V4L2 / PipeWire | Camera2 |
| 画面キャプチャ | ScreenCaptureKit | Windows Graphics Capture | PipeWire portal / X11(xcap) | MediaProjection |
| HWエンコード | VideoToolbox | Media Foundation / NVENC / QSV / AMF | VA-API / NVENC | MediaCodec |
| 秘密鍵の保存 | Keychain | Credential Manager | Secret Service(なければファイル) | Keystore |

秘密鍵の保存の仕組みは [04-network.md](04-network.md) の「秘密鍵の保存」.

## 配布する FFmpeg

起動時に FFmpeg が見つからなければ、署名付きのマニフェストに従って自動でダウンロードする(D12. 仕組みの図は [08-decisions.md](08-decisions.md)).
配布物は `tools/deps/build-ffmpeg.sh` で、プラットフォームごとに作る.

| プラットフォーム(`platform()`) | ビルドする場所 | TLS(RTMPS) | 実行ファイル |
|---|---|---|---|
| `macos-x86_64` / `macos-aarch64` | macOS(どちらの CPU の Mac でも両方作れる. macOS 11 以降向け) | Secure Transport | `ffmpeg` |
| `linux-x86_64` / `linux-aarch64` | その CPU の Linux(古い glibc でも動くよう Ubuntu 22.04 など) | GnuTLS(動的リンク. なければ RTMPS なし) | `ffmpeg` |
| `windows-x86_64` | Linux から mingw-w64 で | SChannel | `ffmpeg.exe` |

- Linux はシステムの FFmpeg(PATH)があればそれを使い、ダウンロードしない
- macOS: ダウンロードしたファイルはアプリが書くので検疫(quarantine)の属性が付かず、別プロセスとして起動できる. 公開するときは配布物にも署名・公証をするのが望ましい

## WebView について

Tauri は OS 標準の WebView を使います(macOS/iOS: WKWebView、Windows: WebView2、Linux: WebKitGTK、Android: System WebView).
WebView ごとに WebRTC・画面キャプチャの対応がばらばらなため、音声・映像は WebView に任せず Rust 側で扱います(D1).
UI 自体は Scalactive で書いた普通の HTML / CSS なので、どの WebView でも同じように動く想定です.

- CSP を設定する(`tauri.conf.json`. スクリプトはアプリに埋め込んだものだけ、通信は Tauri の IPC だけ). 開発サーバーを使うとき(`devCsp`)は設定しない
- WebView に許す Tauri の機能はイベントの受け取りだけ(`capabilities/default.json` の `core:event:default`). ダイアログなどは Rust 側から出す
- UI から渡されたパスは、収録のフォルダの中だけ扱う(フォルダを開く・書き出す・送る)
- データフォルダは起動時に本人だけが読める権限(0700)にする. 秘密鍵をファイルに保存するときは、作るときから 0600

# 08. 決定事項

技術的な決定と、その理由・今後の制約をまとめます. 新しく相談して決めたことは、ここに追加します.

**前提**: App Store / Google Play での配布の優先度はとても低い. ストアの審査に合わせるための制約は、原則として考えない.

| ID | 項目 | 決定 |
|---|---|---|
| D1 | 音声・映像の処理場所 | WebView ではなく Rust で処理する |
| D2 | メディア・WebRTC ライブラリ | 純 Rust 中心(str0m + cpal + Opus) |
| D3 | 映像の表示 | wgpu でネイティブに描き、WebView と重ねる([09-video-display.md](09-video-display.md)) |
| D4 | 参加人数・トポロジー | フルメッシュ、最大6人程度 |
| D5 | 外部サーバーへの依存 | TURN は利用者が設定. 参加者がホストとしてサーバー役を担える |
| D6 | エフェクト | 内蔵エフェクトから作る |
| D7 | エコーキャンセル | ヘッドホン前提. AEC はチャネルごとに on/off、初期値 off |
| D8 | プレゼンス | サーバーのメモリ上だけで扱い、友達関係は保存しない |
| D9 | コーデックとライセンス | 下記. FFmpeg は LGPL、GPL のエンコーダーは同梱しない |
| D10 | 高頻度に更新する表示 | canvas に直接描く. Tauri の Scala.js ファサードはこのリポジトリで持つ |
| D11 | モバイル版 | デスクトップ版の後に、機能を絞って対応する |
| D12 | 依存ライブラリ | デスクトップ版は FFmpeg・OpenH264 などを自動ダウンロードする. FFmpeg は LGPL の最小構成を自分でビルドして配布する |
| D13 | 実装で選んだライブラリ・方式 | 下記 |
| D14 | 補助サーバーの配信・TURN | 独自の API + 標準の WHEP / LL-HLS. 映像は内蔵の OpenH264、音声は FFmpeg. 低遅延を優先. 録るのは受けた配信だけ |

---

## D1. 音声・映像は Rust で処理する

キャプチャから送信・録音・配信まで Rust のメディアエンジンで行い、UI は操作と表示だけを担当する.

**理由**

- Linux の WebKitGTK は WebRTC が無効なビルドが多い
- WKWebView・WebKitGTK では画面キャプチャ(`getDisplayMedia`)が使えないか、制限が大きい. 範囲指定もできない
- チャネルごとのエフェクト・複数バスのミックス・分離録音・RTMP 配信を、ブラウザの仕組みで低遅延に作るのは難しい
- ブラウザの WebRTC はジッターバッファや音声処理を細かく調整できない

## D2. 純 Rust 中心のメディア・WebRTC

| 用途 | ライブラリ |
|---|---|
| WebRTC(P2P・WHIP) | `str0m`(sans-IO) |
| 音声の入出力 | `cpal` |
| 音声コーデック | Opus |
| エコーキャンセル・ノイズ抑制 | 内蔵(D6, D7) |
| 映像のエンコード・デコード | OpenH264(D9) |
| 録画の多重化・RTMP | FFmpeg(D12) |

**理由**: 低遅延とチャネル単位の制御がこのアプリの中心なので、制御しやすさを優先する.

**制約**: ジッターバッファ・帯域推定は自前で作る. 品質で困った場合に libwebrtc へ切り替えられるよう、WebRTC 周りは `transport` crate に閉じ込める.

## D3. 映像はネイティブに描いて WebView と重ねる

映像は Rust 側でデコードし、wgpu で描いた面と WebView を OS ごとの方法で重ねる. UI は映像を置く場所の矩形を Rust に送るだけ.
方式の詳細と、OS ごとの注意点は [09-video-display.md](09-video-display.md).

| OS | 方式 |
|---|---|
| macOS | 映像タイルごとの子ビューを、透明な WebView の下に置く |
| Linux (Wayland) | 映像タイルごとのサブサーフェスを、GTK のウィンドウの下に置く |
| Linux (X11) | 映像タイルごとの子ウィンドウを、GTK のウィンドウの上に置く(映像の上に UI は重ならない) |
| Windows | 映像タイルごとの DirectComposition のビジュアルを、透明な WebView2 の下に置く |

**制約**: Tauri のまま(raw window handle を使って)実現する. Windows でスクロール中のずれが問題になった場合は、WebView2 自体を DirectComposition で扱う構成(`CompositionController`)に進む(Tauri をやめて wry + winit で自前のホストを書く必要がある). UI(Scalactive)と Rust コアはどの場合も共通.

## D4. フルメッシュ、最大6人程度

参加者全員が直接つながる. 上りの帯域が「チャネル数 × 相手の人数」で増えるため、受信側が表示サイズを伝え、送信側が解像度を下げる. 中継役(SFU)は作らない.

## D5. 外部サーバーに依存しない

- TURN は公式には用意せず、利用者がアプリの設定で指定できる. ホストは会議の参加者に TURN の設定を配れる
- ランデブー(シグナリング・STUN 応答)の機能は `crates/rendezvous` にまとめ、補助サーバーとアプリの両方に組み込む. 参加者の1人がポートを開放し、IP・ポートを伝えればサーバー役(ホスト)になれる
- 公式の補助サーバーは「あると便利」な位置づけ

**理由**: 外部サーバーの運用・帯域コストと、サーバーへの依存を避けるため.

## D6. 内蔵エフェクトから作る

ゲイン、ノイズゲート、EQ、コンプレッサー、リミッター、リバーブなどを Rust で作る. 外部プラグイン(CLAP など)のホストは将来の拡張. 低遅延のため、先読みの大きいエフェクトは避ける.

## D7. ヘッドホン前提

収録用途なのでヘッドホンでの利用を前提にする. スピーカー用に、モニター出力を参照信号とする AEC をチャネルごとに用意するが、初期値は off.

## D8. プレゼンスはメモリ上だけ

サーバーは接続中の公開鍵をメモリ上にだけ持つ. 友達関係はサーバーに保存せず、通知先はクライアントが接続時に送る「通知してよい相手の ID 一覧」で決める.

## D9. コーデックとライセンス

| 用途 | コーデック |
|---|---|
| 通話の音声 | Opus |
| 通話の映像 | H.264(OpenH264). 将来 VP8 / AV1 を追加できる作りにする |
| RTMP | H.264 + AAC(FFmpeg) |
| 録画 | H.264(MKV) |

- FFmpeg は LGPL のビルドを使い、GPL の x264 / x265 は同梱しない. アプリは MIT のまま
- OpenH264 は Cisco が配布するバイナリを利用者の端末に直接ダウンロードした場合だけ、H.264 の特許料を Cisco が負担する(D12)

## D10. 高頻度の表示は canvas

レベルメーターなど毎秒何十回も更新する表示は、Scalactive のリアクティブな仕組みを通さず `<canvas>` に直接描く. Rust からの値は Tauri の `Channel` でまとめて送る.
Tauri の JS API(`invoke`・`Channel`・イベント)の Scala.js ファサードはこのリポジトリ(`app/frontend`)で持つ.

## D11. モバイル版は後から

デスクトップ版の後に、通話(マイク1本 + カメラ)・SE/BGM・モニター調整・分離録音/送信に絞って対応する. 画面配信は Android(画面全体)から.

## D12. 依存ライブラリの自動ダウンロード

デスクトップ版は FFmpeg・OpenH264 などを自動ダウンロードする(FFmpeg は起動時に見つからなければ、裏でダウンロードする).

- 版・URL・SHA-256 を書いたマニフェストに、アプリに埋め込んだ公開鍵で署名する. 一致しないファイルは使わない
- 依存がなくても、依存のいらない機能(Opus の通話など)は使える
- 置き場所はアプリ専用のデータフォルダ. Linux ではシステムの FFmpeg を優先できる
- macOS で他の開発者が署名したライブラリを読み込むには `com.apple.security.cs.disable-library-validation` が必要
- モバイル版は同梱する(ストアはダウンロードしたネイティブコードの実行を認めない)

### FFmpeg の配布(補足)

FFmpeg は信頼できる配布元の静的ビルドを再配布するのではなく、**LGPL の最小構成を自分でビルドして配布する**(`tools/deps/build-ffmpeg.sh`).

- 理由: 広く使われている静的ビルドは GPL(x264 入り)が多く、macOS の LGPL ビルドを継続して出している配布元がない. 自分でビルドすれば、5 つのプラットフォームで同じ構成・同じ版にでき、
  ライセンスの条件(ソースの提供)も自分で満たせる. アプリが使う部品だけなので小さい(macOS で約 5.6MB)
- 構成: `--disable-everything` から、録画の多重化(H.264 → MKV)、位置そろえ(H.264 の復号・`setpts`・`fps`・`tpad`・`scale`、Y4M、`setts`)、RTMP(AAC・FLV・RTMP/RTMPS)に要るものだけを有効にする.
  外部のライブラリは使わない(TLS は macOS が Secure Transport、Windows が SChannel、Linux が GnuTLS の動的リンク). ビルドの最後に `CONFIG_GPL`・`CONFIG_NONFREE` が 0 であることを確かめる
- H.264 の符号化: LGPL の FFmpeg には H.264 の符号化器がない. 録画と RTMP は前からアプリの OpenH264 で符号化したものを `-c:v copy` で渡しているので足りる.
  位置そろえの書き出しは libx264 で符号化し直していたので、FFmpeg で復号・フィルターした I420 をアプリが受け取って OpenH264 で符号化し、別の FFmpeg で MKV に包む方式にした([05-recording.md](05-recording.md))
- ライセンスの扱い: FFmpeg は別プロセスとして起動するだけなので、アプリは MIT のまま. 配布物と同じ場所に、LGPL 2.1 の全文(`LICENSE.txt`)、ソースの場所と構成(`README.txt`)、
  変更していないソースの tar(`ffmpeg-<版>.tar.xz`)を置く. `LICENSE.txt`・`README.txt` はマニフェストに入れ、FFmpeg と一緒に `deps/ffmpeg/` に置く
- OpenH264 は今はソースから組み込んでいる(Cisco のバイナリのダウンロードは残課題)

### マニフェストと署名

```mermaid
flowchart LR
  subgraph DEV["配布する人(手元)"]
    B["build-ffmpeg.sh<br/>(OS・CPU ごと)"] --> D["dist/<br/>ffmpeg-版-プラットフォーム[.exe]<br/>ffmpeg-版-LICENSE.txt / README.txt"]
    D --> M["make-manifest.sh<br/>(tsumami-deps manifest)"]
    KEY["署名用の秘密鍵<br/>(リポジトリの外)"] --> M
    M --> MAN["deps-manifest.json<br/>deps-manifest.json.sig"]
  end
  MAN & D -- "アップロード" --> REL["GitHub Releases など<br/>(TSUMAMI_DEPS_URL)"]
  subgraph APP["アプリ(起動時)"]
    CHK{"FFmpeg がある?"} -- "ない" --> GET["マニフェストと署名を取得"]
    GET --> VER["埋め込んだ公開鍵で<br/>署名を確かめる"]
    VER --> DL["自分のプラットフォームの分と<br/>any の分をダウンロード"]
    DL --> SHA["SHA-256 を確かめて<br/>deps/ffmpeg/ に置く"]
  end
  REL --> GET
```

- マニフェスト(`deps-manifest.json`)は `entries` の配列. 各項目は `name`(`ffmpeg`)・`version`・`platform`(`macos-x86_64` など. どの OS にも置くものは `any`)・
  `url`(`://` がなければマニフェストの場所からの相対)・`sha256`・`file`(`deps/<name>/` の下の名前). 署名(`deps-manifest.json.sig`)はマニフェストのバイト列への Ed25519 署名の base64
- `name`・`file` に `/`・`\`・先頭の `.` があるマニフェストは、署名が正しくても受け付けない
- 公開鍵は `crates/deps/src/lib.rs` の `PUBLIC_KEY` に埋め込む. 秘密鍵はリポジトリに入れない(作り方・置き場所は [10-development.md](10-development.md)). 開発ビルドだけ `TSUMAMI_DEPS_PUBKEY` で開発用の鍵に替えられる
- 置き場所の既定は `https://github.com/ds-system-inc/tsumami-studio/releases/download/deps/`. ビルド時か実行時の `TSUMAMI_DEPS_URL` で変えられる
- 探す順番は `TSUMAMI_FFMPEG` → データフォルダの `deps/ffmpeg/` → Homebrew の場所 → PATH. どれもなければ起動時に裏でダウンロードする(できなければ警告を出し、録画は生の H.264、RTMP は使えない)

## D13. 実装で選んだライブラリ・方式

実装で選んだもの. 変えるときはここを直す.

| 用途 | 選んだもの | 理由・注意 |
|---|---|---|
| トラック | 最初の接続で音声 8・映像 4 の枠と DataChannel(制御用・ファイル用)をまとめて用意 | チャネルを足すたびに SDP を交渉し直さないため. どのチャネルをどの枠で送るかは `PeerMsg::Channels` で知らせる(マイクのデバイス名は相手に送らない) |
| オファーを出す側 | ユーザー ID が小さい方 | 両方が同時にオファーを出すのを防ぐ |
| なりすまし対策 | DTLS のフィンガープリントに自分の鍵で署名し、相手が公開鍵で確かめる | ランデブーが接続情報を書き換えても割り込めない |
| 音声の処理 | 10ms ごとのエンジンのスレッド. 入出力のずれはリングバッファの量で吸収 | Opus は 10ms のフレーム、インバンド FEC あり |
| ノイズ抑制 | `nnnoiseless`(RNNoise の純 Rust 実装) | 48kHz・480 サンプル単位でエンジンと合う |
| 画面の取り込み | OS のストリーミング API(macOS: `objc2-screen-capture-kit`、Windows: `windows` の Windows.Graphics.Capture、Linux: `ashpd` + `pipewire`). 使えない環境は `xcap`(一定間隔. 画面 15fps). 画面・ウィンドウの一覧は `xcap` | 仕組みは [03-media-engine.md](03-media-engine.md) の「画面の取り込み」. `scap` は `cpal` の版が衝突した |
| カメラ | `nokhwa` | |
| 音声ファイルの読み込み | `symphonia`(WAV・FLAC・MP3・Ogg・AAC) | |
| 録画の多重化 | 自前で H.264 にし、FFmpeg(別プロセス)で MKV に包む. FFmpeg がなければ生の H.264 | 受け取った時刻をタイムスタンプにする |
| RTMP | 自前の H.264 を FFmpeg の標準入力、音声の PCM をローカルの TCP で渡し、FFmpeg が AAC + FLV にする | |
| 秘密鍵の保存 | OS のキーチェーン(`keyring` クレート. Linux の Secret Service は `dbus` で、tao がもともと使っている). 使えなければデータフォルダのファイル | 開発ビルドの既定はファイル([04-network.md](04-network.md)) |
| 秘密鍵のエクスポート | Argon2id + XChaCha20-Poly1305 の JSON(`.tsmkey`) | 形式は [04-network.md](04-network.md) |
| 位置そろえの映像 | FFmpeg で復号・フィルターした I420 を OpenH264 で符号化し、FFmpeg で MKV に包む | 配布する FFmpeg(LGPL)に H.264 の符号化器がないため(D12) |
| TURN | 自前の最小限のクライアント(`crates/transport/src/turn.rs`). Allocate・CreatePermission・Refresh と Send / Data indication、長期認証. サーバーとの間は UDP・TCP・TLS | str0m は TURN クライアントを持たない. ChannelBind は使わない. メッセージと認証の計算は補助サーバーの TURN サーバーと共有する(`crates/turn`) |
| ホストの確認 | 招待リンクにホストの公開鍵を入れ、接続時に参加者の乱数とランデブーの nonce にホストが署名する | IP を書き換えられても偽のホストにつながらない |
| ポート開放 | 自前の PCP・NAT-PMP・UPnP IGD(`crates/transport/src/portmap.rs`) | 依存を増やさないため. ゲートウェイは OS の経路表(`route`・`/proc/net/route`)から読む |
| URL スキーム | `tauri-plugin-deep-link`(`tsumami://`) | macOS はバンドルした app でだけ登録される. Windows・Linux は起動時に登録する |

## D14. 補助サーバーの配信・TURN

補助サーバー(`tsumami-server`)に、TURN と、配信の受け取り・複数解像度への変換・視聴・録画・API を足す. LAN と公開 IP の VPS での試験に使い、
将来は外部のサービス(別のプロジェクトの配信サービスなど)からも使える配信サーバーにする. 仕組みは [11-server.md](11-server.md).

| 項目 | 決定 |
|---|---|
| 形 | 1 つのプロセス. 機能ごとに設定(TOML + 環境変数)で有効・無効を切り替える. HTTP のもの(ランデブー・API・WHIP・WHEP・LL-HLS・視聴ページ)は 1 つのポートに相乗りする |
| API | 独自の REST API(管理トークン)と Webhook(HMAC-SHA256 の署名. 配信・視聴の許可・拒否・期限). 視聴は期限付きの視聴トークン |
| 受け取り | WHIP と RTMP. ストリームキーで認証 |
| 視聴 | 標準の WHEP(WebRTC. str0m)を主にし、LL-HLS(fMP4. 自前で組み立てる)を予備にする. 視聴ページはサーバーが配る(LL-HLS は Safari ではそのまま、ほかは hls.js) |
| 映像の変換 | 受けた H.264 をそのまま一番上の画質にし(変換しないので遅れない)、下の画質はサーバー内の OpenH264 で作る |
| 音声 | WebRTC は Opus のまま. LL-HLS の AAC は FFmpeg(アプリの配布物と同じ LGPL のもの)を別プロセスで使う. RTMP で受けた AAC は Rust で復号して Opus にする |
| 遅延 | 低遅延を最優先. 目標は取り込みから視聴まで WebRTC で 0.5 秒以下、LL-HLS で 2〜3 秒 |
| 録画 | 受けた配信だけを録る. 通話(P2P)の中身はこれまでどおりサーバーに見せない. 形式は fMP4(LL-HLS と組み立てを共有. 映像・音声とも受けたまま) |
| TURN | 自前(`crates/turn`). UDP・TCP・TLS、長期認証と REST の期限付き認証(coturn の `use-auth-secret` と同じ)、上限. アプリの TURN クライアントとメッセージを共有する |

**理由**

- 既製の配信サーバー(OvenMediaEngine など)は C++ で、設定と運用が別になる. アプリと同じ Rust・str0m・OpenH264 で書けば、アプリの WHIP の送り手と同じ部品で試せ、1 つのバイナリで配れる
- API を独自にすると、外部のサービスの許可の仕組み(Webhook)と視聴トークンを自由に決められる. 視聴は標準(WHEP・LL-HLS)にして、ブラウザと既製のプレイヤーで見られるようにする
- 変換しない経路を一番上の画質にすれば、変換の遅れと画質の劣化がない. 下の画質だけを作るので CPU も少なくて済む
- AAC の符号化器は純 Rust のよいものがないので、FFmpeg を使う(D12 の LGPL の配布物には AAC の符号化器がある)
- AAC の復号は純 Rust(symphonia. アプリの効果音の再生と同じ)でできるので、RTMP の AAC → Opus に FFmpeg は使わない(別プロセスの起動の遅れがなく、フレームごとの時刻が分かる)
- LL-HLS は音声を映像と同じ fMP4 に入れる(音声を別のレンディションにしない). 部分セグメントごとの要求とブロッキングの更新が 1 本で済み、hls.js・Safari とも対応している
- 録画は fMP4 だけにする(MKV にしない). LL-HLS の組み立てをそのまま使え、FFmpeg が要らず、Opus もそのまま入る. 書き足していくので、途中で落ちても書けたところまで読める
- Safari(AVFoundation)は HTTP/2 でないと LL-HLS を低遅延で再生しない(普通の HLS として約 7 秒遅れる). サーバーは HTTPS で HTTP/2 を話し、視聴ページは HTTP のときは Safari でも hls.js を使う

**制約**: D5(公式の TURN を用意しない)は変えない. TURN は補助サーバーを立てた人が使うもので、アプリの既定にはしない.

## D15. サイマルキャストは必要なときだけ層を足す

映像の符号化はチャネルに 1 つを基本にし、受け手の「欲しい量」(回線の配分と表示の大きさ)が大きく違うときだけ、小さい符号化(層)を足す(1 チャネル 3 層まで).
受け手ごとの接続(str0m の `Rtc`)で、層を 1 つ選んで同じトラックに書く. 仕組みは [03-media-engine.md](03-media-engine.md) の「サイマルキャスト」.

**理由**

- 相手ごとに符号化すると負荷が人数倍になる. 全員の最小に合わせる(1 つ)と、回線の細い相手が 1 人いると全員の画質が下がる. 層の数を受け手の違いの数だけにすれば、ふつうの会議(全員が同じくらい)では負荷が増えない
- OpenH264 は 1 つの符号化で複数の画質を作れない(空間方向の SVC を受け手ごとに切り出す仕組みもない)ので、層ごとに別の符号化器を使う
- フルメッシュでは相手ごとに接続が別なので、SFU 向けのサイマルキャスト(`rid`・複数の SSRC)は要らない. 同じトラックに書けば、受け手は何も変えずに途中で解像度が変わるだけになる

## D16. ホストモードの待合室

ホストモードのランデブーは、認証できた参加者をすぐルームに入れず、ホストが承認してから入れる(既定で使い、友達は自動で入れる).
承認の前は、ほかの参加者の情報も接続情報(IP を含む SDP)も渡さない. 仕組みは [04-network.md](04-network.md) の「待合室(参加の承認)」.

**理由**: 招待リンクはチャットなどで広まりうる. リンクを知っているだけの知らない人が、ホストの気づかないうちに会議に入り、参加者の IP を知るのを防ぐ.
承認はランデブーが行う(ホストのアプリの中で動くので、ホストの判断をそのまま使える). 補助サーバーのルームには決まったホストがいないので、今は入れない.

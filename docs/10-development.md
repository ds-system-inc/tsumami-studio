# 10. 開発環境・ビルド・動作確認

## 必要なもの

| 用途 | ツール |
|---|---|
| Rust | rustup(Rust 1.90 以降). Windows は MSVC のツールチェーン |
| C/C++ のビルド | macOS: Xcode Command Line Tools、Windows: Visual Studio Build Tools(C++)、Linux: build-essential |
| CMake | libopus のビルドに使う |
| フロントエンド | sbt 1.12、JDK、Node.js 24 |
| Linux のライブラリ | [Tauri 2 の前提条件](https://v2.tauri.app/start/prerequisites/)(`libwebkit2gtk-4.1-dev` など)、`libasound2-dev`・`cmake`・`nasm`・`libclang-dev`・`libv4l-dev`・`libpipewire-0.3-dev`・`libgbm-dev`(`tools/vm/setup-linux.sh` にまとめてある) |
| Windows | CMake・NASM(`tools/vm/setup-windows.ps1` が winget で入れる). openh264-sys2 は修正版(`vendor/openh264-sys2`. 理由は `vendor/README.md`)を使う(asm 付きで Windows でもビルドできる) |
| 録画・RTMP | FFmpeg(PATH か `TSUMAMI_FFMPEG`. なければ起動時に自動でダウンロードする. 下の「依存の配布物」) |

## リポジトリ構成

```
tsumami-studio/
├── Cargo.toml          # Rust ワークスペース
├── crates/
│   ├── protocol/       # メッセージの定義(アプリ・ランデブー・参加者同士)
│   ├── identity/       # 鍵ペア・ユーザー ID・署名
│   ├── rendezvous/     # シグナリング・STUN 応答(補助サーバーとホストモードで共有)
│   ├── engine/         # 音声・映像のキャプチャ・ミキサー・エンコード・録音
│   ├── renderer/       # wgpu による映像の描画・合成
│   ├── transport/      # P2P(WebRTC / str0m)とランデブーへの接続
│   ├── broadcast/      # WHIP / RTMP 配信
│   ├── turn/           # STUN・TURN のメッセージと TURN サーバー
│   └── deps/           # FFmpeg などの検出・自動ダウンロード
├── app/
│   ├── src-tauri/      # デスクトップアプリ(Tauri)
│   └── frontend/       # UI(Scalactive / Scala.js, sbt + Vite)
├── server/             # 補助サーバー([11-server.md](11-server.md))
├── vendor/             # 修正して取り込んだクレート(`[patch.crates-io]`)
├── tools/              # 開発用のスクリプト(VM、依存の配布物 tools/deps など)
└── docs/
```

## ビルドと起動

フロントエンドを先にビルドします(アプリは `app/frontend/dist` を埋め込みます).

```bash
cd app/frontend && npm install && npm run build
```

```bash
cargo run -p tsumami-studio
```

UI を書き換えながら確認するときは、Vite の開発サーバーを起動し、埋め込みをやめてアプリを起動します.

```bash
cd app/frontend && npm run dev
```

```bash
cargo run -p tsumami-studio --no-default-features
```

macOS でカメラ・マイクを使うときは、`tools/mac-dev-app.sh` で起動します(ビルドを `target/debug/Tsumami Studio Dev.app` に包んで起動する. ログは `target/debug/tsumami-dev.log`).
macOS はカメラ・マイクの許可を起動したアプリに求めるので、`cargo run` だとターミナルなど起動元のアプリが許可の対象になり、
起動元に `NSCameraUsageDescription` がなければ確認なしに断られます(「カメラの利用が許可されていません」). カメラ・マイクの説明は `app/src-tauri/Info.plist`(配布する .app にも入る).
画面・ほかのアプリのウィンドウの取り込みには「画面収録」の許可が要ります. 許可がないと、macOS はほかのアプリのウィンドウを一覧に出しません.
「映像チャネルを追加」のウィンドウを開いたときに許可を求め(初回だけ)、許可がなければ案内を出します. 許可した後はアプリを起動し直します.
署名の条件はバンドル ID(`dev.tsumami.studio.dev`)だけにしてあり、ビルドし直しても許可が残ります.
`TSUMAMI_` で始まる環境変数はアプリに渡します.

```bash
tools/mac-dev-app.sh
```

開発用のビルド(デバッグビルド)だけ、中央の「映像」に「テスト映像」、音声チャネルの追加のウィンドウに「テスト音」のボタンを出します(本番のビルドでは出さない. `app_info` の `dev`). 自動操作(`TSUMAMI_AUTO`)の `test-video`・`tone` はどちらのビルドでも使えます.

同じ PC で 2 つ起動して試すときは、データフォルダを分けます(ID が別になる).

```bash
TSUMAMI_DATA_DIR=/tmp/tsumami-a cargo run -p tsumami-studio
```

補助サーバー:

```bash
cargo run -p tsumami-server -- --listen 0.0.0.0:7700 --stun 0.0.0.0:3478
cargo run -p tsumami-server -- --config server.toml   # TURN・API・配信など(設定は 11-server.md)
cargo run -p tsumami-server -- --config server.toml --check   # 設定を確かめ、自己診断を出す
```

補助サーバーは `crates/engine` のデバイスの部分(feature `devices`: cpal・カメラ・画面の取り込み)を使わないので、Linux でサーバーだけをビルドするときは ALSA・PipeWire などの開発パッケージが要らない(Opus・OpenH264 を作る C/C++ のコンパイラなどは要る).
引き込まないことは `cargo tree -p tsumami-server -e normal --target x86_64-unknown-linux-gnu | grep -E 'cpal|alsa|pipewire'` が何も出さないことで確かめる.
配備の見本(systemd・Docker・リバースプロキシ)は `server/deploy/`、LAN での試験の手順は [11-server.md](11-server.md) の「配備」「LAN での試験」.

## 動作確認用の環境変数

| 変数 | 内容 |
|---|---|
| `TSUMAMI_DATA_DIR` | データフォルダ(ID・設定・収録). 同じ PC で 2 つ起動するときに分ける. 同じデータフォルダで 2 つ目を起動すると、引数(招待リンク)を 1 つ目に渡して終わる |
| `TSUMAMI_AUTO` | 起動後に自動で行う操作. 例: `host=7711,join=main,tone,test-video` / `connect=ws://127.0.0.1:7711/ws,join=main` / `join-link=tsumami://join?...`(一覧は `app/src-tauri/src/auto.rs`. ホストの招待リンクはログに出る). 配信の確認は [06-broadcast.md](06-broadcast.md) の「動作確認」. `ui=broadcast-scenes` などで UI の画面を開いて撮れる. パネルの配置は `ui=hide:profile`・`ui=move:chat:right:mixer`(チャットを右の列のミキサーの前へ)・`ui=detach:mixer`・`ui=dock:mixer`・`ui=close:mixer`(別ウィンドウを閉じる)、ミキサーの表示は `ui=mixer:console`・`ui=mixer:list`. SOLO は `solo=<チャネルの名前の一部>`・`unsolo=`(すべて外す). `stats=5` で 5 秒ごとに試験用の統計(相手ごとの回線、送る映像・受けた映像、音声の欠け. 回線の「読む遅れ」は、相手のパケットがソケットに届いてから読むまでの平均・最大)をログに出す |
| `TSUMAMI_ALLOW_PLAIN_HTTP` | `1` なら、トークン・ストリームキーを平文の http でループバックの外へ送ることを許す(LAN・公開 IP のサーバーでの試験用. ログに警告を出す) |
| `TSUMAMI_NO_PORTMAP` | ホストを始めるときにルーターのポート開放をしない(自動テスト用) |
| `TSUMAMI_NO_OUTPUT` | 音声を出力しない(自動テストで音を鳴らさないため) |
| `TSUMAMI_TITLE` / `TSUMAMI_POS` | ウィンドウのタイトル / 位置と大きさ(`x,y,幅,高さ`) |
| `TSUMAMI_CAPTURE_POLL` | 画面の取り込みを、OS のストリーミング API でなく xcap の一定間隔の方式にする(性能を比べるとき) |
| `TSUMAMI_FFMPEG` | FFmpeg の場所 |
| `TSUMAMI_FONT` | 配信の名前のラベルに使うフォントのファイル(なければ OS のフォントを探す) |
| `TSUMAMI_NO_SYSTEM_FFMPEG` | Homebrew・PATH の FFmpeg を使わない(自動ダウンロードを試すとき) |
| `TSUMAMI_NO_DEPS_DOWNLOAD` | FFmpeg がなくても自動でダウンロードしない |
| `TSUMAMI_DEPS_URL` | マニフェストと配布物を置いた場所(ビルド時に設定すると既定値になる) |
| `TSUMAMI_DEPS_PUBKEY` | マニフェストの署名を確かめる公開鍵(開発ビルドだけ. 開発用の鍵で署名したものを試すとき) |
| `TSUMAMI_KEY_STORE` | 秘密鍵の保存先. `auto`(キーチェーン、使えなければファイル. リリースの既定)/ `keychain` / `file`(開発ビルドの既定) |
| `TSUMAMI_KEY_PASS` | 自動操作の `key-export=<path>`・`key-import=<path>` のパスフレーズ |
| `TSUMAMI_FILE_RATE` | 収録ファイルを送る速さの上限(バイト/秒. 既定は 100Mbps で、実際の速さは回線に合わせて決まる). 送信の途中で切って再開を確かめるときに小さくする |
| `TSUMAMI_NET_LIMIT` | 送信を人工的に絞る(帯域の調整を確かめる). `<kbps>[,loss=<%>][,from=<秒>][,to=<秒>][,peer=<相手>]`. 相手ごとの UDP の送信を、その速さの回線(待ち行列 250ms、あふれたら捨てる)に通したようにする. `from`〜`to` は接続を始めてからの秒. `peer` はその相手(ニックネームか ID の先頭)への送信だけを絞る(サイマルキャストの確認用). 例: `400,from=45,to=100`(45 秒後から 100 秒後まで 400kbps)、`300,peer=Net-C` |

画面を撮るときは `tools/mac-screenshot.sh <ウィンドウのタイトル> <出力>`(macOS. 指定したウィンドウだけを撮る).

ウィンドウが他のウィンドウに完全に隠れていると、WebView が描画の更新を止めるため、映像枠の位置やメーターが更新されない. 2 つ起動して試すときは `TSUMAMI_POS` で並べる.

秘密鍵は開発ビルドでは既定でデータフォルダのファイルに保存する. macOS は署名のないビルドを作り直すたびに、キーチェーンの読み出しに許可(ログインパスワード)を求めるダイアログを出して止まるため.
キーチェーンを試すときは `TSUMAMI_KEY_STORE=keychain` を付け、作り直さずに同じビルドで確かめる. 試した項目は `security delete-generic-password -s tsumami-studio -a identity-…` で消す
(アカウント名はログの「秘密鍵の保存先」). `TSUMAMI_KEY_STORE=file` で起動すると、キーチェーンに入れた鍵はファイルに戻る.

## テスト

```bash
cargo test --workspace
```

TURN の結合テスト(`crates/transport/tests/turn.rs`)は、テストの中に補助サーバーと同じ TURN サーバー(`crates/turn` の `server`. UDP・TCP・TLS. TLS はテスト用の自己署名証明書を
`turn::add_root_certificate` で信頼させる. 認証はパスワードと REST API の共有の秘密)を立てる. ホストモードのランデブーが TURN の設定を配ることも確かめる.
補助サーバー全体の結合テストは `server/tests/server.rs`、受け取りは `ingest.rs`、ABR・WHEP は `whep.rs`、LL-HLS・録画は `hls.rs`([11-server.md](11-server.md) の「起動と試験」).
LL-HLS の Opus → AAC と録画の確認には FFmpeg(と ffprobe)を使う(なければその部分を飛ばす).
`TSUMAMI_TEST_TURN="turn:127.0.0.1:3478,ユーザー名,パスワード"` を付けると、UDP の試験は代わりにその TURN サーバー(coturn など. ループバックの相手への中継を許す設定にする)を使う.

招待リンクを 2 つ目の起動から渡す確認: 1 つ目を起動しておき、同じ `TSUMAMI_DATA_DIR` でリンクを引数にして 2 つ目を起動する
(`TSUMAMI_DATA_DIR=/tmp/tsumami-b cargo run -p tsumami-studio -- "tsumami://join?..."`). 2 つ目はすぐに終わり、1 つ目が参加する.
macOS のバンドルしない開発ビルドでも、この引数の経路で確かめられる.

## Windows・Linux での動作確認(VM)

この Mac の VirtualBox に検証用の VM を用意している. スクリプトは `tools/vm/`.

| VM | OS | 接続 |
|---|---|---|
| Win11Dev | Windows 11 | SSH(公開鍵のみ、Mac の IP からだけ許可). 接続先は `tools/vm/local/win-host.txt`(git の管理外) |
| tsumami-ubuntu | Ubuntu 24.04(Wayland) | SSH `127.0.0.1:2222`(VirtualBox の NAT 転送) |

- リポジトリは共有フォルダ `tsumami-studio` として VM に見せ、VM の中のローカルにコピーしてからビルドする(共有フォルダ上で直接ビルドすると遅い). UI は Mac でビルドした `app/frontend/dist` を使う
- Mac から起動して画面を撮る: `tools/vm/ssh-linux.sh "自動操作"` / `tools/vm/ssh-windows.sh "自動操作"`(画像は `tools/vm/local/out/`)
- SSH から起動したアプリはデスクトップに出ないので、Windows はタスク スケジューラのタスク、Linux はデスクトップのセッションの環境変数を使って起動する
- Ubuntu の VM は、ユーザー `tsumami` がパスワードなしで `sudo` できる(`/etc/sudoers.d/90-tsumami-nopasswd`. 検証用の VM だけの設定). ライブラリの追加は `tools/vm/setup-linux.sh`(FFmpeg も入れる)
- SSH で `pkill -f` を使うときは、止めたいプログラムのパスを同じコマンドに含めない(SSH のシェル自身も一致して止まる). 止める操作と起動は別々の SSH の呼び出しにする
- VirtualBox の 3D アクセラレーションは切る(macOS ホストでは画面にノイズが乗る). VM の中ではソフトウェア描画になるので、性能は実機の参考にならない
- Windows で OpenSSH を入れるときは 64 ビット版の PowerShell を使う(32 ビット版だと `InstallPending` のまま止まる)
- Windows の VM のネットワークは「パブリック」なので、ファイアウォールの規則は `-Profile Any` にする(「プライベート」だけだと SSH につながらない). SSH につながらないときは、管理者の PowerShell で `tools/vm/diag-windows.ps1` を実行すると、結果が `tools/vm/local/out/win-diag.txt` に出る
- VM への貼り付けは文字が落ちることがある(大文字などが欠ける). 長いコマンドは貼り付けた後に確かめる
- Windows の画面が消灯していると、VirtualBox の撮影が失敗するか古い画面が返る. `ssh-windows.sh` は Shift キーを送って起こしてから撮る
- Ubuntu の VM で X11 の表示を試すときは、デスクトップの XWayland(`DISPLAY=:0`、`XAUTHORITY` は `/run/user/<uid>/.mutter-Xwaylandauth.*`)か、その上で起動した `Xephyr :2 -ac` に、`GDK_BACKEND=x11` を付け `WAYLAND_DISPLAY` を外して起動する. XWayland は画面全体を撮れない(xcap の取り込みが失敗する)ので、画面の取り込みは Xephyr で試す. マウスの操作は `xdotool`(XWayland の X のアプリにだけ届く)
- Ubuntu の画面共有は portal のダイアログが出る. VM の画面を撮り、`VBoxManage controlvm tsumami-ubuntu keyboardputscancode 38 1f 9f b8`(Alt+S =「共有」)で選ぶ
- Windows の VM には音声の出力デバイスがない(「音声出力を開けません」の警告が出るが、ほかの確認には影響しない)

## クラウドのサーバーでの試験

別のネットワークどうしの接続・NAT・TURN・大人数は、クラウドのサーバー(Ubuntu 24.04)でアプリを動かして確かめる. 結果と NAT の作り方は [04-network.md](04-network.md) の「実際のネットワークでの試験」.

- ビルドはしない. Ubuntu の VM でビルドしたバイナリ(`strip` したもの)を持っていき、実行に要るライブラリは apt で入れる
  (`libwebkit2gtk-4.1-0`・`libgtk-3-0t64`・`libasound2t64`・`libpipewire-0.3-0t64`・`libgbm1`・`xvfb`・`mesa-vulkan-drivers`・`libgl1-mesa-dri`・`libegl-mesa0`・`nftables`)
- 起動は `tools/cloud/run-app.sh <名前> <netns か -> "<自動操作>" [profile.json]`(Xvfb の上、`TSUMAMI_KEY_STORE=file`・`TSUMAMI_NO_OUTPUT`・`TSUMAMI_NO_PORTMAP` 付き. ログは `~/net/<名前>.log`).
  TURN は `profile.json` の `turn` に書く(秘密はサーバーの上で書き、リポジトリやログに出さない)
- NAT の内側は `sudo tools/cloud/natns.sh`(eim と sym の network namespace)、coturn は `sudo tools/cloud/coturn-setup.sh <rest|lt> <公開 IP>`、
  CPU とメモリは `tools/cloud/cpumon.sh 5 <アプリのパス>`
- 受け手の CPU が混んだときの帯域推定は、`stress-ng --cpu <コア数> --timeout <秒>s`(apt)で CPU を取り合わせて確かめる
- クラウドのパケットフィルタはステートレスなので、UDP 32768〜61000(アプリ・NAT の外のポート・relay)、UDP・TCP 3478、TCP 5349 を開ける
- SSH で `pkill -f` を使うときは、同じコマンドにパターンの文字列が入らないようにする(`pkill -f "[/]usr/local/bin/tsumami-studio"` のように書くか、別の SSH の呼び出しにする)

## 依存の配布物(FFmpeg)を作る

仕組みとライセンスの扱いは [08-decisions.md](08-decisions.md) の D12. スクリプトは `tools/deps/`. 作ったもの(`tools/deps/local/`)は git の管理外.

```mermaid
flowchart LR
  B["build-ffmpeg.sh<br/>(プラットフォームごと)"] --> D["tools/deps/local/dist/"]
  D --> M["make-manifest.sh<br/>(署名用の秘密鍵)"]
  M --> U["dist/ の中身を<br/>GitHub Releases の deps タグへ"]
```

1. 各プラットフォームで `tools/deps/build-ffmpeg.sh <プラットフォーム>` を実行する(どこでビルドするかは [07-platforms.md](07-platforms.md)). FFmpeg のソースは版と SHA-256 を固定して取得する
   この Mac では macOS の 2 つを作り、Linux x86_64 と Windows x86_64 は Ubuntu の VM で作る(スクリプトとソースの tar を VM のローカルにコピーして実行し、
   できたものを `scp -P 2222` で Mac の `tools/deps/local/dist` に集める)
   ```bash
   ssh -p 2222 tsumami@127.0.0.1 'mkdir -p ~/ffdeps/local/src && cp /media/sf_tsumami-studio/tools/deps/build-ffmpeg.sh ~/ffdeps/ \
     && cp /media/sf_tsumami-studio/tools/deps/local/src/ffmpeg-9.1.tar.xz ~/ffdeps/local/src/ \
     && cd ~/ffdeps && sh build-ffmpeg.sh linux-x86_64 && sh build-ffmpeg.sh windows-x86_64'
   scp -P 2222 tsumami@127.0.0.1:ffdeps/local/dist/ffmpeg-9.1-linux-x86_64 \
     tsumami@127.0.0.1:ffdeps/local/dist/ffmpeg-9.1-windows-x86_64.exe tools/deps/local/dist/
   ```
2. 全部の配布物を 1 つのフォルダ(既定は `tools/deps/local/dist`)に集め、`tools/deps/make-manifest.sh` でマニフェストを作って署名する
3. フォルダの中身(マニフェスト・署名・実行ファイル・`LICENSE.txt`・`README.txt`・ソースの tar)を、`TSUMAMI_DEPS_URL` の場所(既定は GitHub Releases の `deps` タグ)に置く

### 署名用の鍵

- リリース用の鍵: `cargo run -p tsumami-deps --bin tsumami-deps -- keygen <秘密鍵のファイル>` で作り、表示された公開鍵を `crates/deps/src/lib.rs` の `PUBLIC_KEY` に書く.
  秘密鍵(32 バイト)はリポジトリに入れず、パスワードマネージャーなどで保管する. 署名するときは `TSUMAMI_DEPS_KEY` で場所を指定する(既定は `tools/deps/local/release.key`)
- 開発用の鍵: 同じ `keygen` で別のファイルに作り、その鍵で署名する. アプリ(開発ビルド)は `TSUMAMI_DEPS_PUBKEY=<開発用の公開鍵>` で起動すると、その鍵で確かめる(リリースビルドはこの変数を見ない)

```bash
cargo run -p tsumami-deps --bin tsumami-deps -- keygen /tmp/deps-dev.key   # 公開鍵が表示される
TSUMAMI_DEPS_KEY=/tmp/deps-dev.key tools/deps/make-manifest.sh
```

### 手元で自動ダウンロードを試す

配布物のフォルダをローカルの HTTP サーバーで公開し、システムの FFmpeg を使わない設定で起動する.

```bash
python3 -m http.server 18080 --bind 127.0.0.1 --directory tools/deps/local/dist
TSUMAMI_DEPS_URL=http://127.0.0.1:18080/ TSUMAMI_NO_SYSTEM_FFMPEG=1 TSUMAMI_DATA_DIR=/tmp/tsumami-deps \
  TSUMAMI_AUTO="host=7731,join=main,test-video,wait=3000,record-all,wait=5000,record-stop,wait=2000,export-last" \
  cargo run -p tsumami-studio
```

ログに「FFmpeg を用意しました」が出て、`<データフォルダ>/deps/ffmpeg/` に `ffmpeg`・`LICENSE.txt`・`README.txt` が置かれる. 録画は MKV になり、位置そろえの書き出しもできる.
RTMP 配信(IVF の入力を使う)は、`TSUMAMI_AUTO` に `broadcast-add=1280x720 rtmp://127.0.0.1:19391/live/a,broadcast-go,wait=10000,broadcast-stop` を足し、
ローカルの FFmpeg で受けて確かめる([06-broadcast.md](06-broadcast.md) の「動作確認」).

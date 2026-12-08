# 11. 補助サーバー(配信・TURN・API)

補助サーバー(`server/`、crate `tsumami-server`)は、1 つのプロセスで次の機能を動かします. 機能ごとに設定で有効・無効を切り替えます.
決定の理由は [08-decisions.md](08-decisions.md) の D14.

| 機能 | 内容 | 状態 |
|---|---|---|
| ランデブー | シグナリング・オンライン状態・友達申請の中継(`/ws`. [04-network.md](04-network.md)) | 動く |
| STUN | Binding 要求に答える | 動く |
| TURN | UDP・TCP・TLS、長期認証と REST の期限付き認証、上限 | 動く |
| API | REST API(管理トークン)、視聴トークン、Webhook(HMAC の署名) | 動く |
| 受け取り(ingest) | WHIP・RTMP. ストリームキー・Webhook で認証. RTMP の AAC は Opus にも直す | 動く |
| 複数解像度への変換(ABR) | 受けた H.264 をそのまま一番上の画質にし、下の画質を OpenH264 で作る. 見ている人がいる画質だけ変換する | 動く |
| 視聴 | WHEP(主)・LL-HLS(予備)・視聴ページ | 動く |
| 録画 | 受けた配信だけを録る(fMP4). API で開始・停止 | 動く |

通話(P2P)の中身はこれまでどおりサーバーに見せません. TURN は暗号化された(DTLS-SRTP の)パケットを中継するだけで、録画するのは配信として受け取ったものだけです.

## 全体の構成

```mermaid
flowchart LR
  subgraph PUB["配信する側"]
    APP["Tsumami Studio<br/>(配信機能)"]
    OBS["OBS など"]
  end
  subgraph SRV["tsumami-server(1 プロセス)"]
    direction TB
    HTTP["HTTP(S) :7700<br/>/ws・/api/v1・/whip・/whep・/hls・/watch"]
    RTMP["RTMP :1935"]
    RTC["WebRTC のメディア<br/>UDP :7701(全セッションで共有)"]
    ACC["許可<br/>ストリームキー・視聴トークン・Webhook"]
    HUB["ストリームの置き場(Hub)<br/>画質ごとの Track(broadcast)"]
    ABR["ABR<br/>復号 → 縮小 → OpenH264"]
    HLS["LL-HLS<br/>fMP4・部分セグメント"]
    AAC["AAC(FFmpeg の別プロセス)"]
    REC["録画"]
    TURN["TURN / STUN<br/>UDP・TCP :3478、TLS :5349"]
  end
  subgraph VIEW["視聴する側(ブラウザ)"]
    WP["視聴ページ<br/>WHEP → だめなら LL-HLS"]
  end
  EXT["外部のサービス<br/>(Lounge など)"]

  APP -- "WHIP(Opus + H.264)" --> HTTP
  OBS -- "RTMP(AAC + H.264)/ WHIP" --> RTMP
  HTTP & RTMP --> ACC --> HUB
  RTC <--> HTTP
  HUB --> ABR --> HUB
  HUB --> HLS
  HUB --> AAC --> HUB
  HUB --> REC
  HUB -- "WHEP(SRTP)" --> RTC --> WP
  HLS --> HTTP --> WP
  EXT -- "API(管理トークン)" --> HTTP
  ACC -. "Webhook(HMAC の署名)" .-> EXT
  WP -. "TURN(必要なとき)" .-> TURN
```

### モジュールの分け方

| 場所 | 内容 | 区切り |
|---|---|---|
| `crates/turn`(`tsumami-turn`) | STUN・TURN のメッセージ(`proto`. アプリの TURN クライアントと共有)、TURN サーバー(`server`. feature `server`) | 1 |
| `server/src/lib.rs` | 共有の状態 `Ctx`、ポートを開く `Server::bind`、動かす `Server::run`(終了の合図 `Shutdown`) | 1 |
| `server/src/config.rs` | 設定(TOML + 環境変数) | 1 |
| `server/src/http.rs` | HTTP の入り口(ルーターをまとめる)、CORS | 1 |
| `server/src/tls.rs` | 証明書(PEM. 置き換えたら読み直す. 期限の警告)、HTTPS の待ち受け | 1(読み直しは 5) |
| `server/src/api.rs` | REST API と管理トークン | 1(録画の API は 4) |
| `server/src/access.rs` | 配信・視聴の許可 | 1 |
| `server/src/token.rs` | 視聴トークン | 1 |
| `server/src/webhook.rs` | Webhook | 1 |
| `server/src/streams.rs` | ストリームの置き場(区切りの間の受け渡し) | 1 |
| `server/src/webrtc.rs` | WebRTC のセッション(str0m)を 1 つの UDP ポートで動かす. WHIP と WHEP で共有 | 2 |
| `server/src/ingest/`(`mod.rs`・`whip.rs`・`rtmp.rs`・`aac.rs`・`h264.rs`) | 受け取り(方式によらない部分は `mod.rs`: 許可と登録 `Live`、映像 `VideoIn`、音声 `AudioIn`、時刻 `Clock`). `aac.rs` は AAC → Opus、`h264.rs` は NAL・SPS | 2 |
| `server/src/abr/`(`mod.rs`・`scale.rs`) | 復号・縮小(I420 の面積平均)・符号化 | 3 |
| `server/src/whep.rs` | WHEP の視聴(画質の選択・帯域推定での切り替え) | 3 |
| `server/src/web/`(`mod.rs`・`watch.html`・`watch.js`・`vendor/hls.js-1.7.4/`) | 視聴ページ(素の JS. サーバーに埋め込む. LL-HLS だけ hls.js を使う) | 3・4 |
| `server/src/hls/`(`mod.rs`・`fmp4.rs`・`segmenter.rs`・`playlist.rs`・`aac.rs`) | LL-HLS(HTTP の入り口・fMP4 の組み立て・画質ごとのセグメンター・プレイリスト・Opus → AAC) | 4 |
| `server/src/record.rs` | 録画(fMP4 は `hls/fmp4.rs` を使う) | 4 |
| `server/src/forwarded.rs` | リバースプロキシの後ろでの相手のアドレス(`Forwarded`・`X-Forwarded-For`) | 5 |
| `server/src/diag.rs` | 起動時の自己診断 | 5 |
| `server/deploy/` | 配備の見本: systemd のユニット、設定(LAN 用・公開 IP 用)、Dockerfile・docker-compose、Caddy・nginx、certbot の deploy hook | 5 |

- 映像の符号化・復号は `crates/engine` の codec(OpenH264). 音声のリサンプラーは `crates/engine`、Opus はアプリと同じ `opus` crate、FFmpeg の場所は `crates/deps`
- `crates/engine` はデバイス(マイク・スピーカー・カメラ・画面の取り込み)の部分を feature `devices` に分けてある. アプリは有効にし、サーバーは使わない(cpal・ALSA・PipeWire などを引き込まない. Linux でサーバーだけをビルドするとき、それらの開発パッケージが要らない)
- 縮小は `crates/renderer` を使わず、`abr/scale.rs` で I420 のまま縮める(renderer は wgpu に依存し RGBA で描くので、サーバーに wgpu を入れず、色の変換もしないため)
- 新しい機能は `Ctx` を受け取り、`http::router` にパスを足し、`Server::run` で待ち受けを動かす. 終わるときは `ctx.shutdown.wait()` で後始末を始める

## 配信の流れ

```mermaid
flowchart LR
  W["WHIP<br/>RTP → H.264 / Opus"] --> P{"許可<br/>access"}
  R["RTMP<br/>FLV → H.264 / AAC"] --> P
  P -- "Hub::publish" --> S["Stream"]
  S --> SRC["source の Track<br/>(受けた H.264 そのもの)"]
  S --> OP["opus の Track"]
  S --> AA["aac の Track"]
  SRC --> DEC["ABR: 復号(1 回)"] --> SC["縮小"] --> E7["OpenH264 720p"] & E4["480p"] & E3["360p"]
  E7 & E4 & E3 --> RT["720p / 480p / 360p の Track"]
  SRC & RT --> WHEP["WHEP<br/>視聴者ごとに画質を選ぶ"]
  OP --> WHEP
  SRC & RT --> HLS["LL-HLS"]
  AA --> HLS
  OP -- "RTMP 以外: Opus → PCM → FFmpeg" --> AA
  AA -- "RTMP: AAC → PCM → Opus" --> OP
  SRC --> REC["録画"]
  OP -. "WHIP: Opus のまま" .-> REC
  AA -. "RTMP: AAC のまま" .-> REC
```

## 遅延の内訳と目標

目標(取り込みから視聴まで): **WebRTC で 0.5 秒以下、LL-HLS で 2〜3 秒**. 変換しない経路(`source`)を優先し、サーバーの中ではフレームを待たせません.

| 区間 | WHEP(source) | WHEP(下の画質) | LL-HLS |
|---|---|---|---|
| 配信する側(取り込み・符号化・送信) | 50〜100ms | 同じ | 同じ |
| 配信する側 → サーバーの回線 | 10〜50ms | 同じ | 同じ |
| 受け取り(RTP をフレームにまとめる) | 1 フレームの最後のパケットまで(〜数 ms) | 同じ | 同じ |
| Hub で配る | 1ms 未満 | 同じ | 同じ |
| 変換(復号 + 縮小 + 符号化) | なし | 数 ms〜10ms(Mac で 720p → 480p・360p. B フレームがあると + 1 フレーム) | 画質による |
| 部分セグメントにまとめる | なし | なし | 約 200ms(部分セグメントの最初のフレームが届いてから、できるまで) |
| AAC(FFmpeg) | なし | なし | 映像は待たない(遅れた音声は次の部分セグメントに入る) |
| サーバー → 視聴者の回線 | 10〜50ms | 同じ | 同じ |
| 再生側のバッファ | ジッターバッファ 50〜150ms | 同じ | `PART-HOLD-BACK`(部分セグメント 3 つ分. 約 0.64 秒)+ ブロッキングの更新と部分セグメントの取得 |
| 復号・表示 | 20〜50ms | 同じ | 同じ |
| **合計** | **約 150〜450ms** | **約 200〜500ms** | **約 1.5〜3 秒** |

測った値(Mac の LAN、アプリのテスト映像 1280x720 30fps を WHIP で送り、テスト映像の時計と視聴ページの時計を同じ画面に撮って比べた. 配信する側の合成・符号化も含む glass-to-glass):

| 視聴 | source | 480p | 360p |
|---|---|---|---|
| Mac の組み込みのブラウザ(Chromium) | 60〜100ms | 約 115ms | 約 100ms |
| Ubuntu VM の Firefox(ソフトウェア描画. VM の時計のずれを直して比べた) | 65〜90ms | - | - |

サーバーの中の遅れは、source で 0.1ms、下の画質で 3〜10ms(変換. 1 フレームの処理)だった.

LL-HLS(同じ測り方. 視聴ページの `?mode=hls`):

| 視聴 | source | 480p |
|---|---|---|
| Mac の組み込みのブラウザ(Chromium. hls.js) | 0.9〜1.3 秒 | 約 0.9 秒 |
| Safari(hls.js. HTTP のページ) | 約 1.9 秒 | - |
| Safari(そのまま再生. HTTP なので低遅延にならない) | 約 6.7 秒(360p に下がった) | - |

部分セグメントの遅れ(最初のフレームが届いてから部分セグメントができるまで)は平均 190ms・最大 210ms だった. hls.js はつまずくと目標の遅れを少し伸ばす(1.3 秒前後の回).

- 受け取りはフレームがそろった時点で配り、GOP を溜めない. 途中から見始めた視聴者にはキーフレームを求める(WHIP は PLI、RTMP は次のキーフレームを待つ. アプリの WHIP クライアントは PLI・FIR に答えてすぐキーフレームを入れる. ほかに 2 秒ごとにも入れる)
- 遅れた受け手は古いフレームを捨てて次のキーフレームから続ける(待たせない)
- 遅延は `VideoFrame::arrival`(サーバーに届いた時刻)と送り出した時刻の差で測る. ABR は画質ごとに API の `transcode` とログ(10 秒ごと)、WHEP は視聴ごとに `layer` の答えとログ(10 秒ごと)、LL-HLS は画質ごとに部分セグメントの遅れをログ(10 秒ごと)に出す

## ストリームの置き場(区切りの間の決まり)

`server/src/streams.rs`. 受け取り・変換・視聴・録画は、ここを通してだけフレームを受け渡します.

```mermaid
flowchart LR
  ING["受け取り"] -- "Hub::publish → Publisher" --> ST["Stream"]
  ST --> R0["Rendition source<br/>Track&lt;VideoFrame&gt;"]
  ST --> RN["Rendition 720p など<br/>(ABR が add_rendition)"]
  ST --> AO["opus: Track&lt;AudioFrame&gt;"]
  ST --> AC["aac: Track&lt;AudioFrame&gt;"]
  R0 & RN & AO & AC -- "subscribe()<br/>(tokio broadcast)" --> USE["ABR・WHEP・LL-HLS・録画"]
  USE -- "request_keyframe()" --> R0 & RN
  R0 -. "keyframe_requested()" .-> ING
  RN -. "keyframe_requested()" .-> ABRE["ABR の符号化"]
  HUBEV["Hub::subscribe()<br/>Published / Unpublished"] --> USE
```

| もの | 決まり |
|---|---|
| `Hub::publish(名前, 方式, 相手, 音声の形式)` | 許可を確かめた後に受け取りが呼ぶ. 同じ名前で配信中なら断る(ただし、その配信に映像も音声も 3 秒届いていなければ、止める合図を送って新しい配信に替える. 古い配信が終わっても新しい配信は消えない). 戻り値の `Publisher` を落とすと、ストリームが消え `Stream::closed()` が終わり、`HubEvent::Unpublished` が出る |
| `Hub::subscribe()` | `HubEvent::Published(Stream)`・`Unpublished(名前)`. ABR・LL-HLS(Opus → AAC)は配信の始まりをこれで知って、ストリームごとの処理を始める |
| `Track<T>` | `send`(作る側)・`subscribe`(使う側. `tokio::sync::broadcast`)・`info`/`set_info`/`watch_info`・`request_keyframe`/`keyframe_requested`・`receivers`(受け手の数) |
| `Rendition` | `id`・`track`・`transcode`(ABR が作る画質の変換の様子. 2 秒ごとに ABR が書き、API に出る). ABR は source の解像度が下がって要らなくなった段を `Stream::remove_rendition` で除く(視聴者は別の画質に移る) |
| `TrackInfo` | `codec`(RFC 6381 の書き方: `avc1.64001f`・`opus`・`mp4a.40.2`. HLS の `CODECS` にそのまま使える)・`width`・`height`・`fps`・`bitrate_kbps`(受け取りは 2 秒ごとに測った値)・`sample_rate`・`channels`・`config`(H.264 は SPS・PPS の Annex B、AAC は AudioSpecificConfig) |
| `Stream` | `id`(配信ごとの推測できない乱数)・`name`・`ingest`・`remote`・`started`・`audio_codec`・`stats`(受け取ったフレーム・キーフレーム・バイトの数、直前のキーフレームの間隔)・`stop`/`stop_requested`(止める合図)・`touch_media`/`media_idle`(最後に映像か音声が届いてからの時間. 引き継ぎと、届かなくなった配信を切るのに使う)・`abr_warm`(ABR に復号を続けてほしい視聴者の数. WHEP の自動の視聴者が数える) |
| 受け手の遅れ | 映像は 128 フレーム、音声は 256 フレームまで溜まる. 超えて `Lagged` になった受け手は、映像なら次のキーフレームまで捨て、`request_keyframe()` を呼ぶ |
| `VideoFrame` | H.264 のアクセスユニット 1 つ(Annex B の開始コード付き). キーフレームには SPS・PPS を前に付ける(途中から受け取る側と、画質の切り替えのため). `pts_us`・`dts_us` はストリームの時間軸(配信の開始からのマイクロ秒)、`arrival` は届いた時刻 |
| `AudioFrame` | Opus のパケット 1 つ(48kHz)か、AAC のフレーム 1 つ(ADTS なし). 時刻は映像と同じ時間軸 |
| 時間軸 | 受け取りが、方式ごとの時刻を、配信の始まりを 0 とするマイクロ秒に直す(`Stream::epoch` は配信を登録した時刻). WHIP は RTP の時刻を、初めは映像・音声それぞれの最初のパケットが届いた時刻(配信の登録からの経過)に合わせ、RTCP の送信者レポートが届いたら送る側の時計にそろえる(下の「受け取り」). RTMP は FLV のミリ秒(映像と音声で共通)を、最初のメッセージを 0 にする |
| 画質の ID | `source`(受けたまま)、ABR が作るものは高さで `720p`・`480p`・`360p`. `Stream::renditions()` は source の後ろに高さの高い順 |
| 音声 | 受け取りが持っている方の Track に流す(`Stream::audio_codec`. RTMP は `aac` とする). もう一方は変換が作る: Opus → AAC は LL-HLS(下の「LL-HLS」)、AAC → Opus は受け取り(RTMP を WHEP で見せるため. 下の「受け取り」). 変換は、作る側の Track の受け手がいる間だけ動かす |
| キーフレームの要求 | `request_keyframe()` は何度呼んでも 1 回にまとまる. 作る側は `keyframe_requested().await` で待ち、WHIP は PLI を送り、ABR は次のフレームを IDR にする(どちらも `KEYFRAME_INTERVAL` の 500ms に 1 回まで. 視聴者が PLI を送り続けても毎フレームを IDR にしない). RTMP は求められない(次のキーフレームを待つ) |
| 配信を切る | `Stream::stop(理由)` で合図し、受け取りが `Publisher` を落とす. 受け取りは `Live::stopped()` で、止める合図・許可の期限(`Grant::Allowed { until }`)・サーバーの終了を待つ |

## 受け取り

| 方式 | 送り先 | ストリームキー |
|---|---|---|
| WHIP | `POST /whip/{stream}`(SDP の offer). 答えは 201 と `Location: /whip/{stream}/{id}`. 終わりは その URL に `DELETE` | `Authorization: Bearer <キー>` |
| RTMP | `rtmp://host:1935/live/{stream}?key=<キー>`(OBS ではサーバー `rtmp://host:1935/live`、ストリームキー `{stream}?key=<キー>`) | `key` の値. `?key=` がなければ名前そのものをキーとして `[[streams]]` から探す(見つからなければ名前をストリーム名にして Webhook に任せる) |

```mermaid
sequenceDiagram
  participant P as 配信する側
  participant I as 受け取り(whip.rs・rtmp.rs)
  participant A as 許可(access)
  participant H as Hub
  P->>I: WHIP の offer / RTMP の publish
  I->>A: authorize_publish(ストリームキー)
  A-->>I: 許可(期限)/ 拒否
  I->>H: publish → Stream
  I-->>P: 201 と answer / onStatus Publish.Start
  loop フレームごと
    P->>I: RTP / FLV
    I->>H: VideoFrame・AudioFrame(source・opus・aac)
  end
  Note over I: 止める合図(API の DELETE・期限・サーバーの終了)か、相手が終える・切れる
  I->>H: Publisher を落とす(ストリームが消える)
  I-)A: Webhook publish_done
```

- アプリの配信機能はそのまま送れる: WHIP は URL `http(s)://host:7700/whip/{stream}` とトークンにキー、RTMP は URL `rtmp://host:1935/live` とストリームキー `{stream}?key=<キー>`(アプリは URL と キーを `/` でつなぐ)
- WHIP の時刻: RTP の時刻を、初めは映像・音声それぞれの最初のパケットが届いた時刻に合わせる(`ingest/mod.rs` の `Clock`). RTCP の送信者レポート(str0m の `MediaData::last_sender_info`)が届いたら、
  先に届いた方で「送る側の時計 − ストリームの時刻」を決め(その方は跳ばない)、もう一方をその差で送る側の時計に合わせる. その後も 20ms を超えてずれたら合わせ直す(映像と音声が経路の遅れの差の分ずれないように)
- 断ったとき: WHIP はキーがなければ 401、キーが違う・Webhook が断れば 403、同じ名前で配信中なら 409、ストリーム名が不正なら 400、鍵の誤りが多すぎる IP には 429(下の「鍵の総当たり」). RTMP は `onStatus` の `NetStream.Publish.Unauthorized`(同じ名前・名前が不正なら `NetStream.Publish.BadName`)を返して閉じる
- 同じ名前の配信の引き継ぎ: 同じ名前で配信中でも、その配信に映像も音声も 3 秒(`streams::TAKEOVER_IDLE`)届いていなければ、許可を確かめた新しい配信に替える(古い配信には止める合図を送る. 古い配信の視聴・変換・録画はそこで終わる). 配信する側が黙って落ちて、すぐつなぎ直したとき(OBS の再接続など)に待たせない
- 届かなくなった配信: 配信が始まってから映像も音声も 8 秒(`ingest::MEDIA_TIMEOUT`)届かなければ切る(WHIP は ICE が切れたと分かるまで約 20 秒、RTMP は TCP が切れたと分かるまで待たない)
- WHIP の `DELETE` は、`Location` の `{id}`(配信ごとの推測できない乱数)を知っていることを権限とする. 断片の ICE(`PATCH`)には対応しない(405. offer に候補をまとめて入れる)
- WebRTC のメディアは 1 つの UDP ポート(`[webrtc] udp_listen`)を全セッションで共有する(`webrtc.rs`). サーバーは公開のアドレスを持つので ICE-lite で、候補は `[webrtc] public_ip` のホスト候補だけ(NAT の内側なら外のアドレスを設定する). 届いたパケットは、相手のアドレスか、STUN の USERNAME のサーバー側の ufrag でセッションに振り分ける
- WHIP のキーフレームの要求: `source` の `request_keyframe()` と、RTP が欠けたときに PLI を送る. 500ms に 1 回まで(間に来た要求はまとめて 500ms 後に送る)
- 受け取りの数え上げ(`IngestStats`. 原子変数): フレーム・キーフレームの数と間隔・バイト数に加え、`gaps`(WHIP で前が欠けたまま届いたフレームの数)、
  `loss_permille`(WHIP の映像のパケットの損失率. str0m の受信の統計を 2 秒ごとに読む)、`lag_ms`(届くのが遅れている目安. 下の「配信する側の状態」)
- RTMP は純 Rust で受ける(D2): 単純なハンドシェイク(RTMPE は使えない)、チャンク、AMF0 の `connect`・`releaseStream`・`FCPublish`・`createStream`・`publish`・`deleteStream`・`FCUnpublish`. 受けたバイト数の Acknowledgement と Ping に答える. `publish` までは 30 秒何も届かなければ切る
- RTMP の映像は H.264(AVC)だけ(Enhanced RTMP の HEVC などは受けない). AVCC を Annex B に直し、sequence header の SPS・PPS をキーフレームの前に付ける. `pts` は FLV の時刻に CTS を足したもの
- RTMP の音声は AAC だけ. aac の Track にそのまま流し(`config` は AudioSpecificConfig)、Opus にしたものを opus の Track に流す
- 映像の情報(`TrackInfo`)は SPS から解像度とプロファイル(`avc1.PPCCLL`)を読み、fps とビットレートは 2 秒ごとに測る. 10 秒ごとに受け取りの様子(フレームの数・fps・ビットレート・キーフレームの数と間隔)をログに出す

### 配信する側の状態

配信する側はストリームキーしか持たないので、管理用の API とは別に、同じキーで自分のストリームの状態だけを読めるようにする(`ingest/status.rs`).
`GET /whip/{stream}/status`(`Authorization: Bearer <キー>`). RTMP で配信していても同じ URL で、受け取りが有効なら WHIP が無効でもある. Webhook には問い合わせない(アプリが 2 秒ごとに読むため).

| 状況 | 答え |
|---|---|
| キーがない | 401(`WWW-Authenticate: Bearer`) |
| ストリーム名が不正 | 400 |
| 配信中で、その配信を始めたときのキー(ゲストの配信トークンならそのトークン)と一致 | 200 と下の状態 |
| 配信していないが `[[streams]]` のキーと一致 | 200 と `{live: false, name, server_time_ms}` |
| キーが違う(ほかのストリームのキーを含む) | 403 |
| 配信しておらず `[[streams]]` にもない | 404 |
| 鍵の誤りが多すぎる IP | 429(`Retry-After`. 下の「鍵の総当たり」) |

鍵の総当たり(`access.rs` の `Failures`): 配信(WHIP・RTMP)・この状態・管理用の API で、鍵(ストリームキー・配信用トークン・管理トークン)が違った回数を、相手の IP(IPv6 は /64)と数える単位(`Target`)ごとに数え、1 分に 20 回に達したら、その 1 分が終わるまで鍵を確かめずに 429(RTMP は `NetStream.Publish.Unauthorized`)で断る. 正しい鍵・鍵なし(401)は数えない. 覚える数は 1 万まで(あふれたら数えない).

| 数える単位 | 対象 |
|---|---|
| 管理 | 管理トークン |
| `[[streams]]` のストリームごと | そのストリームキー(同じ NAT の後ろの人が別のストリームのキーを誤っても、自分のストリームは断られない) |
| そのほか(まとめて 1 つ) | ゲストの配信用トークン・Webhook に任せる名前・RTMP のキーだけの名前(`?key=` なし)で、どのキーとも合わず断られたもの. 名前ごとに分けると覚える数を増やされるのでまとめる |

リバースプロキシの後ろでは `[http] trusted_proxies` がないと全員がプロキシの IP になり、ほかの人の誤りで断られる(自己診断が警告する).

| 項目 | 内容 |
|---|---|
| `live`・`name`・`ingest`・`started_at` | 配信中か・ストリーム名・`whip` か `rtmp`・始まった時刻(UNIX 時刻・秒) |
| `server_time_ms` | サーバーの今の時刻(UNIX 時刻・ミリ秒) |
| `media_idle_ms` | 映像も音声も届いていない時間 |
| `video` | `{codec, width, height, fps, bitrate_kbps, sample_rate, channels}`(source. fps とビットレートは 2 秒ごとに測った値) |
| `audio_kbps` | 受けている音声のビットレート |
| `stats` | `{video_frames, keyframes, audio_frames, bytes, keyframe_interval_ms, gaps, loss_permille, lag_ms}` |
| `viewers` | `{whep, hls}`(数だけ) |
| `renditions` | ABR の画質(source を除く)`[{id, width, height, bitrate_kbps, viewers, transcode?}]` |
| `recording` | サーバーで録画中か |

配信する側・視聴者の IP、視聴トークン、WHIP のリソースの ID(`DELETE` の権限)は返さない.

`lag_ms`(`ingest::Lag`): 映像のフレームの「到着 − 時刻」は、送る側と回線が追いついていれば一定で、上り回線が足りずに溜まると増えていく.
その値が直近の最小からどれだけ増えたかを出す. 最小は 10 秒ごとの区切りの最小を 6 つ(約 1 分)覚える(送る側とサーバーの時計の進み方の小さな違いを追う).
時刻の基準が置き直されて 5 秒を超えて跳んだら、覚えた最小を捨てる. 1 分を超えて同じだけ溜まったままだと 0 に戻る(目安).

### AAC → Opus

RTMP の音声(AAC)を、WHEP の視聴(区切り 3)で流す Opus にする(`ingest/aac.rs`).

```mermaid
flowchart LR
  F["FLV の AAC"] --> AAC["aac の Track"]
  F --> D["AAC-LC を復号<br/>(symphonia. 純 Rust)"] --> R["48kHz に直す<br/>(crates/engine のリサンプラー)"] --> E["Opus 20ms<br/>(ステレオ 128kbps・モノラル 64kbps)"] --> O["opus の Track"]
```

- FFmpeg は使わない(復号は純 Rust でできるので、別プロセスを起こす遅れと手間がない. 1 フレームずつ時刻が分かる). 対応は AAC-LC の 1〜2 チャネル(HE-AAC は不可)
- opus の Track の受け手がいる間だけ動かす. 受け手が現れたら次の AAC のフレームから始め、いなくなったらやめる(使わない配信で CPU を使わない)
- 時刻は始めた AAC のフレームの時刻からサンプル数で進める. AAC の時刻と 100ms 以上ずれたら(送る側の途切れなど)合わせ直す

## ABR

`server/src/abr/`. 受けた H.264(source)はそのまま一番上の画質とし、その下の画質をサーバーの中の OpenH264 で作ります.

```mermaid
flowchart LR
  SRC["source の Track"] -- "転送のタスク<br/>(取りこぼしたら次のキーフレームから)" --> DEC["復号のスレッド<br/>(ストリームに 1 つ. I420)"]
  DEC -- "2 枚まで溜める<br/>(遅れたら捨てる)" --> W4["480p のスレッド<br/>縮小 → OpenH264"]
  DEC --> W3["360p のスレッド"]
  W4 --> T4["480p の Track"]
  W3 --> T3["360p の Track"]
  T4 & T3 -. "keyframe_requested()<br/>(視聴者の PLI・切り替え)" .-> W4 & W3
```

| 項目 | 内容 |
|---|---|
| 画質の段 | `[[abr.renditions]]` の高さとビットレート(既定 720p 2500kbps・480p 1200kbps・360p 600kbps). source の高さ**未満**の段だけ作る(1280x720 なら 480p・360p. 720p は source がそれ). 幅は source の縦横比から偶数に丸める. ID は `<高さ>p` |
| 始まり | 配信が始まり(`HubEvent::Published`)、source の解像度(SPS)が分かったら段を足す(`Stream::add_rendition`). フレームレートは source の測った値(なければ 30) |
| 目標のビットレート | 設定の値を、16:9 の大きさに対する画素の数の割合で縮める(4:3 の 720p は 960x720 なので 75%). source のビットレートを測れたら、それを超えない(下の画質が source より重くならない). 下限は 100kbps. 測った値で 2 割以上変わったら、符号化を作り直さずに目標を変える |
| 解像度が変わったとき | source の解像度(SPS)が変わったら、段を決め直す(100ms ごとに確かめる). 大きさが変わった段は符号化のスレッドを作り直し(新しい大きさの IDR から)、source の高さ以上になった段は除き(`Stream::remove_rendition`)、新しく入る段は足す. 除いた段を見ていた WHEP の視聴者は、自動なら推定に収まる画質、固定なら高さのいちばん近い画質に移る |
| 変換する画質 | Track の受け手(視聴者)がいる画質だけスレッドを動かし、いなくなったら止める(100ms ごとに確かめる). どの画質にも受け手がなく、WHEP の自動の視聴者(`Stream::abr_warm`)もいなければ、3 秒後に復号も止める |
| 復号 | source の受け手になって 1 回だけ復号する. 始めるときは source にキーフレームを求め(WHIP は PLI)、キーフレームから復号する. ふつうは溜めずに出す設定で復号し、B フレーム(`pts` と `dts` が違うフレーム)が来たら、並べ替えて出す設定に替えて次のキーフレームからやり直す(1 フレーム遅れる. OBS などの RTMP). 出てくる順に、届いたフレームの時刻を小さい順に割り当てる |
| 縮小 | `abr/scale.rs`. I420 の平面ごとに、横 → 縦の順の面積平均(固定小数点). 重みは大きさごとに作っておく |
| 符号化 | `tsumami_engine::video::H264Encoder`(OpenH264、カメラ向けのリアルタイムの設定、ビットレート制御). B フレーム・先読みがないので 1 フレーム入れるとすぐ出る(目標を超えそうなフレームは捨てる). source のキーフレームで IDR にする(画質の間で GOP がそろう. LL-HLS のセグメントもそろう). 画質の Track にキーフレームを求められたときも IDR にする(捨てられたら次のフレームで) |
| 遅れ | 画質のスレッドには 2 枚まで. 溜まったら新しいフレームを渡さない(捨てたのが source のキーフレームなら、次を IDR にする) |
| 時刻 | 下の画質のフレームは、元のフレームの `pts`・`dts`・`arrival` をそのまま持つ(視聴で遅れを測れ、画質を切り替えても時間軸が同じ) |
| 情報 | IDR の SPS からプロファイル(`avc1.42c0..`)と SPS・PPS を `TrackInfo` に入れる. ビットレートは今の目標の値 |
| 変換の遅れ | 受け取りに届いてから、その画質のフレームができるまで(復号・縮小・符号化と待ち). 2 秒ごとに `Rendition::transcode`(API の `transcode`: `active`・`frames`・`fps`・`delay_ms`・`delay_max_ms`)に、10 秒ごとにログに出す |

## WHEP

`server/src/whep.rs`. 視聴者ごとに 1 つの WebRTC のセッション(`webrtc.rs` の共有の UDP ポート)で、選んだ画質の映像と Opus を送ります.

| メソッド | パス | 内容 |
|---|---|---|
| POST | `/whep/{stream}` | 本文は SDP の offer(受信だけの映像・音声). 視聴トークンは `Authorization: Bearer` か `?token=`、初めの画質は `?rendition=`(既定 `auto`). 答えは 201、本文は answer、`Location: /whep/{stream}/{session}`、`X-Tsumami-Session: {session}` |
| DELETE | `/whep/{stream}/{session}` | 視聴を終える |
| PATCH | `/whep/{stream}/{session}` | 405(断片の ICE には対応しない. サーバーは ICE-lite なので視聴者の候補は要らない) |
| GET | `/whep/{stream}/{session}/layer` | 視聴の様子 `{mode, current, pending, estimate_kbps, rtt_ms, delay_ms, delay_max_ms, frames, renditions: [{id, width, height, bitrate_kbps}]}` |
| POST | `/whep/{stream}/{session}/layer` | 本文 `{"rendition": "480p"}` か `{"rendition": "auto"}`. 答えは上と同じ |

- `{session}` は視聴ごとの推測できない乱数. この URL を知っていることを、終える・画質を変える権限とする
- 断ったとき: トークンがなく許されない 401、トークンが違う・取り消された・Webhook が断れば 403、配信していなければ 404、ない画質は 400. 終わったら Webhook `play_done`. 許可の期限(視聴トークン・Webhook の `expires_in_sec`)と、視聴の取り消し(API)で切る
- 画質の段の拡張(simulcast の `rid` など)は使わない. 標準の WHEP のクライアントは何も足さずに `auto` で見られ、画質を選ぶときだけ `layer` を使う

```mermaid
sequenceDiagram
  participant V as 視聴者(ブラウザ)
  participant W as WHEP(whep.rs)
  participant T as 画質の Track
  participant E as 作る側(受け取り・ABR)
  V->>W: POST /whep/main(offer)
  W-->>V: 201(answer、Location)
  V->>W: ICE・DTLS でつながる
  W->>T: subscribe・request_keyframe
  T-->>E: keyframe_requested(WHIP は PLI、ABR は IDR)
  E->>T: キーフレーム
  T->>W: フレーム
  W->>V: RTP(キーフレームから)
  Note over W: 帯域推定が下がった / 視聴者が選んだ
  W->>T: 切り替え先を subscribe・request_keyframe
  T->>W: 切り替え先のキーフレーム
  W->>V: ここから切り替え先を送る(RTP の時刻・連番は続く)
```

| 項目 | 内容 |
|---|---|
| 画質の選び方 | 視聴者ごとに `auto`(既定)か固定 |
| `auto` | str0m の帯域推定(TWCC. 初めは 1500kbps)の 8 割から音声を引いた量に収まる、いちばん上の画質を選ぶ(source が先頭、下の画質は高い順. 収まらなければいちばん下). ビットレートは source が測った値、下の画質は目標. ただし下の画質は上の画質より多くは使わないとみなす(動きの少ない映像では source が目標より小さい). source を測る前は 3000kbps とみなす |
| 上げ下げ | 下げるのは、今の画質が推定(の 10 割)から音声を引いた量にも収まらなくなったとき、すぐ(8 割に収まる画質へ). 上げるのは、上の画質が 8 割に収まる状態が 5 秒続いてから 1 段ずつ. 上げ下げの割合の差で、推定の揺れで行き来しないようにする. 推定には 1 つ上の画質が収まる量を「送りたい量」として伝え(`bwe().set_bitrate`)、そこまで探らせる |
| 切り替え | 切り替え先の Track にキーフレームを求め、届いたキーフレームから切り替える(それまでは今の画質を送る. 1 秒ごとに求め直す). source なら受け取りが配信する側に PLI を送る(500ms に 1 回まで)、下の画質なら ABR が IDR にする |
| 時刻 | RTP の時刻は配信の時間軸(`pts`)から作る. 下の画質は変換のぶん少し遅れて届くので、切り替えたときだけ、前に送った時刻より後になるようずらす量を決め直す(source に戻ると 0 に戻る. 同じ画質の中では B フレームの順の時刻のまま). SSRC・連番は str0m が続ける |
| 映像と音声の同期 | answer の映像と音声の `a=msid` を同じ stream id(視聴のセッションの ID)にする(ブラウザは同じ MediaStream の中でだけ映像と音声を同期する). str0m 0.26 は answer の `a=msid` を offer のものから取り(なければメディアごとに乱数)、後から変える API がないので、受け取る前の offer の各メディアに `a=msid:{session} {session}-{番号}` を入れる. RTCP の送信者レポートの時計(str0m の `write` の wallclock)は、届いた時刻ではなく `Stream::epoch + pts − 2 秒` にし、映像と音声で「RTP の時刻 ↔ 時計」の対応をそろえる(2 秒ずらすのは、B フレームなどで時計が今より後になると str0m がレポートを作れないため. 映像と音声で同じだけずらすので同期には影響しない) |
| 視聴者の PLI・FIR | 今の画質の Track に伝える(`request_keyframe`) |
| 遅れた視聴者 | Track の受け手が `Lagged` になったら、キーフレームを求め、次のキーフレームから続ける |
| 音声 | opus の Track をそのまま送る(RTMP の AAC は受け取りが Opus にする. 視聴者がいる間だけ動く) |
| PT | H.264 は packetization-mode=1 の Constrained Baseline(`42e0`)を優先して選ぶ. source が High などでもそのまま送る(ブラウザは SPS で復号する) |
| 遅れ | 受け取りに届いてから送り出すまで(`arrival` との差)を、10 秒ごとにログと `layer` の `delay_ms` に出す. 帯域推定・往復の時間もログに出す |
| 確認用の制限 | `[webrtc] send_limit`(アプリの `TSUMAMI_NET_LIMIT` と同じ書き方. 視聴を始めてからの秒)で、視聴者ごとの送信を絞れる(自動の切り替えを確かめるため) |

## 視聴ページ

`GET /watch/{stream}`(`?token=`)でプレーヤーのページ、`GET /web/watch.js` でその JS を配る(`server/src/web/`. 素の HTML・JS をサーバーに埋め込む).
ページには設定 `{stream, whep, hls}` を JSON で埋め込む(`hls` は `[hls]` が有効なら `/hls/{stream}/master.m3u8`、でなければ `null`).

```mermaid
flowchart TB
  O["ページを開く"] --> W{"WHEP で POST<br/>10 秒以内につながる?"}
  W -- "つながった" --> P["再生. 1 秒ごとに統計と layer"]
  W -- "配信していない" --> R["3 秒後にやり直す"] --> W
  W -- "2 回続けてだめ" --> H{"hls の URL がある?"}
  H -- "ある" --> N{"Safari で HTTPS<br/>(か MSE がない)?"}
  N -- "はい" --> NA["そのまま再生<br/>(video の src)"]
  N -- "いいえ" --> HJ["hls.js で再生<br/>(lowLatencyMode)"]
  H -- "ない" --> R
  P -- "接続が切れた" --> W
  NA & HJ -- "再生できない" --> R2["3 秒後に LL-HLS をやり直す"]
```

- 画質の選択: 「自動」と、`layer` の `renditions` の画質. 選ぶと `layer` に `POST` する
- 遅延の目安: `layer` の `delay_ms`(サーバーの中)+ 往復の半分(`candidate-pair` の `currentRoundTripTime`)+ ジッターバッファ(`inbound-rtp` の `jitterBufferDelay` / `jitterBufferEmittedCount` の 1 秒ごとの差)+ 復号(`totalDecodeTime`). 配信する側の取り込み・符号化・送信は入らない
- 低遅延: 受け手に `jitterBufferTarget = 0`(と `playoutDelayHint`)を頼む(対応しているブラウザだけ)
- 端末の時計(秒.ミリ秒)を表示する. アプリのテスト映像(`test-video`)の左上にも同じ形の時計が出るので、並べて撮ると glass-to-glass の遅延が分かる(同じ時計の端末どうし)
- 方式の選択(WHEP・LL-HLS)で手でも切り替えられる(試験用). `?mode=hls` で初めから LL-HLS にする. `?player=native`・`?player=hlsjs` で LL-HLS の再生のしかたを決める(試験用). ページを閉じるときは `DELETE` を送る(`keepalive`)
- LL-HLS: Safari(AVFoundation)は HTTP/2 でないと低遅延で再生しない(「Low Latency: Server must support http2 ECN and SACK」で普通の HLS になる)ので、そのまま再生するのは HTTPS のページの Safari と、MSE のないブラウザ(古い iPhone など)だけ. ほかは hls.js(`lowLatencyMode`. 使うときだけ `/web/hls.min.js` を読み込む). 画質は hls.js の `levels`(自動と固定. Safari のそのままの再生では選べない)
- LL-HLS の遅延の目安: 再生している位置の時刻(`EXT-X-PROGRAM-DATE-TIME` から. hls.js は `playingDate`、Safari は `getStartDate()`)と今の時刻の差. サーバーに届いてからの遅れで、配信する側の分は入らない(端末とサーバーの時計がそろっている前提)

hls.js は版を固定してファイルとして置き(`server/src/web/vendor/hls.js-1.7.4/`. 取得したバイト列のまま. `.gitattributes` で改行を変えない)、サーバーに埋め込んで配る.
ライセンスは Apache-2.0(同じフォルダの `LICENSE`. 視聴ページから `/web/hls.js-LICENSE.txt` で見られる).

| ファイル | 取得元 | SHA-256 |
|---|---|---|
| `hls.min.js` | npm の `hls.js@1.7.4`(`https://registry.npmjs.org/hls.js/-/hls.js-1.7.4.tgz` の `package/dist/hls.min.js`) | `cfc70cc9e9fc63d071919e087670abc760c8fd1bc889b88588026e4d22193bbe` |
| `LICENSE` | 同じ tgz の `package/LICENSE` | `ca8773cf798c7ed997d4dd7c8e23c348699f8d5b7462636694cc14de6cda12db` |
| (tgz) | npm の `dist.integrity` `sha512-3GlxGdPvT2YHvQYOt+yOzT/DEior/qJVNIylHA77kgeoBTdQQqi70GwefNEUmHQeNGyjC8U62+bruqW/Tpm+tg==` と一致することを確かめた | `e4ab3d5d13f7cca9ef241d098f39686e19fd451831ba07dc9943482fd5ff75c7` |

版を上げるときは、tgz の `dist.integrity` を確かめてから 2 つのファイルを置き換え、`web/mod.rs` の `include_str!` のパスとこの表を直す.
- トークンが URL に入るので、ページは `Referrer-Policy: no-referrer`

## LL-HLS

`server/src/hls/`. WHEP の予備. 映像と音声(AAC)を 1 つの fMP4(CMAF)に入れ、部分セグメント(約 200ms)とブロッキングの更新で遅れを小さくします.

| パス | 中身 |
|---|---|
| `/hls/{stream}/master.m3u8` | 画質ごとの `EXT-X-STREAM-INF`(`BANDWIDTH`・`CODECS`(`avc1.…,mp4a.40.2`)・`RESOLUTION`・`FRAME-RATE`). 並びは `Stream::renditions()` と同じ(source が先頭) |
| `/hls/{stream}/{rendition}/index.m3u8` | メディアプレイリスト. `_HLS_msn`・`_HLS_part` のブロッキングの更新 |
| `/hls/{stream}/{rendition}/init.mp4` | 初期化セグメント(`ftyp` + `moov`. 映像 `avc1`・音声 `mp4a`). 配信の途中で映像の SPS・PPS が変わったら `init-1.mp4`・`init-2.mp4`… を作る |
| `/hls/{stream}/{rendition}/{n}.{part}.m4s` | 部分セグメント(`moof` + `mdat` 1 つ. 映像と音声) |
| `/hls/{stream}/{rendition}/{n}.m4s` | セグメント(部分セグメントをつないだもの) |

```mermaid
flowchart LR
  T["画質の Track<br/>(source・480p など)"] --> C["時刻をフレームの間隔にそろえる"] --> F["Fragmenter<br/>(fmp4.rs)"]
  SRCK["source のキーフレーム"] --> CUT["セグメントの境目<br/>(ストリームで共通)"] --> SEG
  A["aac の Track"] --> F
  F -- "約 200ms ごと" --> SEG["セグメンター<br/>(segmenter.rs)<br/>直近 10 セグメント"]
  SEG --> PL["プレイリスト<br/>(playlist.rs)"]
  SEG --> M4S["init.mp4・m4s"]
  OP["opus の Track"] -- "WHIP: aac.rs<br/>(FFmpeg)" --> A
```

| 項目 | 内容 |
|---|---|
| セグメンター | 画質ごとに 1 つ(視聴者の数によらない). その画質へのはじめての要求で動き出し、要求が 15 秒来なければ止まる(Track の受け手もやめる). 下の画質は ABR が受け手のいる間だけ変換するので、LL-HLS で見ている画質だけ変換が動く |
| 始まり | 画質の Track にキーフレームを求め(WHIP は PLI、ABR は IDR)、フレームの間隔を 9 つ測ってから、次のキーフレームで最初のセグメントを始める(はじめのプレイリストまで 0.3〜0.7 秒. RTMP は次のキーフレームまで待つ) |
| 解像度が変わったとき | キーフレームの SPS・PPS が今の初期化セグメントと違ったら(配信の途中で解像度を変えた・ABR の段を作り直した)、そこでセグメントを閉じ、次の番号の初期化セグメントを作って新しいセグメントを始める. プレイリストはそのセグメントの前に `EXT-X-DISCONTINUITY` と `EXT-X-MAP` を置き、載せない古いセグメントの間の替わり目の数を `EXT-X-DISCONTINUITY-SEQUENCE` に書く. 初期化セグメントは、持っているセグメントが使うものだけ残す(捨てたものの要求は 404) |
| セグメントの境目 | source のキーフレームのうち、前の境目から `segment_sec` の半分以上たったもの(ストリームで共通). 各画質は「境目の時刻以上の最初の IDR」で切る(ABR は source のキーフレームで IDR にするので、画質の間で境目と `EXT-X-PROGRAM-DATE-TIME` がそろう. 視聴者の PLI による余分なキーフレームでは切らない). セグメントが `segment_sec` の 1.5 倍を超えたら source にキーフレームを求める |
| 部分セグメント | フレームの間隔の倍数で、`part_ms` に近い長さ(30fps なら 6 フレーム = 200ms. 25fps なら 5 フレーム). `PART-TARGET` は最初の部分セグメントのときに「フレームの数 × 間隔 × 1.06」(ミリ秒に切り上げ)と決め、`PART-HOLD-BACK` はその 3 倍. Safari は部分セグメントが `PART-TARGET` を超えるか、最後のもの以外が 85% 未満だとプレイリストを読まない |
| 時刻 | 配信する側の時刻は揺れる(アプリは取り込んだ時刻)ので、映像の復号時刻をフレームの間隔(初めは中央値、後は始めからの平均)の倍数に並べ直す. 実際の時刻と 1 フレーム以上ずれたら合わせ直す. フレームが抜けて部分セグメントが `PART-TARGET` を超えるときは、最後のフレームを短くする(次との間が少し空く). 時間軸は配信の時間軸のまま(`tfdt`)なので、画質を切り替えても続く |
| 音声 | aac の Track を、映像の部分セグメントの終わりより前のものまで同じ `moof` に入れる(映像は音声を待たない. 遅れた音声は次に入る). 音声の時刻はサンプル数で続け、部分セグメントの頭で 2 フレーム以上ずれていたら合わせ直す. 音声がない配信と、FFmpeg がなくて WHIP の Opus を AAC にできないときは映像だけ |
| プレイリスト | `EXT-X-VERSION:6`、`EXT-X-TARGETDURATION`(セグメントの長さを四捨五入した最大. 減らさない)、`EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=…`、`EXT-X-PART-INF`、`EXT-X-MAP`、セグメントごとの `EXT-X-PROGRAM-DATE-TIME`(配信の始まりの時刻 + 表示時刻)、直近 6 セグメント. `EXT-X-PART` は作っている途中のセグメントと直前の 2 つだけ. 最後に `EXT-X-PRELOAD-HINT:TYPE=PART`(配信が終わったら `EXT-X-ENDLIST`). デルタ更新(`_HLS_skip`)は使わない |
| ブロッキングの更新 | `_HLS_msn=M&_HLS_part=P` は部分セグメント M.P ができるまで、`_HLS_msn=M` だけならセグメント M ができるまで待つ(最大 `EXT-X-TARGETDURATION` の 3 倍. 過ぎたら 503). M が今のセグメントより 3 つ以上先なら 400、`_HLS_part` だけなら 400. パラメーターがなければ、部分セグメントが 1 つできるまで待つ(最大 10 秒) |
| 部分セグメントの要求 | あればすぐ返す. まだないもの(`EXT-X-PRELOAD-HINT` など)は、すぐできるもの(今のセグメントの 2 つ先まで・次のセグメントの頭)だけ、できるまで待つ. セグメントが部分セグメントの数より前で終わった・古すぎて消えた・先すぎるものは 404 |
| 視聴トークン | どの要求も `?token=` を確かめ、プレイリストの中の URI(`EXT-X-MAP`・部分セグメント・セグメント・ヒント・マスターの画質)にも同じ `?token=` を付ける. Webhook に要求ごとに問い合わせないよう、許可は 30 秒(と許可の期限の早い方)覚える(ストリームとトークン、なければ相手の IP ごと). 断ったとき: トークンがなく許されない 401、違う・Webhook が断った 403. `play_done` は送らない(HTTP の要求ごとなので、視聴の終わりが分からない) |
| HTTP | プレイリストは `Cache-Control: no-cache`、fMP4 は `max-age=60`. CORS は API と同じ `[api] cors_origins`. HTTPS のときは HTTP/2(ALPN `h2`)も話す(Safari の低遅延に要る) |
| 遅れ | 部分セグメントの最初のフレームが届いてから、部分セグメントができるまで(平均と最大)を画質ごとに 10 秒ごとにログに出す. 要求ごとの答えと待った時間は `tsumami_server::hls=debug` でログに出る |

### fMP4

`server/src/hls/fmp4.rs`(純 Rust. 録画と共有).

| 箱 | 内容 |
|---|---|
| `ftyp` | `iso6`(互換 `iso6`・`cmfc`・`isom`・`mp41`) |
| `moov` | `mvhd`(1000)、トラックごとの `trak`(`tkhd`・`mdhd`・`hdlr`・`vmhd`/`smhd`・`dref`・`stsd` と空の表)、`mvex`(`trex`. 録画は `mehd` も) |
| 映像 | トラック 1、90kHz、`avc1` + `avcC`(キーフレームの SPS・PPS から. High は 4:2:0・8 ビットとして拡張の欄も書く). サンプルは 4 バイトの長さ付き. AUD は落とし、SPS・PPS は残す |
| 音声 | トラック 2. AAC は `mp4a` + `esds`(AudioSpecificConfig)、時間の単位はサンプリングレート. Opus(録画だけ)は `Opus` + `dOps`(48kHz) |
| `moof` | `mfhd`(続き番号)、トラックごとの `traf`: `tfhd`(`default-base-is-moof`)、`tfdt`(版 1)、`trun`(データの位置・長さ・大きさ. 映像はフラグと表示時刻のずれも. キーフレームは「依存しない」、ほかは「同期点でない」) |
| `mdat` | 映像のサンプルの後に音声のサンプル |

### Opus → AAC

`server/src/hls/aac.rs`. WHIP の配信の音声(Opus)を LL-HLS の AAC にします.

```mermaid
flowchart LR
  O["opus の Track"] --> D["Opus を復号<br/>(Rust. 48kHz ステレオ)"] --> FF["FFmpeg(別プロセス)<br/>標準入力 f32le → aac → 標準出力 flv"] --> P["FLV の音声タグから<br/>AAC のフレームを取り出す"] --> A["aac の Track"]
```

- FFmpeg は `[hls] ffmpeg`、なければ `crates/deps` と同じ探し方(`TSUMAMI_FFMPEG` → Homebrew → PATH). アプリが配る LGPL の最小構成の FFmpeg(`tools/deps/build-ffmpeg.sh`)にある形式だけを使う(入力 `pcm_f32le`、符号化 `aac`、出力 `flv`. ADTS の muxer は入っていない)
- 配信の始まりに aac の Track の情報(`mp4a.40.2`・48kHz・2ch・AudioSpecificConfig)を入れておき、aac の Track の受け手(LL-HLS のセグメンター)がいる間だけ FFmpeg を動かす. いなくなって 3 秒たったら止める
- 時刻: FFmpeg に入れたサンプル数から決める. AAC の 1 フレーム目は符号化の先読みの 1024 サンプル分前. Opus の時刻が飛んだら 1 秒までは無音で埋め、それより大きい・戻ったら合わせ直す
- FFmpeg が見つからなければ起動時に警告し、WHIP の配信の LL-HLS は映像だけになる. RTMP の AAC はそのまま使う(FFmpeg は要らない)

## 録画

`server/src/record.rs`. 受けた配信(source の映像と、受けたままの音声)だけを fMP4 に書きます. 通話の中身は録りません.

```mermaid
sequenceDiagram
  participant E as 外部のサービス
  participant A as API
  participant R as 録画のタスク
  participant H as Hub(source・音声の Track)
  participant W as Webhook
  E->>A: POST /api/v1/streams/main/recordings
  A->>R: 始める(source にキーフレームを求める)
  A-->>E: 201 {id, state: recording}
  H->>R: キーフレームから映像・音声
  R->>R: init を書き、約 1 秒ごとに moof + mdat を書き足す
  E->>A: POST …/recordings/{id}/stop(か、配信の終わり・サーバーの終了・容量の上限)
  R->>R: 残りを書き、mehd に長さを書いて閉じる
  A-->>E: 録画の情報 {state: done, duration_sec, size}
  R-)W: recording_done {recording, file, duration_sec}
```

| 項目 | 内容 |
|---|---|
| 中身 | 映像は source の H.264 のまま(90kHz)、音声は WHIP なら Opus(48kHz)、RTMP なら AAC のまま. 時間軸の 0 は最初のキーフレームの復号時刻(その前の音声は捨てる). 映像と音声は配信の時間軸のまま並ぶ(ffprobe で始まりの差は 0.02 秒以内) |
| 書き方 | 約 1 秒ごとに `moof` + `mdat` を書き足す(途中で落ちても書けたところまで読める). 閉じるときに `mehd` に全体の長さ(ミリ秒)を書き、`fsync` する. 遅れて取りこぼしたら次のキーフレームから続ける(間が空く) |
| 終わり | API の停止・削除、配信の終わり、サーバーの終了(閉じ終えるまで最大 5 秒待ってから終わる)、容量の上限・ディスクの空き |
| 保存先 | `[recording] dir` に `<ID>.mp4` と情報の `<ID>.json`(ID は 16 文字の 16 進). 起動時に `.json` を読み直す(録画中のまま落ちたものは `interrupted`) |
| 上限 | `max_files`(本数. 超えたら新しい録画を 507 で断る)、`max_total_mb`(ファイルの合計. 超えたら新しい録画を断り、録画中のものは止める)、`min_free_mb`(保存先のディスクの空き. 既定 1024. 下回ったら新しい録画を断り、録画中のものは止める. 1 秒ごとに確かめる) |
| 自動の削除 | `keep_hours` を設定すると、終わってからその時間を過ぎた録画を消す(10 分ごと. 既定 0 は消さない). API で取り込んで消し忘れたもの・取り込みに失敗したものが溜まらないように |
| 形式 | fMP4 だけ(MKV は作らない. LL-HLS の組み立てを使え、FFmpeg が要らず、Opus もそのまま入る) |

録画の情報: `{id, stream, file, format: "mp4", state: "recording" | "done" | "failed" | "interrupted", started_at, ended_at, duration_sec, size, video(codec), audio(codec), reason}`.

## TURN

`crates/turn` の `server`. アプリの TURN クライアント(`crates/transport/src/turn.rs`)とメッセージの組み立て・認証の計算(`proto`)を共有し、`crates/transport` の TURN の結合テストもこのサーバーを使う.

```mermaid
sequenceDiagram
  participant C as クライアント
  participant T as TURN サーバー
  participant P as 相手(か、このサーバーの別の relay)
  C->>T: Allocate(認証なし)
  T-->>C: 401(realm、nonce)
  C->>T: Allocate(長期認証)
  T-->>C: relay のアドレス・寿命
  C->>T: CreatePermission / ChannelBind(相手)
  C->>T: Send indication / ChannelData
  T->>P: UDP(相手が別の relay なら直接渡す)
  P->>T: UDP
  T->>C: Data indication / ChannelData(許可のある相手だけ)
```

| 項目 | 内容 |
|---|---|
| クライアントとの間 | UDP(STUN と同じポート. Binding にも答える)・TCP・TLS(`[tls]` の証明書). TCP・TLS は接続が閉じたら割り当てを消す |
| 認証 | 長期認証. 固定のユーザー(`[turn.users]`)と、REST API の共有の秘密(`[turn] secrets`. ユーザー名 `<期限>:<名前>`、パスワード base64(HMAC-SHA1(秘密, ユーザー名)). coturn の `use-auth-secret` と同じ). 秘密は複数持てる(入れ替えの途中のため) |
| nonce | サーバーの鍵で署名した時刻とクライアントの IP. 状態を持たず、10 分で切れる(438 で新しいものを渡す) |
| 割り当て | relay は UDP. 寿命は既定 10 分・上限 `max_lifetime_sec`. 許可は 5 分、チャネルは 10 分(RFC 8656). 期限切れは 5 秒ごとに消す |
| 上限 | 割り当ての数(全体 `max_allocations`・ユーザーごと `max_allocations_per_user`)、割り当てごとの帯域(`max_kbps`. 両方向の合計のトークンバケット、超えた分は捨てる)、割り当てごとの許可(相手の IP. 256 個. 超えたら 508)、TCP・TLS の接続の数(`max_allocations` の 2 倍. 割り当てのない接続は 30 秒何も届かなければ切る) |
| 中継先の制限 | 0.0.0.0/8・リンクローカル(169.254/16. クラウドのメタデータ 169.254.169.254 を含む)・fe80::/10・fec0::/10・マルチキャスト・ブロードキャスト・240/4 はいつでも不可. ループバックは `allow_loopback_peers`(既定 不可. テスト用)、プライベート(10/8・172.16/12・192.168/16・100.64/10・192.0.0/24・198.18/15・fc00::/7)は `allow_private_peers`(既定 不可. LAN の中の相手と使うときだけ可にする). IPv6 に埋め込んだ IPv4(`::ffff:a.b.c.d`・`::a.b.c.d`・`64:ff9b::/96`・`2002::/16`)は中の IPv4 で決める. このサーバーの IP へは relay のポート(relay どうし)にだけ送り、ほかのポート(このサーバーの STUN・WebRTC・DNS など)には送らない |
| relay どうし | 相手がこのサーバーの別の割り当てなら、ソケットを通さず直接渡す(NAT の内側で外の IP を伝えているときの折り返しが要らない) |
| relay の IP | `relay_ip`(なければ待ち受けの IP、0.0.0.0 なら外への経路の IP). NAT の内側(クラウドなど)では `external_ip` に公開の IP を書く |

- API の `POST /api/v1/turn/credentials` で、ブラウザ(視聴ページ)や外部のサービスに渡す期限付きの認証情報を作れる
- アプリのホストモードの「ホストの TURN を参加者に配る」([04-network.md](04-network.md))は、このサーバーの共有の秘密を設定しても使える

## API

`/api/v1`. 本文は JSON. 誤りは `{"error": "理由"}`. 管理用のものは `Authorization: Bearer <管理トークン>` が要る(`[api] admin_tokens`. 空なら 403).
CORS は `[api] cors_origins`(既定 `*`. 認証はヘッダーなので Cookie は使わない).

| メソッド | パス | 認証 | 本文 / 答え | 状態 |
|---|---|---|---|---|
| GET | `/whip/{stream}/status` | ストリームキー | 配信する側の状態(上の「配信する側の状態」) | 動く |
| GET | `/health` | なし | `ok`(ヘルスチェック. `tsumami-server --health [URL]` でも確かめられる) | 動く |
| GET | `/api/v1/server` | 管理 | `{version, features, streams, rendezvous_online, turn: {allocations, relayed_packets, relayed_bytes, dropped_packets}, diagnostics: [{level: "warn" \| "info", message}]}`(`diagnostics` は起動時の自己診断) | 動く |
| GET | `/api/v1/streams` | 管理 | `{streams: [ストリームの状態]}` | 動く |
| GET | `/api/v1/streams/{name}` | 管理 | ストリームの状態. 配信していなければ 404 | 動く |
| POST | `/api/v1/streams/{name}/viewer-tokens` | 管理 | 本文 `{ttl_sec?, sub?}`(`Content-Type: application/json`. `ttl_sec` は 1 秒〜30 日、既定 `[viewer] token_ttl_sec`)→ `{token, expires_at, urls: {watch, whep, hls}, ice_servers}`. `ice_servers` はブラウザの `RTCPeerConnection` の `iceServers` にそのまま渡せる TURN(`[{urls, username, credential, expires_at}]`. `[turn] for_viewers` で共有の秘密があるときだけ. なければ空. ユーザー名に `sub` を入れる). ストリームが配信中でなくても発行できる | 動く |
| DELETE | `/api/v1/streams/{name}/viewers` | 管理 | 視聴の取り消し. クエリ `?sub=`(任意. その `sub` の視聴トークンだけ)→ `{revoked_before_ms, whep, hls}`. 下の「視聴の取り消し」. ストリームが配信中でなくてもよい. ストリーム名が不正なら 400 | 動く |
| POST | `/api/v1/streams/{name}/publish-tokens` | 管理 | ゲストの配信用トークンの発行(下の「ゲストの配信」). 本文 `{ttl_sec?, sub?}`(既定の期限 `[guest] token_ttl_sec`)→ 201 と `{token, expires_at, stream, whip_url, ice_servers}`. 前に発行したもの(そのストリームの)は使えなくなり、今そのストリームで配信中のゲストは切る. `[guest]` が無効なら 503、名前が接頭辞で始まらなければ 400 | 動く |
| DELETE | `/api/v1/streams/{name}/publish-tokens` | 管理 | ゲストの配信用トークンの取り消し. 発行したものをすべて使えなくし、今の配信を切る → `{revoked_before_ms, stopped}`(配信していなくてもよい) | 動く |
| POST | `/api/v1/turn/credentials` | 管理 | 本文 `{name?, ttl_sec?}` → `{urls, username, credential, expires_at}`(`urls` はブラウザの `RTCIceServer` にそのまま渡せる) | 動く |
| DELETE | `/api/v1/streams/{name}` | 管理 | 配信を切る → `{stopped}`(3 秒以内に消えたか). 配信していなければ 404 | 動く |
| POST | `/api/v1/streams/{name}/recordings` | 管理 | 本文 `{format?: "mp4"}`(なくてよい)→ 201 と録画の情報. 配信していなければ 404、録画中なら 409、上限なら 507、録画が無効なら 503 | 動く |
| GET | `/api/v1/streams/{name}/recordings` | 管理 | `{recordings: [録画の情報]}`(そのストリームのもの. 新しい順) | 動く |
| POST | `/api/v1/streams/{name}/recordings/{id}/stop` | 管理 | 止めて閉じるのを待つ(5 秒まで)→ 録画の情報 | 動く |
| GET | `/api/v1/recordings` | 管理 | `{recordings: [録画の情報]}`(すべて. 新しい順) | 動く |
| GET | `/api/v1/recordings/{id}` | 管理 | 録画の情報 | 動く |
| DELETE | `/api/v1/recordings/{id}` | 管理 | 消す(録画中なら止めてから)→ 録画の情報 | 動く |
| GET | `/api/v1/recordings/{id}/file` | 管理 | 録画のファイル(`video/mp4`、`Content-Disposition: attachment`. 録画中なら、その時点まで書けたもの) | 動く |

ストリームの状態:

| 項目 | 内容 |
|---|---|
| `id` | 配信ごとの ID(WHIP のリソースの URL と同じ) |
| `name` | ストリーム名(英数字と `-`・`_`・`.`、64 文字まで) |
| `ingest` | `whip`・`rtmp` |
| `remote_addr` | 配信している相手(送り元) |
| `started_at` | 始まった時刻(UNIX 時刻・秒) |
| `audio` | 受け取った音声の形式 `opus`・`aac`・`null` |
| `renditions` | `[{id, codec, width, height, fps, bitrate_kbps, sample_rate, channels, viewers, transcode?}]`(`viewers` はフレームを受け取っているもの(視聴・ABR・LL-HLS のセグメンター・録画)の数. `source` の fps・ビットレートは測った値、下の画質は目標. `transcode` は下の画質だけ: `{active, frames, fps, delay_ms, delay_max_ms}`(変換の遅れ. 直近 2 秒)) |
| `audio_tracks` | `[{format, source, codec, sample_rate, channels, bitrate_kbps, viewers}]`(`source` が false なら変換で作るもの) |
| `stats` | `{video_frames, keyframes, audio_frames, bytes, keyframe_interval_ms, gaps, loss_permille, lag_ms}`(受け取った数. 間隔は直前のキーフレームとの差. 後の 3 つは「受け取り」) |
| `viewers` | `{whep, hls}`(視聴者の数. `whep` は WHEP のセッションの数、`hls` は直近 30 秒に LL-HLS を読んだ視聴トークン(トークンなしなら IP)の数. `renditions[].viewers` と違い、ABR・セグメンター・録画は数えない) |

視聴の URL: `watch` は `{公開 URL}/watch/{stream}?token=…`、`whep` は `{公開 URL}/whep/{stream}`(トークンはヘッダー)、`hls` は `{公開 URL}/hls/{stream}/master.m3u8?token=…`.
公開 URL は `[http] public_url`、なければ要求の `Host`.

## Webhook

`[webhook] url` に `POST` する. 配信・視聴の許可を問い合わせ、終わったことを知らせる.

| ヘッダー | 内容 |
|---|---|
| `X-Tsumami-Event` | できごとの種類 |
| `X-Tsumami-Timestamp` | 送った時刻(UNIX 時刻・秒) |
| `X-Tsumami-Signature` | `v1=<hex(HMAC-SHA256(secret, "<時刻>.<本文>"))>` |

| `event` | いつ | 答え |
|---|---|---|
| `publish` | 配信を始めるとき(`[[streams]]` にない名前だけ) | 待つ |
| `publish_done` | 配信が終わったとき | 待たない |
| `play` | 視聴を始めるとき(視聴トークンがないときだけ) | 待つ |
| `play_done` | 視聴が終わったとき | 待たない |
| `recording_done` | 録画のファイルができたとき | 待たない |

本文: `{event, id, time, stream, protocol?, remote_addr?, key?(publish), token?(play), session?, recording?, file?, duration_sec?}`(`recording`・`file`・`duration_sec` は `recording_done`). `id` はできごとごとに違う(送り直しの見分け用).
LL-HLS は要求ごとに許可を確かめるので、`play` は許可を覚えていないときだけ問い合わせ、`play_done` は送らない.

許可の答え(2xx の JSON): `{"allow": true | false, "reason"?: "…", "expires_in_sec"?: 秒}`. `expires_in_sec` を過ぎたら配信・視聴を切る.
4xx は「断る」. 届かない・5xx・JSON が読めないときは `deny_on_error`(既定 断る)に従う. 待つ時間は `timeout_ms`(既定 3 秒).

受け手は、時刻のずれ(例 5 分以内)と署名を確かめる(`server/src/webhook.rs` の `verify` が参考の実装).

## 許可

`server/src/access.rs`. 受け取りと視聴はここに問い合わせる.

| | 決め方(上から順に) |
|---|---|
| 配信 | `[[streams]]` にある名前: キーが一致すれば許可、違えば拒否 → ゲストの接頭辞(`[guest] prefix`. 有効なときだけ)で始まる名前: 取り消されていない配信用トークンなら許可、違えば拒否(Webhook には問い合わせない) → Webhook があれば `publish` を問い合わせる → 拒否 |
| 視聴 | 視聴トークンがある: 正しく取り消されていなければ許可(期限はトークンの期限)、違えば拒否 → Webhook があれば `play` を問い合わせる → `require_token` なら拒否、でなければ許可 |

### 視聴トークン

`base64url(中身の JSON).base64url(HMAC-SHA256(token_secret, 1 つ目の部分))`. 中身は `{"s": ストリーム名, "exp": 期限の UNIX 時刻(秒), "iat_ms": 発行の UNIX 時刻(ミリ秒), "sub"?: 視聴者の名前など}`.
トークンそのものはサーバーに状態を持たない(取り消しだけを覚える). 外部のサービスは API で発行するか、同じ鍵で自分で作ってもよい.

| 項目 | 内容 |
|---|---|
| `iat_ms` | 発行した時刻(必須. ないトークンは 403). 取り消しに使う. 自分で作るときも入れる. 発行から `exp` までは 30 日まで(超えると 403) |
| `sub` | 視聴者の名前など. Webhook とログに出し、取り消しの単位にもなる(取り消しで一人ずつ切るなら、視聴者ごとに違う値を入れる) |

### 視聴の取り消し

`DELETE /api/v1/streams/{name}/viewers[?sub=…]`(管理). 配信をテスト中に戻したときなどに、発行済みの視聴トークンを期限の前に使えなくし、今の視聴を切る.

| 項目 | 内容 |
|---|---|
| トークン | 呼んだ時刻(`revoked_before_ms`)までに発行したトークン(`iat_ms` がそれ以前のもの. `sub` を指定したらその `sub` のもの)を、そのストリームでは以後使えなくする(403). その後に発行したトークンは使える. 別のストリームのトークンには効かない |
| 覚え方 | (ストリーム, `sub`)ごとに「この時刻までの発行は無効」をメモリに覚える. 覚えるのはトークンの期限の上限(30 日)の間だけ. サーバーを再起動すると消える(再起動の前に発行したトークンは、期限まで再び使える. 再起動したら取り消し直す) |
| WHEP | そのストリームの今の視聴を切る(`sub` を指定したら、その `sub` の視聴トークンで見ているものだけ). 切った数が `whep`. 終わりは `play_done` で知らせる |
| LL-HLS | そのストリームの許可の覚え(30 秒)を消し、次の要求から許可を確かめ直す(`sub` を指定したら、その `sub` の視聴トークンのものだけ). 消した数(視聴トークンごと、トークンなしは IP ごと)が `hls`. 覚えている許可も、要求ごとに取り消されていないかを確かめる |
| Webhook で許可した視聴 | トークンを使わないので、トークンの取り消しは効かない. `sub` を指定しないときは今の WHEP の視聴を切り、LL-HLS の許可の覚えも消すので、次の接続・要求では Webhook に `play` を問い合わせ直す(断るのは Webhook の側). `sub` を指定したときは切らない. トークンも Webhook もない視聴(`require_token = false`)も同じで、切ってもつなぎ直せる |
| 答え | `{"revoked_before_ms": 1764140000123, "whep": 2, "hls": 1}` |

### ゲストの配信

ブラウザーから参加するゲスト(Lounge のゲスト招待)が、WHIP で自分の映像と音声を送るためのもの. `[guest] enabled = true` のときだけ.
主催者のアプリは、そのストリームを視聴トークンの WHEP で受けて入力チャネルにする(docs/06-broadcast.md の「サーバーの配信を入力にする」).

```mermaid
sequenceDiagram
  participant O as Lounge
  participant S as tsumami-server
  participant G as ゲストのブラウザー
  participant A as 主催者のアプリ
  O->>S: POST /api/v1/streams/guest-xxx/publish-tokens(管理)
  S-->>O: token・whip_url・ice_servers
  O->>G: 招待のページに渡す
  G->>S: POST /whip/guest-xxx(Bearer 配信用トークン)
  A->>S: POST /whep/guest-xxx(Bearer 視聴トークン)
  S-->>A: 映像・音声
  O->>S: DELETE …/publish-tokens(招待の取り消し)
  S--xG: 配信を切る
```

| 項目 | 内容 |
|---|---|
| 配信用トークン | 視聴トークンと同じ形・同じ鍵(`[viewer] token_secret`)で、中身に `"k": "publish"` を入れたもの. 視聴には使えず、視聴トークンは配信に使えない(403) |
| 使えるストリーム | トークンの `s` と同じ名前で、`[guest] prefix`(既定 `guest-`)で始まるものだけ. 接頭辞の名前は配信用トークンでしか配信できない. `[[streams]]` の名前と接頭辞が重なる設定は起動時に断る |
| 期限 | WHIP の接続を始めるときだけ確かめる(つながった配信は期限で切らない. ゲストはつなぎ直すたびに発行し直す) |
| 同時に 1 本だけ | 発行すると、そのストリームに前に発行した配信用トークンはすべて使えなくなり(取り消しと同じ覚え方)、今の配信は切る. 同じ名前で送り続けている配信がほかにあれば 409(3 秒止まっていれば新しい方に替える) |
| 本数の上限 | 同時に配信できるゲストのストリームは `[guest] max_streams` まで. 超えた WHIP は 409. 数えるのと登録するのを Hub の同じロックの中で行う(`Hub::publish_limited`)ので、同時に来ても超えない |
| 許可と取り消しが重なったとき | 許可を確かめてから登録するまでの間に発行し直し・取り消しがあれば、登録した後にもう一度取り消しを確かめて断る(403) |
| 取り消し | `DELETE /api/v1/streams/{name}/publish-tokens`. 覚え方は視聴の取り消しと同じ(メモリだけ. 再起動で消える) |
| 視聴 | ゲストのストリームも普通のストリームと同じ(視聴トークン・WHEP・LL-HLS・ABR・録画) |

## 設定

`tsumami-server --config server.toml`(環境変数 `TSUMAMI_SERVER_CONFIG` でもよい). ファイルがなければ既定値(ランデブーと STUN だけ. これまでの補助サーバーと同じ).
環境変数 `TSUMAMI_SERVER_<節>__<項目>` で上書きする(例 `TSUMAMI_SERVER_TURN__ENABLED=true`、`TSUMAMI_SERVER_API__ADMIN_TOKENS='["…"]'`). 値は TOML の値として読み、読めないか型が合わなければ文字列.
`--listen`・`--stun` はそれより優先する. `--check` で設定を確かめ、自己診断を出して終わる. 知らない項目や矛盾した設定(TURN に認証がない、証明書がないのに TLS など)は起動時に断る.

| 節 | 項目 | 既定 | 内容 |
|---|---|---|---|
| `log` | `level` | `info,str0m=warn` | ログの細かさ(`RUST_LOG` が優先) |
| `http` | `listen` | `0.0.0.0:7700` | HTTP の待ち受け |
| | `tls` | `false` | `[tls]` の証明書で HTTPS(WSS)にする |
| | `public_url` | 空 | 外から見た URL. 視聴 URL・TURN の URL に使う |
| | `trusted_proxies` | なし | 信頼するリバースプロキシ(IP か CIDR. 例 `["127.0.0.1", "::1"]`). ここから来た要求だけ `Forwarded`・`X-Forwarded-For` で相手のアドレスを決める(下の「配備」) |
| `tls` | `cert`・`key` | なし | PEM のファイル(証明書のチェーン・秘密鍵). HTTPS と TURN の TLS で共有. SIGHUP か、ファイルの更新時刻が変わると(1 分ごとに確かめる)読み直す. 先頭の証明書の期限まで 14 日を切ると、読んだときと 1 日ごとにログで警告する(自己診断・`--check` も) |
| `rendezvous` | `enabled` | `true` | ランデブー(`/ws`) |
| `stun` | `enabled` | `true` | STUN |
| | `listen` | `0.0.0.0:3478` | STUN(と TURN の UDP)の待ち受け |
| `turn` | `enabled` | `false` | TURN(`[stun]` が要る) |
| | `realm` | `tsumami` | |
| | `tcp_listen` | `0.0.0.0:3478` | 空なら TCP を使わない |
| | `tls_listen` | 空 | 例 `0.0.0.0:5349`. `[tls]` が要る |
| | `relay_ip`・`external_ip` | 空 | relay を開く IP・相手に伝える IP |
| | `port_min`・`port_max` | `49152`・`65535` | relay のポートの範囲 |
| | `users` | なし | `[turn.users]` にユーザー名 = パスワード |
| | `secrets` | なし | REST API の共有の秘密 |
| | `max_allocations`・`max_allocations_per_user` | `1000`・`10` | 割り当ての数の上限 |
| | `max_kbps` | `0` | 割り当てごとの帯域の上限(0 なら無制限) |
| | `max_lifetime_sec` | `3600` | 割り当ての寿命の上限 |
| | `allow_private_peers`・`allow_loopback_peers` | `false`・`false` | 中継先の制限(上の「TURN」. LAN の中の相手と使うなら `allow_private_peers = true`) |
| | `credential_ttl_sec` | `86400` | API で発行する認証情報の期限 |
| | `for_viewers` | `true` | 視聴トークンの発行(`ice_servers`)と、正しい視聴トークン付きの視聴ページで、ブラウザの WHEP 用の TURN の認証情報を渡す(`secrets` があるときだけ. 期限は視聴トークンと同じ. 1 分以上) |
| `api` | `enabled` | `true` | |
| | `admin_tokens` | なし | 管理トークン(32 バイト以上の乱数を勧める) |
| | `cors_origins` | `["*"]` | |
| `webhook` | `url`・`secret` | 空 | 送り先と署名の鍵 |
| | `timeout_ms` | `3000` | |
| | `deny_on_error` | `true` | |
| `viewer` | `token_secret` | 空 | 視聴トークンの鍵 |
| | `require_token` | `false` | |
| | `token_ttl_sec` | `3600` | API で発行するときの既定の期限 |
| `webrtc` | `enabled` | `false` | WebRTC のメディアの UDP と WHIP・WHEP |
| | `udp_listen` | `0.0.0.0:7701` | 全セッションで共有する UDP の待ち受け |
| | `public_ip` | 空 | 候補に載せる IP. 空なら待ち受けの IP(0.0.0.0 なら外への経路の IP). NAT の内側では公開の IP |
| | `send_limit` | 空 | 確認用. WHEP の視聴者ごとの送信を絞る(`<kbps>[,loss=<%>][,from=<秒>][,to=<秒>]`. 秒は視聴を始めてから) |
| | `max_sessions` | `1000` | WebRTC のセッション(WHIP と WHEP の合計)の数の上限. 超えたら 503. WHEP(視聴)は 9 割までで、残りは配信(WHIP)のために空けておく |
| `abr` | `enabled` | `true` | 下の画質を作る(受け取りが有効なとき) |
| | `renditions` | 720p 2500・480p 1200・360p 600 | `[[abr.renditions]]` に `height`(偶数)・`kbps`. source の高さ未満の段だけ作る |
| `rtmp` | `enabled` | `false` | RTMP の受け取り |
| | `listen` | `0.0.0.0:1935` | |
| `hls` | `enabled` | `true` | LL-HLS(受け取りが有効なとき) |
| | `part_ms` | `200` | 部分セグメントの長さの目安(50〜2000. `PART-TARGET` はフレームの数 × 間隔 × 1.06) |
| | `segment_sec` | `2` | セグメントの長さの目安(1〜10. source のキーフレームのうち、前の境目からこの半分以上たったものを境目にする) |
| | `ffmpeg` | 空 | Opus を AAC にする FFmpeg. 空なら `crates/deps` の探し方 |
| | `aac_kbps` | `128` | Opus から作る AAC のビットレート |
| | `ffmpeg_download_dir` | 空 | FFmpeg が見つからないとき、アプリと同じ配布物(`crates/deps` の署名付きのマニフェスト)を `<この場所>/deps/ffmpeg/` にダウンロードする. 空ならしない |
| `recording` | `enabled` | `false` | 録画(受け取りが有効なとき) |
| | `dir` | `recordings` | 保存先(相対ならサーバーを起動したフォルダから. なければ作る) |
| | `max_total_mb` | `0` | 録画のファイルの合計の上限(0 なら無制限) |
| | `max_files` | `0` | 録画の本数の上限(0 なら無制限) |
| | `min_free_mb` | `1024` | 保存先のディスクに残す空き(0 なら見ない) |
| | `keep_hours` | `0` | 終わった録画を残す時間(0 なら自動では消さない) |
| `guest` | `enabled` | `false` | ゲストの配信(上の「ゲストの配信」. `[viewer] token_secret` が要る) |
| | `prefix` | `guest-` | ゲストのストリーム名の接頭辞(英数字と `-`・`_`・`.`、32 文字まで) |
| | `max_streams` | `4` | 同時に配信できるゲストのストリームの数 |
| | `token_ttl_sec` | `600` | 配信用トークンの既定の期限(秒. 確かめるのは配信を始めるときだけ) |
| `streams` | `[[streams]]` の `name`・`key` | なし | 固定のストリームキー |

受け取りを有効にしても `[[streams]]` も Webhook もなければ、配信は受け取れない(起動時に警告する).

```toml
# 例: LAN で試す
[http]
listen = "0.0.0.0:7700"
public_url = "http://192.168.1.10:7700"

[turn]
enabled = true
relay_ip = "192.168.1.10"
port_min = 50000
port_max = 50999
secrets = ["<長い乱数>"]
# LAN の中の相手へ中継する(公開のサーバーでは書かない)
allow_private_peers = true

[api]
admin_tokens = ["<長い乱数>"]

[viewer]
token_secret = "<長い乱数>"

[webrtc]
enabled = true

[rtmp]
enabled = true

[recording]
enabled = true
dir = "/var/lib/tsumami/recordings"
max_total_mb = 20000

[[streams]]
name = "main"
key = "<長い乱数>"
```

## ポート

ファイアウォールで開けるもの(受ける向き). 使わない機能のポートは開けない.

| ポート | 用途 | 開けるとき |
|---|---|---|
| 7700/tcp | HTTP(S): ランデブー(`/ws`)・API・WHIP・WHEP・LL-HLS・視聴ページ. HTTPS では HTTP/2 も | いつも(リバースプロキシの後ろなら開けず、プロキシの 443/tcp・80/tcp を開ける) |
| 7701/udp | WebRTC のメディア(WHIP・WHEP. 全セッションで共有) | `[webrtc]` |
| 3478/udp | STUN・TURN | `[stun]`・`[turn]` |
| 3478/tcp | TURN(TCP) | `[turn] tcp_listen` |
| 5349/tcp | TURN(TLS) | `[turn] tls_listen` |
| `port_min`〜`port_max`/udp | TURN の relay(既定 49152〜65535. 割り当ての上限と同じくらいの数に狭めるとよい) | `[turn]` |
| 1935/tcp | RTMP | `[rtmp]` |

ランデブーの WebSocket と API などは同じ HTTP のポートに相乗りする(公開するポートと証明書を 1 つにするため. リバースプロキシの後ろでも 1 つの転送で済む).
UDP(WebRTC のメディア・STUN・TURN)と RTMP はリバースプロキシを通さず、サーバーが直接受ける.

## セキュリティ

| もの | 扱い |
|---|---|
| ストリームキー | 配信の認証. 比べるときは内容によらない時間で比べる. ログには出さない(ストリーム名だけ). Webhook の `publish` には渡すので、Webhook は HTTPS にする |
| 管理トークン | `Authorization: Bearer` だけで受け取る(URL には入れない). 内容によらない時間で比べる. 複数持てる(入れ替えのため). 空のもの(と TURN の空の秘密・パスワード)は起動時に断る |
| 視聴トークン | ストリーム名・期限・発行時刻に署名. プレイヤーがヘッダーを付けられない LL-HLS・視聴ページでは URL に入るので、期限は短くする(LL-HLS はプレイリストの中の URI にも付く). 期限の前に使えなくするには視聴の取り消し(API) |
| 録画 | ファイルの名前はサーバーが作る ID だけ(要求の文字列をパスに使わない). 一覧・ダウンロード・削除は管理トークンが要る |
| Webhook の署名 | 時刻と本文に HMAC-SHA256. 受け手は時刻のずれと署名を確かめ、`id` で送り直しを見分ける |
| TURN | 認証なしでは割り当てない. プライベート・ループバックへの中継は既定で不可、リンクローカル(クラウドのメタデータ)などはいつでも不可、このサーバーの IP へは relay のポートにだけ(上の「TURN」). 割り当ての数・帯域・接続の数の上限 |
| 認証の前の資源 | 認証の前の要求で、メモリ・スレッドを使い切らせない: HTTP の本文は 2MB まで(axum の既定). WebRTC のセッションは `[webrtc] max_sessions` まで(セッションごとに覚える相手のアドレスは 16 まで). LL-HLS の許可の覚え・視聴者の数えはそれぞれ 1 万まで(いっぱいなら覚えない)、視聴トークンは 4KB まで. RTMP は配信を許可するまで、メッセージ 64KB まで・チャンクストリーム 64 本まで・30 秒まで(許可の後もメッセージは 16MB まで、AMF のコマンドは 64KB まで). Webhook の同時の問い合わせは 32 まで(空きを `timeout_ms` 待って、なければ `deny_on_error` によらず断る). 視聴の問い合わせは 24 までで、空きがなければ待たずに断る(配信の問い合わせの分を残す). WHEP・LL-HLS は、配信していないストリームなら Webhook に問い合わせずに 404 を返す. RTMP の接続は全体で 256・相手の IP ごとに 8(IPv6 は /64 ごと)まで. 総当たりの数えの表(1 万)がいっぱいなら、いちばん古いものを消して数える |
| ランデブー | WebSocket のメッセージは 256KB まで. 認証(Hello・Auth)は 10 秒まで. 送信待ちは 256 まで(読まない相手の分は捨てる). 1 人あたり、ルームは 16 まで(名前は 128 バイトまで)、オンライン状態を見る相手は 1024 まで、招待コードは 16 まで(超えたら古いものから消す. 全体で 10 万まで). 接続は全体で 4096・IP ごとに 32 まで(超えたら 503). 認証のあと 60 秒何も届かなければ切る(アプリは 25 秒ごとに Ping を送る). 招待コードを作る・使うのは IP ごとに 1 分 10 回まで |
| HTTP のヘッダー | どの答えにも `X-Content-Type-Options: nosniff`. 視聴ページは `Referrer-Policy: no-referrer`(URL の視聴トークンを外に送らない)、設定は `<script type="application/json">` に `<` を逃がして埋め込む(ストリーム名は英数字と `-`・`_`・`.` だけ) |
| TLS | 公開のサーバーでは `[tls]` で HTTPS(WSS)と TURN の TLS にする(リバースプロキシで終端してもよい) |
| 通話 | P2P の中身はサーバーに見せない. TURN は暗号化されたパケットを中継するだけ. 録画は受け取った配信だけ |

## 配備

見本は `server/deploy/`. 秘密の値はリポジトリに置かず、`openssl rand -base64 32` で作って設定ファイルに書く(設定ファイルは `root:tsumami` の `640`).

| ファイル | 内容 |
|---|---|
| `tsumami-server.service` | systemd のユニット. 専用ユーザー `tsumami`、書けるのは `/var/lib/tsumami` だけ(`ProtectSystem=strict`・`ReadWritePaths`・`StateDirectory`)、`LimitNOFILE=65536`、落ちたら 3 秒後に起動し直す、`systemctl reload` で SIGHUP(証明書の読み直し) |
| `server-lan.toml` | LAN で試す設定(LAN の IP・relay の範囲 50000〜50999・Webhook はコメント) |
| `server-public.toml` | 公開 IP の設定(リバースプロキシで TLS を終端し、`listen` は `127.0.0.1`、`trusted_proxies`、`allow_private_peers = false`、`require_token`) |
| `Dockerfile` | 3 段: Rust のビルド → FFmpeg(`tools/deps/build-ffmpeg.sh` で、アプリと同じ LGPL の最小構成. ライセンスと README も入れる)→ `debian:bookworm-slim` に uid 10001 の `tsumami` で入れる. `TSUMAMI_FFMPEG` で FFmpeg を指す. `HEALTHCHECK` は `tsumami-server --health` |
| `Dockerfile.dockerignore` | ビルドに送らないもの(`target`・`node_modules`・実際の設定) |
| `docker-compose.yml` | `network_mode: host`(既定)と、ポートの公開に替えるときの書き方. `--profile proxy` で Caddy も動かす |
| `Caddyfile`・`nginx.conf` | リバースプロキシ |
| `certbot-deploy-hook.sh` | Let's Encrypt の証明書を `/etc/tsumami/tls/` に写し(秘密鍵を `tsumami` のグループで読めるように)、`systemctl reload tsumami-server` |

```mermaid
flowchart LR
  subgraph NET["インターネット"]
    B["ブラウザ・アプリ"]
  end
  subgraph VPS["サーバー"]
    P["リバースプロキシ<br/>Caddy / nginx<br/>443/tcp(HTTP/2)"]
    T["tsumami-server<br/>127.0.0.1:7700"]
  end
  B -- "HTTPS・WSS<br/>/ws・/api・/whip・/whep・/hls・/watch" --> P
  P -- "HTTP + X-Forwarded-For" --> T
  B -- "UDP 7701(WebRTC)<br/>3478 udp/tcp・5349(TURN)<br/>relay の範囲・1935(RTMP)" --> T
```

### TLS

| 形 | 設定 | 証明書の更新 |
|---|---|---|
| リバースプロキシで終端(勧める) | サーバーは `[http] listen = "127.0.0.1:7700"`・`tls = false`・`trusted_proxies`. プロキシは HTTP/2 で受ける(Safari の LL-HLS の低遅延に要る) | プロキシが行う(Caddy は自動、nginx は certbot) |
| サーバー自身で終端 | `[http] tls = true`、`[tls] cert`・`key`(HTTP/2 は ALPN `h2`). 443 で受けるならユニットの `CAP_NET_BIND_SERVICE` を有効にする | ファイルを置き換えて `systemctl reload`(SIGHUP). 1 分ごとに更新時刻も見ているので、置き換えるだけでもよい. 読めなければ前の証明書のまま(警告を出す) |

TURN の TLS(5349)はプロキシを通らないので、どちらの形でも `[tls]` に証明書を置く(`certbot-deploy-hook.sh`). HTTPS と TURN の TLS は同じ証明書を共有し、読み直しも同時.

リバースプロキシに要ること(見本はすべて満たす):

| 項目 | 理由 |
|---|---|
| HTTP/2 で受ける | Safari の LL-HLS の低遅延 |
| 溜めない(nginx `proxy_buffering off`・`proxy_request_buffering off`、Caddy `flush_interval -1`) | ブロッキングの更新・部分セグメントをすぐ返す |
| 長いタイムアウト(1 時間) | ブロッキングの更新(最大 `TARGETDURATION` の 3 倍)・WebSocket・録画のダウンロード |
| WebSocket(`Upgrade`・`Connection`) | ランデブー(`/ws`) |
| パスとクエリをそのまま | `?token=`・`_HLS_msn`・`_HLS_part`(nginx は `proxy_pass` に URI を書かない) |
| `Host` をそのまま | `public_url` がないときの視聴 URL |
| `X-Forwarded-For` に相手のアドレスを足す | 下の「相手のアドレス」 |

### 相手のアドレス(Forwarded・X-Forwarded-For)

`server/src/forwarded.rs`. リバースプロキシの後ろでは、直接の相手はプロキシになる. `[http] trusted_proxies` から来た要求だけ `X-Forwarded-For` を読み、**右から見て最初の、信頼するプロキシでないアドレス**を相手とする
(左の方は相手が自由に書けるので使わない. すべて信頼するプロキシなら左端). 設定がなければヘッダーは読まない.

- HTTP のルーター全体に掛け、`ConnectInfo` を入れ直すので、ランデブーの「外から見たアドレス」・WHIP・WHEP・LL-HLS(トークンなしの視聴の許可を相手の IP ごとに覚える)・Webhook の `remote_addr` がそのまま相手のアドレスになる. ポートは分からないので 0
- 値は `1.2.3.4`・`1.2.3.4:5678`・`[2001:db8::1]:80` を読む. 読めない値(`unknown` など)があればそこで止め、それより右で決まった相手(なければ直接の相手)を使う
- `Forwarded`(RFC 7239)があれば `X-Forwarded-For` より先に読む. 要素ごとの `for=`(`for=192.0.2.60;proto=https`・`for="[2001:db8::1]:4711"`)を同じ決まりで見る. `for=` のない要素・隠した名前(`_hidden`・`unknown`)はそこで止める
- `X-Real-IP` は読まない

### 自己診断とヘルスチェック

`server/src/diag.rs`. 起動時(と `--check`)に、動くが意図と違いそうな設定をログに出す(`自己診断: …`). API の `GET /api/v1/server` の `diagnostics` でも返す.

| 見るもの | 出すとき |
|---|---|
| WebRTC の候補・TURN の relay の IP | LAN の中のアドレス(プライベート・ループバック・リンクローカル・CGNAT・ULA). `public_url` が LAN の IP なら LAN 向けとみなして知らせるだけ(info) |
| 公開の TURN | `allow_private_peers = true`、relay のポートの数が割り当ての上限より少ない |
| LAN の TURN | relay の IP が LAN の中のアドレスで `allow_private_peers = false`(LAN の中の相手へは中継しない. 知らせるだけ(info)) |
| FFmpeg | 見つからない(WHIP の配信の LL-HLS が音声なしになる). `ffmpeg_download_dir` があれば出さない |
| 録画 | 保存先に書けない(あれば試しにファイルを作って消す. まだなければ作らずに知らせるだけ(info). 途中がファイルなら警告)、容量の上限がない、ディスクの空きが `min_free_mb` より少ない |
| 証明書 | `[tls] cert` の期限が切れている・14 日を切った(警告). それ以外は残りの日数を知らせる(info) |
| TLS | 公開のアドレスで HTTP のまま(`public_url` も https でない) |
| リバースプロキシ | このサーバーは HTTP で、`public_url` が https か `listen` がループバックなのに `trusted_proxies` がない. 動いている間も、`X-Forwarded-For`・`Forwarded` の付いた要求が `trusted_proxies` にない LAN のアドレス(Docker のブリッジなど)から来たら、最初の 1 回だけログに警告を出し、以後は `diagnostics` にも載せる |
| 秘密の値 | 管理トークン・TURN の秘密・視聴トークンの鍵・Webhook の鍵・ストリームキーが 32 文字未満 |
| ゲストの配信 | `[guest] enabled` で WHIP(`[webrtc] enabled`)が無効・管理トークンがない(警告). 有効なら接頭辞・本数・既定の期限を知らせる(info) |

ヘルスチェックは `GET /health`(`ok`). Docker の `HEALTHCHECK` などでは `tsumami-server --health [URL]`(既定 `http://127.0.0.1:7700/health`. 答えが `ok` なら終了コード 0. HTTPS で待ち受けるときは URL を替える).

### FFmpeg

LL-HLS の Opus → AAC だけに使う(RTMP の AAC・録画・WHEP には要らない). 用意のしかた:

| 形 | やり方 |
|---|---|
| Docker | イメージに入っている(アプリと同じ LGPL の最小構成を `build-ffmpeg.sh` で作る. ディストリビューションの FFmpeg は GPL の部品と多くのライブラリを含むので使わない) |
| systemd | `[hls] ffmpeg` に場所を書くか、`[hls] ffmpeg_download_dir = "/var/lib/tsumami"` でアプリと同じ配布物を起動時にダウンロードする(署名とハッシュを確かめる. 配布物の公開が済んでから). ディストリビューションの `ffmpeg` を PATH に置いても動く |

### Docker の注意

- ネットワークは `network_mode: host`(Linux). TURN の relay はポートを範囲で使い、ポートの公開で多くの UDP ポートを割り当てると docker-proxy と iptables の規則が増えて遅い. また、ホストの IP がそのまま WebRTC の候補・relay の IP になる
- ポートの公開にするときは、relay の範囲(`port_min`〜`port_max`)を狭くして同じ範囲を公開し、`[webrtc] public_ip` と `[turn] external_ip` にホストの IP を書く(コンテナの中の IP が相手に伝わらないように)
- 録画・ダウンロードした FFmpeg はボリューム(`/var/lib/tsumami`)に置く. 設定と証明書は読み取り専用で渡す(コンテナのユーザーは uid 10001 なので、読めるように権限を合わせる)

### VPS での手順

公開 IP の VPS に置くときの手順. `live.example.com`・`203.0.113.10` は自分のものに替える. ドメインがないときは 2・7 を飛ばし、下の「ドメインがないとき」の形にする.

| 段 | やること | 確かめ方 |
|---|---|---|
| 1. 用意 | Ubuntu 24.04 などの VPS(2 コア以上. ABR の変換は 1080p の source で 3 段すべてを見ているとき約 1.4 コア. 下の「公開 IP での試験」)、公開 IP、ドメイン. ログインは公開鍵だけにし、sudo を使うならパスワードなしにしておく(クラウドの初期設定のスクリプトなどで) | `ssh` で入れる |
| 2. DNS | `live.example.com` の A(と AAAA)を VPS の IP に向ける | `dig +short live.example.com` |
| 3. ファイアウォール | 上の「ポート」の表を開ける(リバースプロキシなら 80・443/tcp も. 7700 は開けない). クラウドのパケットフィルタ(セキュリティグループ)も. ステートレスなもの(戻りの通信を自動で通さないもの)は下の注意 | 外から `nc -vz`・`curl …/health`、TURN の TLS は `openssl s_client -connect <IP>:5349` |
| 4. サーバー | 小さい VPS の上でビルドしない(Opus・OpenH264 の C/C++ のビルドに時間とメモリが要る). 同じ OS・CPU(Ubuntu 24.04・x86_64)の別の機械で `cargo build --release -p tsumami-server` し、`scp` で `/usr/local/bin` に置く(要るのは glibc と libstdc++ だけ). `tsumami-server.service` をユニットの先頭の手順で入れる. Docker なら `docker compose … up -d --build` | `ldd /usr/local/bin/tsumami-server` |
| 5. FFmpeg | `tools/deps/build-ffmpeg.sh` の Linux x86_64 版(アプリと同じ LGPL の最小構成. GnuTLS を使い、Ubuntu には最初から入っている)を `/usr/local/lib/tsumami/ffmpeg/ffmpeg` に、`LICENSE.txt`・`README.txt` と一緒に置き、`[hls] ffmpeg` に書く. ディストリビューションの `ffmpeg` は使わない(GPL の部品を含む) | 起動時のログ `LL-HLS: Opus を AAC にする FFmpeg: …` |
| 6. 設定 | `server-public.toml` を `/etc/tsumami/server.toml` に写し、ドメイン・IP・秘密の値を書く. 秘密の値はサーバーの上で `openssl rand -base64 32`(ストリームキーは URL に入るので `openssl rand -hex 24`)で作り、root だけが読めるファイル(例 `/etc/tsumami/secrets.env`、`600`)に控えて設定に埋める. 公開 IP が NIC に直接付く VPS は `relay_ip`・`[webrtc] public_ip` に公開の IP. NAT の内側の VPS(クラウドの多く)は `relay_ip` に内側の IP、`external_ip`・`[webrtc] public_ip` に公開の IP | `tsumami-server --check --config /etc/tsumami/server.toml`. 録画の保存先 `/var/lib/tsumami` はユニットの起動時に作られるので、初めての `--check` では「まだありません」(info)と出る. 起動後に API の `diagnostics` で確かめる |
| 7. 証明書 | Caddy なら自動. nginx なら `certbot --nginx -d live.example.com`. TURN の TLS 用に `certbot-deploy-hook.sh` を deploy hook に置き、初回は手で実行 | `curl -sI https://live.example.com/health`、`openssl s_client -connect live.example.com:5349` |
| 8. 起動 | `systemctl enable --now tsumami-server`、リバースプロキシを起動 | ログに `自己診断: 問題はありません`(ドメインがないときは HTTP の警告だけ)、`curl …/health` が `ok`、`systemd-analyze security tsumami-server` |
| 9. 配信 | アプリの配信の送り先に `https://live.example.com/whip/main` とストリームキー、OBS は `rtmp://live.example.com:1935/live` と `main?key=…` | API の `GET /api/v1/streams` |
| 10. 視聴 | API の `POST /api/v1/streams/main/viewer-tokens` の `urls.watch` を、LAN の外の端末(携帯の回線など)のブラウザで開く. WHEP と `?mode=hls`、Safari(HTTPS なのでそのまま再生の LL-HLS) | 視聴ページの遅延の目安、glass-to-glass |
| 11. TURN | `POST /api/v1/turn/credentials` の値をアプリの TURN の設定(`relay_only`)に入れ、別のネットワークの 2 台で通話する | API の `turn.relayed_bytes` が増える |
| 12. 相手のアドレス | 視聴・配信のログと Webhook の `remote_addr` がプロキシ(127.0.0.1)でなく相手の IP | ログ |

ステートレスなパケットフィルタ(クラウドのパケットフィルタの一部など. 受ける向きの規則だけを見て、返事かどうかを区別しない)の注意:

| 開けるもの | 理由 |
|---|---|
| 上の「ポート」の表(受ける向き) | |
| 戻りの通信 tcp・udp 32768〜61000 | サーバーから始めた通信(DNS・NTP・`apt`・Webhook・FFmpeg のダウンロード)の返事は、Linux のエフェメラルポート(`sysctl net.ipv4.ip_local_port_range`. 既定 32768〜60999)に届く. 閉じると名前解決もできない |
| icmp・fragment | 経路の MTU の発見、分割された UDP(大きな DTLS の handshake など) |

- TURN の relay の範囲(例 49152〜50151)はエフェメラルポートの範囲と重なってもよい(どちらも開いている. 規則の数を減らせる)
- WebRTC のメディア(7701/udp)・STUN・TURN の返事は、サーバーが受けたポートから送るので、受ける向きの規則だけで通る

ドメインがないとき(IP だけで試すとき):

- `[http] listen = "0.0.0.0:7700"`・`public_url = "http://<IP>:7700"`、`trusted_proxies` は書かない. HTTP は平文なので、自己診断が警告を出す(ストリームキー・トークンが平文で流れる). 試験だけにする. アプリは `TSUMAMI_ALLOW_PLAIN_HTTP=1` で起動する(ないと http へはトークンを送らない)
- TURN の TLS は `openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 -subj "/CN=…" -addext "subjectAltName=IP:<IP>"` の自己署名の証明書で動く. ただしアプリ(webpki-roots)とブラウザは自己署名を信頼しないので、`turns:` は使えない(UDP・TCP の TURN を使う)
- Safari のそのままの再生の LL-HLS(HTTP/2 が要る)は確かめられない

## 起動と試験

```bash
cargo run -p tsumami-server -- --config server.toml
cargo run -p tsumami-server -- --listen 0.0.0.0:7700 --stun 0.0.0.0:3478   # 設定ファイルなし(ランデブーと STUN)
curl -H "Authorization: Bearer <管理トークン>" http://127.0.0.1:7700/api/v1/server
```

- 単体テスト: 設定(ファイルと環境変数・不正な設定)、視聴トークン、Webhook(署名・許可・拒否・届かないとき)、許可、ストリームの置き場(止める合図も)、TURN サーバー(外の相手への中継・ChannelBind・認証・nonce・上限・中継先の制限・REST の秘密の入れ替え)、
  受け取り(SPS の解像度・AVCC・avcC、AMF0、チャンクの読み書き(複数のチャンク・拡張タイムスタンプ・fmt 3 の新しいメッセージ・チャンクの大きさの変更)、AudioSpecificConfig、AAC → Opus が受け手のいる間だけ動くこと)
- 結合テスト(`server/tests/server.rs`): サーバーを立て、アプリのランデブーへの接続、アプリの TURN クライアントで UDP・TCP・TLS × 固定のユーザー・REST の認証情報の割り当て、API(管理トークン・視聴トークン・TURN の認証情報、視聴トークンと一緒に渡す `ice_servers` で割り当てられること、視聴ページの `iceServers` は正しいトークンのときだけ)、HTTPS(証明書の期限を読めること、証明書を置き換えて読み直すと新しい接続が新しい証明書になること、壊れたファイルでは前のものを使い続けること)、機能を切ったとき、終了
- 結合テスト(`server/tests/deploy.rs`): `X-Forwarded-For` を信頼するプロキシからだけ使うこと(Webhook の `remote_addr` で見る)、API の自己診断. 単体テスト: CIDR・`Forwarded`・`X-Forwarded-For` の読み方、自己診断(LAN のアドレス・公開の TURN・FFmpeg・録画の保存先(まだないフォルダを作らない)・短い秘密)、証明書の期限(DER の時刻)、`publish_done` にストリームキーを載せないこと
- 結合テスト(`server/tests/ingest.rs`): アプリの WHIP クライアント(OpenH264 の映像と Opus)・テスト内の最小の RTMP クライアント・FFmpeg(libx264 があるとき. OBS の代わり)から送り、
  フレーム・キーフレームに SPS・PPS が付くこと・時刻・API の状態・AAC → Opus(44.1kHz も. 復号して音があること)を確かめる. キーがない・違う(401・403・`Publish.Unauthorized`)、同じ名前(409)、
  キーだけの RTMP、API の `DELETE`・WHIP の `DELETE`・RTMP の `deleteStream` で終わること、Webhook の許可・2 秒の期限で切れること・`publish_done`
- 結合テスト(`server/tests/guest.rs`): ゲストの配信用トークンの発行(管理トークン・接頭辞の外は 400・無効なら 503)と、アプリの WHIP クライアントでの許可
  (トークンなし 401、別のストリーム・接頭辞の外・視聴トークン・発行し直す前のもの・取り消し後・期限切れは 403、本数の上限は 409)、取り消し・発行し直しで今の配信が切れること、
  ゲストの配信をアプリの WHEP クライアント(`tsumami_broadcast::whep`)で視聴トークンの API の応答を貼った形から受けられること. 単体テスト: 配信用と視聴用のトークンの取り違え、設定、自己診断
- 結合テスト(`server/tests/whep.rs`): アプリの WHIP クライアントで 640x360 を送り(PLI に答えてキーフレームを入れる)、テスト内の WHEP クライアント(str0m)で受けて、
  source より小さい段だけ足されること・画質ごとの解像度・初めのフレームと切り替えがキーフレームからであること・切り替えで source に PLI が届くこと・
  見ている画質だけ変換し(API の `transcode`)、見なくなると止まり復号も止まること・音声が届くこと・ない画質(400)・PATCH(405)・DELETE・視聴ページを確かめる.
  answer の `a=msid` の stream id が 1 つであること、送信者レポートの「時計 ↔ RTP の時刻」の対応が映像と音声で同じ(2ms 以内)であることも確かめる.
  視聴の取り消し: 発行 → WHEP と LL-HLS で視聴 → `sub` を指定して取り消す → その `sub` の視聴が切れ、同じトークンでは WHEP・LL-HLS とも 403、ほかの `sub` の視聴とトークンは残り、新しく発行したトークンではつなげる → ストリーム全体を取り消す → すべて切れ、取り消しの後に発行したトークンではつなげる
  `[webrtc] send_limit` で 300kbps に絞ると自動の視聴者がいちばん下に下がり、外すと 1 段ずつ上がることも確かめる.
  配信の途中で 640x360 → 320x240 にすると、240p が除かれて 180p が 240x180 に作り直され、240p を固定で見ていた人は高さの近い source に、180p の人は新しい大きさの IDR から受けること、
  LL-HLS の source のプレイリストに `EXT-X-DISCONTINUITY` と `init-1.mp4` が載ることを確かめる.
  配信する側が黙って止まると、届いている間は同じ名前を断り、3 秒後に新しい配信が引き継ぎ(古い配信は終わる)、新しい配信も止まると 8 秒で切られることを確かめる
- 単体テスト(ABR・WHEP): 縮小(重みの合計・一様な色・縞の平均・縦横比)、段の大きさと目標のビットレート(16:9・4:3・source のビットレート)、設定の `[[abr.renditions]]`、I420 での復号と符号化(`crates/engine`)
- 単体テスト(LL-HLS・録画): fMP4 の箱(init・`moof` の `data_offset`・`tfdt`)、Fragmenter(長さ・AUD を落とす・音声の範囲)、境目の間隔、時刻をそろえる(揺れ・抜け)と `PART-TARGET`、プレイリストの形と日付(初期化セグメントの替わり目の `EXT-X-DISCONTINUITY`・`EXT-X-DISCONTINUITY-SEQUENCE`)、ファイル名の読み取り(`init-<番号>.mp4`)・トークンのクエリ、FLV のタグ、Opus → AAC(FFmpeg があれば. 受け手がいる間だけ動き、時刻が Opus と合う)、`[hls]`・`[recording]` の設定、録画の ID、ディスクの空き・残す時間を過ぎた録画の削除
- 結合テスト(`server/tests/hls.rs`): アプリの WHIP クライアントで 640x360(25fps. 1.2 秒ごとのキーフレーム)を送り、視聴トークン(401・403・URI に付く)、マスタープレイリスト(画質・`CODECS`・`RESOLUTION`)、
  メディアプレイリスト(`SERVER-CONTROL`・部分セグメントが `PART-TARGET` 以下で最後以外は 85% 以上・`PART-HOLD-BACK` が 3 倍・セグメントの長さ)、初期化セグメント(`avc1` の大きさ・`mp4a`)、ブロッキングの更新(次の部分セグメントを待って返す・先すぎる 400)、
  部分セグメントの中身(映像 5 フレーム・音声・映像と音声の時刻・INDEPENDENT はキーフレームから)、240p だけ変換されること・source と境目がそろうこと、録画(開始・409・停止・一覧・ダウンロード・ffprobe で映像と Opus の時間がそろう・最後まで復号できる・本数の上限 507・削除)を確かめる.
  FFmpeg(libx264)があれば RTMP(B フレームあり・AAC 44.1kHz)からも、AAC がそのまま入ること、配信の終わりで録画が閉じて `recording_done` が届くこと、ffprobe で映像と AAC の時間がそろうことを確かめる.
  アプリの LGPL の FFmpeg で確かめるときは `TSUMAMI_FFMPEG=<その ffmpeg>` を付ける(ffprobe がないので録画の ffprobe は飛ばす)
- `crates/transport/tests/turn.rs` は同じ TURN サーバーで、2 人が relay だけでつながる(UDP・TCP・TLS・REST)
- 受け取りを Mac で確かめる: 上の設定の例のように `[webrtc]`・`[rtmp]`・`[[streams]]` を書いて起動し、アプリの配信機能から 2 つの送り先に送る.
  ログに 10 秒ごとに受け取りの様子(フレームの数・fps・キーフレームの間隔)が出る. OBS の代わりに FFmpeg からも送れる

```bash
TSUMAMI_AUTO="host=7792,join=main,test-video,wait=4000,\
broadcast-add=1280x720 http://127.0.0.1:7700/whip/main <キー>,\
broadcast-add=640x360@15 rtmp://127.0.0.1:1935/live cam?key=<キー>,broadcast-go,wait=30000,broadcast-stop" cargo run -p tsumami-studio
curl -H "Authorization: Bearer <管理トークン>" http://127.0.0.1:7700/api/v1/streams
curl -X DELETE -H "Authorization: Bearer <管理トークン>" http://127.0.0.1:7700/api/v1/streams/main
ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=440 -c:v libx264 -tune zerolatency -g 60 \
  -c:a aac -f flv "rtmp://127.0.0.1:1935/live/cam?key=<キー>"
```

- 視聴を Mac で確かめる: 上と同じ設定で起動し(ABR は既定で有効)、アプリから `test-video` を 1280x720 で WHIP に送り、ブラウザで `http://<Mac の IP>:7700/watch/main` を開く.
  画質を選ぶと切り替わり、API の `renditions[].transcode` に変換の遅れが出る. 自動の切り替えは `TSUMAMI_SERVER_WEBRTC__SEND_LIMIT="250,from=30,to=75"` を付けて起動して確かめる
  (30 秒後に 0.1 秒ほどで 360p に下がり、制限が外れると約 10 秒で 480p、さらに約 5 秒で source に戻る). Ubuntu VM では Xvfb の上で Firefox を開き、`ffmpeg -f x11grab` で撮る
- LL-HLS を Mac で確かめる: 上と同じ設定で起動し、組み込みのブラウザで `http://<Mac の IP>:7700/watch/main?mode=hls`(hls.js)、Safari で同じ URL を `open -a Safari <URL>` で開く(HTTP なので hls.js. `&player=native` でそのまま再生).
  テスト映像の時計とページの時計を同じ画面に撮って glass-to-glass を測る(Safari は `screencapture -l<ウィンドウの ID>` で Safari のウィンドウだけ撮る. ID は `osascript -e 'tell application "Safari" to id of front window'`).
  AVFoundation が読めないプレイリストの理由(`PART-TARGET` を超えた など)は、`AVPlayerItem.errorLog()` を出す小さな Swift のプログラムで見られる. WHEP がつながらないときの切り替えは、`[webrtc] public_ip` を届かない IP(`192.0.2.1`)にしたサーバーで確かめる
- 録画を Mac で確かめる: `[recording] enabled = true` で起動し、`curl -X POST -H "Authorization: Bearer <管理トークン>" http://127.0.0.1:7700/api/v1/streams/main/recordings` で始め、
  `…/recordings/<ID>/stop` で止めて、`…/api/v1/recordings/<ID>/file` を ffprobe で確かめる
- Mac で 2 つ起動して確かめるときは、`profile.json` の `turn` に `{"url": "turn:<Mac の IP>:3478", "username": …, "credential": …, "relay_only": true}` を書いてから起動する(`?transport=tcp` で TCP)

### LAN での試験

Mac(LAN の IP `192.168.1.10`)でサーバーを動かし、Mac と Ubuntu の VM(VirtualBox の NAT. VM からもサーバーへは `192.168.1.10` で届く. VM から出る UDP は Mac のアドレスに変わる)から確かめる. 一時ファイルはスクラッチパッドに置く.

1. 設定: `server/deploy/server-lan.toml` を写し、`REPLACE_…` を `openssl rand -base64 32` の値に、`[recording] dir` を一時フォルダに替え、Webhook の 3 行のコメントを外す. Webhook の受け手は、署名(`v1=HMAC-SHA256(secret, "<時刻>.<本文>")`)を確かめて届いたものをファイルに書き、`{"allow": true}` を返す小さな HTTP サーバー(Python の `http.server` で 30 行ほど)を `127.0.0.1:7790` で動かす
2. 起動: `cargo run -p tsumami-server -- --config lan.toml`. ログの自己診断と `tsumami-server --health http://192.168.1.10:7700/health`
3. 配信: アプリを `TSUMAMI_ALLOW_PLAIN_HTTP=1 TSUMAMI_AUTO="host=7792,join=main,test-video,wait=4000,broadcast-add=1280x720 http://192.168.1.10:7700/whip/main <キー>,broadcast-go"` で起動する
4. 視聴(Mac): 組み込みのブラウザで `http://192.168.1.10:7700/watch/main`(WHEP)と `?mode=hls`. テスト映像の時計とページの時計を同じ画面に撮る
5. 視聴(Ubuntu): VM はデスクトップにログインしていなくてよい. SSH で `Xvfb :99` を起動し、`DISPLAY=:99 firefox --no-remote --profile <新しいプロフィール> --kiosk <URL>`(プロフィールの `user.js` に `media.autoplay.default = 0`)、`ffmpeg -f x11grab -i :99 -frames:v 1` で撮る.
   VM の時計のずれは、1 本の SSH の中で `date +%s.%N` を繰り返し読み、往復のいちばん短いもので測る
6. TURN: API の `POST /api/v1/turn/credentials` の値で、Mac と VM のアプリのデータフォルダの `profile.json` に `"turn": {"url": "turn:192.168.1.10:3478", "username": …, "credential": …, "relay_only": true}` と `server_url` を書き、両方を `TSUMAMI_AUTO="connect=ws://192.168.1.10:7700/ws,join=turntest,test-video,tone"` で起動する
   (VM は `Xvfb :99` に `GDK_BACKEND=x11`・`TSUMAMI_KEY_STORE=file`. デスクトップのセッションがないとキーリングで止まるため). 両方の画面に相手の映像と音声のメーター、API の `turn.relayed_bytes` が増えることを見る
7. 録画: `POST /api/v1/streams/main/recordings` → 10 秒ほど後に `…/recordings/<ID>/stop` → `GET /api/v1/recordings/<ID>/file` を ffprobe と `ffmpeg -i … -f null -` で確かめる
8. Webhook: 視聴(トークンなし)で `play`、録画の停止で `recording_done`、`[[streams]]` にない名前への配信(`ffmpeg … -f flv "rtmp://192.168.1.10:1935/live/hooked?key=…"`)で `publish`・`publish_done` が、正しい署名で届くこと
9. systemd・nginx(Ubuntu の VM): VM で `cargo build -p tsumami-server` し、ユニットの先頭の手順で入れる(設定は `server-lan.toml` の IP を VM の `10.0.2.15` に替え、`[tls]` に `openssl req -x509` の自己署名の証明書と `[turn] tls_listen`).
   `systemd-analyze verify`・`security`、VM の中の FFmpeg(libx264)から RTMP で送って LL-HLS・録画、証明書を作り直して `systemctl reload` し `openssl s_client -connect 127.0.0.1:5349` の指紋が替わること.
   nginx は見本の証明書のパスを替えて `conf.d` に置き、`curl -k --http2` で `/health`・`/ws`(Upgrade)・ブロッキングの更新、`tsumami_server::hls=debug` のログで相手のアドレスを見る. 終わったら止める

結果(Mac の LAN、アプリのテスト映像 1280x720 30fps):

| 確認 | 結果 |
|---|---|
| WHEP(Mac の組み込みのブラウザ) | glass-to-glass 約 60〜100ms(source) |
| LL-HLS(Mac の組み込みのブラウザ. hls.js) | 約 1.1 秒 |
| WHEP(Ubuntu の Firefox. Xvfb・ソフトウェア描画) | 映る(始めは自動で 360p から). 時計のずれを直して約 0.17 秒 |
| LL-HLS(Ubuntu の Firefox) | 映る. 約 1.7 秒(hls.js の「ライブの端から」1.5 秒) |
| TURN(Mac ⇔ Ubuntu、relay だけ) | つながり、両方に相手の映像と音声. relay の割り当て 3、中継 約 1.8 万パケット・2MB(つないで 1 分ほど). 往復 5ms 前後 |
| 録画 | 12.4 秒、H.264 1280x720 と Opus、映像と音声の始まりの差 8ms. 最後まで復号できる |
| Webhook | `play`・`recording_done`・`publish`・`publish_done` が正しい署名で届く(`publish_done` にストリームキーは載らない) |
| systemd(Ubuntu の VM) | `tsumami-server.service` で起動し(`systemd-analyze security` 1.7)、RTMP の受け取り・ABR・LL-HLS・録画(`/var/lib/tsumami/recordings` に書ける)が動く. `systemctl reload` で TURN の TLS の証明書が替わる |
| nginx 1.24(Ubuntu の VM. 自己署名の証明書) | 見本で HTTP/2 の `/health`、WebSocket の 101、LL-HLS のブロッキングの更新が通る. `X-Forwarded-For` は信頼するプロキシ(127.0.0.1)からだけ使われる |

### 公開 IP での試験

公開 IP のクラウドのサーバー(Ubuntu 24.04、2 コア・2GB、NAT なし. 上の「VPS での手順」を、ドメインがない形で)に systemd で置き、家庭の NAT の内側の Mac と、その内側の Ubuntu の VM から確かめる.
サーバーまでの往復は約 26〜42ms. 手順は「LAN での試験」と同じで、アドレスをサーバーの公開 IP に替え、視聴は `require_token` なので API で発行した視聴トークンの URL を開く. Webhook の受け手はサーバーの上で `127.0.0.1` に置き、終わったら設定から外す.
VM の時計は Mac から 18 秒ほどずれていたので、1 本の SSH で測ったずれで直す.

| 確認 | 結果 |
|---|---|
| WHEP(Mac の組み込みのブラウザ) | アプリの 1280x720 30fps を WHIP で送り、glass-to-glass 約 85〜135ms(source. 視聴ページの目安は回線 13ms・ジッターバッファ 11〜12ms) |
| LL-HLS(Mac の組み込みのブラウザ. hls.js) | 約 1.3 秒(ライブの端から 1.07 秒) |
| WHEP(Ubuntu の Firefox. Xvfb) | 約 50〜80ms(時計のずれを直して) |
| LL-HLS(Ubuntu の Firefox) | 約 2.9〜3.6 秒(hls.js のライブの端から 3.0〜3.6 秒) |
| RTMP(Mac の FFmpeg. 1920x1080 30fps 4.5Mbps、AAC) | source と 720p・480p・360p ができ、画質の手動の切り替えで映る. LL-HLS の画質ごとに H.264 と AAC 48kHz が入る(FFmpeg で取り込んで ffprobe) |
| CPU(2 コア. 1080p30 の RTMP の source) | 受け取り・source の視聴・Opus → AAC だけなら数 %. 変換 720p だけで約 85%、720p + 360p で約 120%、3 段すべてで約 140%(1 コア = 100%). 変換の遅れは 1 段で平均 28ms、3 段で 30〜35ms(CPU が詰まると最大 190ms). メモリは約 400MB |
| TURN(Mac ⇔ Ubuntu、relay だけ) | UDP・TCP のどちらでもつながり、両方に相手の映像と音声のメーター. 往復 51〜60ms(両方がサーバーを通るので、サーバーまでの往復の約 2 倍). 中継 約 7.4 万パケット・8MB(2 分ほど)、捨てたもの 0 |
| TURN の TLS | 自己署名の証明書を信頼させた試験用のクライアントで、TLS の割り当てと UDP の割り当ての間で往復 52〜53ms(TLS 1.3). アプリからは自己署名を信頼しないので使えない |
| 録画 | WHIP(H.264 1280x720・Opus)と RTMP(H.264 1920x1080・AAC)を同時に API で 15 秒ほど録り、ダウンロードして ffprobe で映像と音声の始まりと長さがそろい、最後まで復号できる |
| Webhook | `[[streams]]` にない名前への RTMP で `publish`・`publish_done`、トークンなしの LL-HLS で `play`、録画の停止で `recording_done` が正しい署名で届く. `remote_addr` は家庭のルーターの公開のアドレス. 誤ったトークンは 403 |
| systemd | `systemd-analyze security` 1.7. ユーザー `tsumami`、設定と証明書は `root:tsumami` の `640` |

## 残課題

| 項目 | 内容 |
|---|---|
| 受け取り | WHIP の送る側が RTCP の送信者レポートを送らないときは、映像と音声を最初のパケットが届いた時刻でそろえる(経路の遅れの差がそのまま残る). 送信者レポートでそろえるのは、アプリの WHIP クライアント(結合テスト)とテストの数値(単体テスト)でだけ確かめ、ブラウザ・OBS の送る側では確かめていない. RTMP の RTMPE・Enhanced RTMP(HEVC・AV1)・AAC 以外の音声・RTMPS(TLS)は未対応. 同じ名前の配信の引き継ぎ(3 秒)と届かなくなった配信を切る時間(8 秒)は固定. 音声だけの WHIP で送る側が無音で何も送らない(Opus の DTX)と、8 秒で切られる |
| ABR | 変換は CPU で、ストリームごとに復号 1 本と見ている画質ごとに符号化 1 本. 多くのストリームでの負荷は未確認. 解像度が変わってから段を作り直すまでの間(最大 100ms と次の IDR まで)は、前の大きさで縮める(縦横比が変われば一瞬歪む) |
| WHEP | source に B フレームがあるとブラウザのジッターバッファが大きくなる(Chromium で約 100ms. OBS では B フレームを 0 にするとよい). simulcast(`rid`)・データチャネルでの画質の選択は使わない. ブラウザの TURN(`iceServers`)は、TURN が同じサーバーにあり共有の秘密があるときだけ渡す(ほかの TURN は渡せない). TURN の relay を通る WHEP の視聴は、実際のブラウザでは確かめていない. 自動の切り替えは 1 人ずつの TWCC の推定だけで決める(ロス・往復の時間は見ない) |
| LL-HLS | Safari のそのままの再生で低遅延になるのは HTTPS(HTTP/2)のときだけで、正式な証明書で確かめていない(HTTP では普通の HLS になり約 6.7 秒. 視聴ページは HTTP なら Safari でも hls.js を使う). HTTP/2 は axum の自動判別で、h2c(TLS なしの HTTP/2)は Safari が使わない. デルタ更新(`EXT-X-SKIP`)・`EXT-X-RENDITION-REPORT`・バイト範囲の部分セグメントは使わない. 画質を切り替えると、その画質のセグメンターが止まっていれば始まるまで(0.3〜0.7 秒)待つ. 解像度が変わったときの `EXT-X-DISCONTINUITY` は hls.js の結合テストでなく、プレイリストの形でだけ確かめた(Safari・hls.js での再生は未確認). LL-HLS に対応しないプレイヤー(FFmpeg の HLS の読み込み)で、誰も見ていなかった画質を開くと、最初の部分セグメントだけで終わることがある(すでに誰かが見ている画質や、hls.js では起きない). フレームの間隔が途中で大きく変わると(フレームレートを変えるなど)部分セグメントの長さが `PART-TARGET` の範囲を外れることがある. RTMP の `EXT-X-PROGRAM-DATE-TIME` は「配信の登録の時刻 + FLV の時刻」なので、送る側の溜め分ずれる. 多くの視聴者・ストリームでの負荷(CDN の前に置くときの `Cache-Control`)は未確認 |
| 録画 | MKV は作らない(fMP4 だけ). B フレームのある配信は映像の始まりが少し後になる(編集リストを書かない). 録画の始まりはキーフレームまで待つ(RTMP は次のキーフレームまで). 配信の途中で解像度が変わっても初期化セグメントは作り直さない(キーフレームに SPS・PPS が入っているので、多くのプレイヤーは読めるが、確かめていない) |
| ゲストの配信 | 本数の上限は配信を始めるときに数える(同時に始めると上限を 1 本超えうる). 配信用トークンの取り消し・発行し直しの覚えはメモリだけ(再起動すると、期限の前の古いトークンがまた使える). ブラウザーの WHIP からの受け取りは、アプリの WHIP クライアントの結合テストでだけ確かめた |
| 配備 | 公開 IP のサーバーでは、ドメインと正式な証明書なし(HTTP は平文、TURN の TLS は自己署名)でだけ確かめた. 正式な証明書とリバースプロキシ(HTTP/2)での確認、Safari のそのままの再生の LL-HLS、携帯の回線など別のネットワークからの視聴は未確認. Docker のイメージのビルドと docker-compose・Caddy の見本は通していない(nginx の見本は Ubuntu の VM で通した). Docker のポートの公開の形と IPv6 は未確認 |
| セキュリティ | HTTP(WHEP・LL-HLS・API)には相手(IP)ごとの要求の数の上限はない(RTMP・ランデブーの接続、WebRTC のセッションなどの上限だけ). `require_token = false` で Webhook もないとき、つながらない WHEP のセッションを視聴の上限まで作られると、つながらないものが切れる(15 秒)までほかの視聴を断る(配信は断らない). Webhook が断った結果は覚えないので、匿名の LL-HLS の要求のたびに問い合わせる. 配信していないストリームは認証の前に 404 を返すので、配信中かどうかは誰でも分かる. RTMP・ランデブーの接続の数の上限は定数(設定では変えられない). 公開のサーバーでは、リバースプロキシ・ファイアウォールで相手ごとに絞るとよい |
| TURN | ブラウザ(libwebrtc)の TURN クライアントとの確認、アプリからの TLS(正式な証明書が要る)、IPv6 の relay、TCP の relay(RFC 6062)は未対応. 家庭の NAT の内側どうしを公開のサーバーの relay だけでつなぐのは UDP・TCP で確かめた(上の「公開 IP での試験」) |

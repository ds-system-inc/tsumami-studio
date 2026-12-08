# 09. 映像の表示

映像は Rust 側でデコードし、wgpu で描いた面を WebView と重ねて表示する(D3). UI は映像を置く場所に枠を置き、その矩形を Rust に送るだけ.

## 仕組み

```mermaid
flowchart LR
  UI["UI (Scalactive)<br/>映像枠の位置・大きさ・見えている範囲"] -- "invoke: タイルの矩形 (毎フレーム, 変わったときだけ)" --> R["renderer<br/>OS ごとの表示先"]
  D["デコード済みのフレーム"] --> R
  R --> V["映像の描画面<br/>(子ビュー / サブサーフェス / 子ウィンドウ / ビジュアル)"]
```

- タイルは ID で固定して表示先と対応させる. 見えなくなったタイルも「非表示」として送る(一覧から外すと、順番がずれて別の映像が混ざる)
- 表示先はタイルごとに 1 つ(最大 16)作っておき、描画スレッドがそれぞれに wgpu で描く(`app/src-tauri/src/video/mod.rs` の `run_children`)
- **バッファの大きさはタイル全体で固定** し、移動・切り抜きは OS の合成処理に任せる(macOS 以外). スクロールのたびにバッファ(スワップチェーン)を作り直すと極端に遅くなる
- 位置・切り抜きの変更は、描画を待たずに UI から矩形が届いた時点で OS に渡す. 描き直すのは映像のフレームだけ
- WebView の上に余白がある場合(macOS ではタイトルバーの分)は、UI が表示領域の高さ(`innerHeight`)を送り、Rust 側で「ビューの高さ − `innerHeight`」の分を補正する
- 映像枠を CSS アニメーションで動かすと、数フレーム遅れて追従する. 映像枠は動かさないか、動かしている間は映像を隠す

## OS ごとの方式

```mermaid
flowchart LR
  subgraph M["macOS / Linux (Wayland) / Windows"]
    direction TB
    m1["WebView (透明)"] --- m2["タイルごとの子ビュー / サブサーフェス / ビジュアル"] --- m3["背景"]
  end
  subgraph X["Linux (X11)"]
    direction TB
    x1["タイルごとの子ウィンドウ"] --- x2["WebView (不透明)"]
  end
```

図は上が手前. X11 以外では、UI(名前・メーター・ポップアップ)を映像の上に重ねられる.

| OS | 方式 | スクロール中のずれ |
|---|---|---|
| macOS | タイルごとの `NSView` を、透明な WKWebView の下に置く | 1フレーム未満 |
| Linux (Wayland) | タイルごとの `wl_subsurface` を GTK のウィンドウの下に置き、`wp_viewporter` で切り抜く | 1フレーム程度 |
| Linux (X11) | タイルごとの子ウィンドウ(X のウィンドウ)を GTK のウィンドウの上に置く. 映像の上に UI は重ならない | 1フレーム程度 |
| Windows | DirectComposition のタイルごとのビジュアルを、透明な WebView2(子ウィンドウ)の下に置く | 1フレーム程度(実機で未確認) |

### macOS

- ウィンドウを `transparent: true`、`macOSPrivateApi` を有効にすると、WKWebView の透明な部分から下のビューが見える
- 子ビューは WebView の直下(`NSWindowOrderingMode::Below`)に置く. 位置の変更はメインスレッドで行い、Core Animation のトランザクションで WebView のスクロールとほぼ同時に反映される
- Tauri (wry) の WKWebView はタイトルバーの下まで広がっていて、上の 28pt を余白として取っている

### Linux (Wayland)

- GTK が使っている `wl_display` を共有し、自前のイベントキューで `wl_compositor`・`wl_subcompositor`・`wp_viewporter` を使う
- サブサーフェスは `set_desync` にし、GTK のウィンドウの下(`place_below`)に置く. 位置(`set_position`)は親のコミットで反映されるので、変えたら GTK に描き直しを頼む(`queue_draw`)
- サブサーフェスは親のウィンドウで切り抜かれず、隠すこともできない. 見えている範囲を `wp_viewporter` で必ず切り抜き、使わないものは 1 ピクセルに切り抜いて不透明な UI の下に置く
- 切り抜き範囲がバッファからはみ出すとプロトコルエラーになり、アプリごと落ちる. 描画スレッドが使っているバッファの大きさを見て範囲を丸める

### Linux (X11)

X11 では子ウィンドウが必ず親(GTK・WebView の描画)より上になり、兄弟のウィンドウどうしも透明な部分を合成しない. そのため映像を UI の下に置けず、映像の上に名前・ポップアップなどを重ねられない(重なった部分は映像に隠れる).

```mermaid
flowchart TB
  G["GTK のウィンドウ (X のウィンドウ)<br/>WebView は不透明 (背景色)"] --> O["外側の子ウィンドウ<br/>見えている範囲の位置・大きさ"]
  O --> I["内側の子ウィンドウ<br/>タイル全体の大きさ. 外側の中でずらす<br/>wgpu (Vulkan) で描く"]
```

- タイルごとに 2 つの子ウィンドウを使う. 外側を見えている範囲に置き、内側(描画先)はタイル全体の大きさで外側の中でずらす. X は子を親の範囲で切り抜くので、スクロールしても描画先のバッファの大きさは変わらない. 見えなくなったタイルは外側を隠す(`UnmapWindow`)
- GTK とは別に自前の XCB の接続を使う(XCB はスレッドをまたいで使えるので、描画スレッドの wgpu も同じ接続で描く). 座標は物理ピクセル
- 子ウィンドウは Shape 拡張で入力の範囲を空にし、クリック・スクロールは下の WebView に届くようにする
- 映像が UI より上にあるので WebView を透明にする必要はない. WebView の背景を不透明(UI の背景色)にして、映像以外の場所が透けないようにする

### Windows

```mermaid
flowchart TB
  H["親ウィンドウ (HWND)"] --> T["DirectComposition のターゲット<br/>CreateTargetForHwnd(topmost = false)<br/>= 子ウィンドウより下に合成"]
  H --> WV["WebView2 (子ウィンドウ, 透明)"]
  T --> RT["根のビジュアル"]
  RT --> BG["背景 (1x1 をウィンドウ全体に引き伸ばす)"]
  RT --> TV["タイルごとのビジュアル<br/>オフセット = タイルの位置、クリップ = 見えている範囲<br/>中身 = wgpu (Direct3D 12) の合成用スワップチェーン"]
```

- 兄弟の子ウィンドウ同士は透明な部分を合成しないため、映像用の子ウィンドウを WebView2 の下に置く方式は使えない(透明な部分からデスクトップが見える). 親ウィンドウの合成の木(DirectComposition)は子ウィンドウの下に合成されるので、透明な WebView2 の下から見える
- 各ビジュアルの中身は、wgpu の `SurfaceTargetUnsafe::CompositionVisual` で作る合成用スワップチェーン(タイル全体の大きさ). 位置(`SetOffsetX/Y`)と見えている範囲(`SetClip`)を変えて `Commit` するだけなので、描画ループを待たずに、UI から矩形が届いたスレッドでそのまま反映する
- wgpu は `SetContent` だけを行い `Commit` しないので、スワップチェーンを作り直したら位置の反映(`Commit`)をやり直す
- 合成用スワップチェーンは垂直同期なし(tearing)に対応しないので、表示のモードは `Fifo`
- WebView2 自体を DirectComposition で扱う(`CompositionController`)と、WebView2 と映像を同じ `Commit` で動かせる(ずれがなくなる)が、wry が対応していないため Tauri をやめて自前のホストを書く必要がある(D3 の制約). 今の方式でずれが問題になったときの次の手

## 動作確認

macOS は実機、Linux・Windows は VirtualBox の VM で確認する. VM の中ではソフトウェア描画になるため、FPS などの性能は実機の参考にならない. VM の用意と動かし方は [10-development.md](10-development.md).

- Linux (X11): Ubuntu の VM の XWayland(`GDK_BACKEND=x11`、`WAYLAND_DISPLAY` なし)と Xephyr の上で、映像の表示、映像の上のスクロール(入力が WebView に届く)、スクロール領域での切り抜きを確認した
- Windows の DirectComposition の方式は、Windows 向けのコンパイルだけを確認した(実機・VM での表示とスクロール中のずれは未確認. [12-remaining.md](12-remaining.md))

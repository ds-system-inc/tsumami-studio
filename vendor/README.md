# 修正して取り込んだクレート

ルートの `Cargo.toml` の `[patch.crates-io]` で、crates.io の版の代わりにここのものを使います.

## openh264-sys2

| 項目 | 内容 |
|---|---|
| 元の版 | crates.io の `openh264-sys2` 0.9.10(リポジトリ <https://github.com/ralfbiedert/openh264-rs> の `openh264-sys2`、コミット `8c6f1ccd38525d00afe9321c0c5cd90576f14cba`) |
| 変更したファイル | `build.rs` だけ(`try_compile_nasm`. 変更箇所に「tsumami の変更」と書いてある). ほかは元のまま(`.cargo_vcs_info.json`・`.cargo-ok` は除いた) |
| 目的 | Windows(MSVC)で OpenH264 の asm(x86 の SIMD)を有効にしてビルドする |

### 原因

Windows で asm を有効にするとリンクできなかった原因は 2 つが重なったものです.

1. **NASM が異常終了する**: nasm-rs は、Cargo の `DEBUG` が true(dev プロファイル)のとき nasm に `-g` を付けます.
   win64 では `-g` は CodeView 8 のデバッグ情報で、NASM 3.02 はこの組み合わせで `dct.asm`・`deblock.asm`・`mc_luma.asm`・`intra_pred.asm` など
   23 個中 11 個のファイルで異常終了します(終了コード 0xC0000005). `-g` を付けなければすべて組み立てられます.
2. **失敗したファイルが黙って抜ける**: nasm-rs の `parallel` 機能が有効だと、`compile_objects` は失敗したファイルをログに出すだけで、
   残りのオブジェクトを `Ok` で返します. Cargo の機能は依存全体で 1 つにまとまるので、このアプリでは mozjpeg-sys(nokhwa 経由)が
   `parallel` を有効にしています. openh264-sys2 は `Ok` を見て `X86_ASM` を定義するので、C のコードは asm の関数を呼ぶのに、
   その一部のオブジェクトがなく、リンクで未解決のシンボルになります.
   `parallel` が無効なら最初の失敗で `Err` になり、黙って C だけのビルドになります(この場合はリンクできるが asm は使われない).

デコーダーとエンコーダーに同じ名前の asm ファイル(`intra_pred.asm`・`dct.asm`)があり、nasm-rs の出力が同じ `OUT_DIR/<名前>.o` になりますが、
サブライブラリ(common・processing・decoder・encoder)は 1 つずつ順に組み立てて、すぐ静的ライブラリにまとめるので、上書きは問題になりません.

### 変更

1. Windows を対象にするときは、nasm にデバッグ情報を付けない(`nasm_build.debug(false)`). asm の部分だけデバッグ情報がなくなる
2. 組み立てたオブジェクトの数が asm ファイルの数より少なければ、`cargo:warning` を出して asm を使わない(C だけでビルドする)

### 確認

- macOS(x86_64)・Linux(Ubuntu 24.04、x86_64): asm 付きでビルドでき、映像を送受信できる
- Windows: NASM が `-g` 付きでだけ異常終了することと、`parallel` が無効なら黙って C だけのビルドになりリンクできることは確かめた.
  修正版での asm 付きのビルドとテスト映像の表示は未確認(確認するまでスクリプトは `OPENH264_NO_ASM=1` のまま)

### 上流への報告

- 2 は openh264-sys2 の不具合として報告する価値があります(他のクレートが nasm-rs の `parallel` を有効にすると、どの OS でも、
  nasm が 1 つでも失敗するとリンクできなくなる). 合わせて、nasm-rs の `parallel` 版の `compile_objects` が失敗を `Err` にしないことも
  nasm-rs に報告できます
- 1 は NASM の CodeView の出力の不具合なので、NASM に再現するファイルと版を添えて報告するのが本筋です.
  openh264-sys2 側でも、Windows で `-g` を付けない回避は小さく、受け入れられやすい変更です
- 上流で直ったら、このディレクトリと `[patch.crates-io]` を消します

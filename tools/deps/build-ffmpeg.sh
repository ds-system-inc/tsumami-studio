#!/bin/sh
# 配布する FFmpeg(LGPL の最小構成)を作る. 仕組みとライセンスは docs/08-decisions.md の D12.
#
#   tools/deps/build-ffmpeg.sh <プラットフォーム> [出力フォルダ]
#
# プラットフォームとビルドする場所:
#   macos-x86_64 / macos-aarch64   macOS(どちらの CPU の Mac でも両方作れる. Xcode Command Line Tools)
#   linux-x86_64 / linux-aarch64   その CPU の Linux(古い glibc でも動くよう Ubuntu 22.04 などで. build-essential、pkg-config、
#                                  nasm、RTMPS 用に libgnutls28-dev)
#   windows-x86_64                 Linux から mingw-w64 で(gcc-mingw-w64-x86-64、nasm)
#
# 出力フォルダ(既定は tools/deps/local/dist. git の管理外)に次を置く. マニフェストは tools/deps/make-manifest.sh で作る.
#   ffmpeg-<版>-<プラットフォーム>[.exe]   実行ファイル
#   ffmpeg-<版>-LICENSE.txt                LGPL 2.1 の全文
#   ffmpeg-<版>-README.txt                 ソースの場所と構成
#   ffmpeg-<版>.tar.xz                     ソース(LGPL の再配布の条件として、同じ場所で公開する. マニフェストには入れない)
set -eu

VERSION=9.1
# https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz(FFmpeg のリリース署名鍵 FCF986EA15E6E293A5644F10B4322F04D67658D8 で署名を確認済み)
SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

PLATFORM=${1:?プラットフォームを指定してください(macos-x86_64 など)}
ROOT=$(cd "$(dirname "$0")" && pwd)
OUT=${2:-$ROOT/local/dist}
SRC=$ROOT/local/src
WORK=$ROOT/local/build/$PLATFORM
TARBALL=$SRC/ffmpeg-$VERSION.tar.xz

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

mkdir -p "$SRC" "$OUT"
if [ ! -f "$TARBALL" ]; then
  curl -fL -o "$TARBALL.part" "https://ffmpeg.org/releases/ffmpeg-$VERSION.tar.xz"
  mv "$TARBALL.part" "$TARBALL"
fi
[ "$(sha256 "$TARBALL")" = "$SHA256" ] || { echo "ffmpeg-$VERSION.tar.xz のハッシュが一致しません"; exit 1; }

rm -rf "$WORK"
mkdir -p "$WORK"
tar -xf "$TARBALL" -C "$WORK"
cd "$WORK/ffmpeg-$VERSION"

# アプリが使う分だけ(録画の MKV への多重化、位置そろえの復号・フィルター・多重化、RTMP の AAC・FLV).
# 外部のライブラリは使わない(TLS は OS のもの). GPL・nonfree の部品は入れない
COMMON="--disable-everything --disable-autodetect --disable-doc --disable-debug --disable-ffplay --disable-ffprobe
  --enable-static --disable-shared --enable-pic
  --enable-protocol=file,pipe,tcp,rtmp,tls,rtmps
  --enable-demuxer=h264,ivf,matroska,pcm_f32le,yuv4mpegpipe
  --enable-muxer=matroska,flv,yuv4mpegpipe,h264
  --enable-decoder=h264,pcm_f32le,wrapped_avframe,rawvideo
  --enable-encoder=aac,wrapped_avframe,rawvideo
  --enable-parser=h264,aac
  --enable-bsf=setts,h264_mp4toannexb,extract_extradata,aac_adtstoasc
  --enable-filter=setpts,fps,tpad,scale,format,null,anull,aformat,aresample,trim,atrim
  --enable-swscale --enable-swresample"

EXE=ffmpeg
case "$PLATFORM" in
  macos-x86_64 | macos-aarch64)
    ARCH=${PLATFORM#macos-}
    CLANG_ARCH=$([ "$ARCH" = aarch64 ] && echo arm64 || echo x86_64)
    EXTRA="--arch=$ARCH --target-os=darwin --enable-cross-compile --cc=clang\ -arch\ $CLANG_ARCH
      --extra-cflags=-mmacosx-version-min=11.0 --extra-ldflags=-mmacosx-version-min=11.0 --enable-securetransport"
    ;;
  linux-x86_64 | linux-aarch64)
    [ "$(uname -m)" = "${PLATFORM#linux-}" ] || { echo "$PLATFORM はその CPU の Linux で作ってください"; exit 1; }
    EXTRA=""
    if pkg-config --exists gnutls; then
      EXTRA="--enable-gnutls"
    else
      echo "注意: gnutls がないので、RTMPS には対応しません(libgnutls28-dev を入れてください)"
    fi
    ;;
  windows-x86_64)
    EXTRA="--arch=x86_64 --target-os=mingw32 --cross-prefix=x86_64-w64-mingw32- --enable-cross-compile
      --enable-schannel --extra-ldflags=-static"
    EXE=ffmpeg.exe
    ;;
  *) echo "不明なプラットフォーム: $PLATFORM"; exit 1 ;;
esac
# x86 の asm(復号を速くする)には nasm が要る. なければ asm なしで作る
case "$PLATFORM" in
  *x86_64) command -v nasm >/dev/null || { echo "注意: nasm がないので asm なしで作ります"; EXTRA="$EXTRA --disable-x86asm"; } ;;
esac

# shellcheck disable=SC2086
eval ./configure $COMMON $EXTRA
make -j"$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"
grep -q 'CONFIG_GPL 0' config.h && grep -q 'CONFIG_NONFREE 0' config.h || { echo "GPL か nonfree の構成になっています"; exit 1; }

STRIP=strip
[ "$PLATFORM" = windows-x86_64 ] && STRIP=x86_64-w64-mingw32-strip
DEST="$OUT/ffmpeg-$VERSION-$PLATFORM$([ "$EXE" = ffmpeg.exe ] && echo .exe || true)"
cp "$EXE" "$DEST"
"$STRIP" "$DEST" 2>/dev/null || "$STRIP" -x "$DEST"
cp COPYING.LGPLv2.1 "$OUT/ffmpeg-$VERSION-LICENSE.txt"
cp "$TARBALL" "$OUT/ffmpeg-$VERSION.tar.xz"
cat >"$OUT/ffmpeg-$VERSION-README.txt" <<EOF
FFmpeg $VERSION(Tsumami Studio が録画・配信に使う、LGPL 2.1 以降の最小構成)

ライセンス: GNU Lesser General Public License 2.1 以降(LICENSE.txt). GPL・nonfree の部品は含まない.
ソース: https://ffmpeg.org/releases/ffmpeg-$VERSION.tar.xz(SHA-256 $SHA256)
       同じものを配布物と同じ場所に ffmpeg-$VERSION.tar.xz として置いている. 変更はしていない.
ビルドの手順: Tsumami Studio のリポジトリの tools/deps/build-ffmpeg.sh
configure の共通の引数: $(echo $COMMON)
プラットフォームごとの引数: macOS は securetransport(TLS)、Windows は mingw-w64 と schannel(TLS)、Linux は gnutls(TLS. 動的リンク)
EOF
echo "作りました: $DEST"

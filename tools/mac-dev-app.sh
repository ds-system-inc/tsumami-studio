#!/bin/sh
# macOS: 開発用のビルドを .app に包んで起動する.
# macOS はカメラ・マイクの許可を「起動したアプリ」に求めるので、ターミナルなどから直接起動すると、
# 起動元のアプリに NSCameraUsageDescription がなければ確認なしに断られる. .app に包むとこのアプリとして許可を求める.
#   tools/mac-dev-app.sh              # ビルドして起動(ログは target/debug/tsumami-dev.log)
#   TSUMAMI_DATA_DIR=/tmp/tsumami-a tools/mac-dev-app.sh   # TSUMAMI_ で始まる環境変数はアプリに渡す
set -eu
cd "$(dirname "$0")/.."
cargo build -p tsumami-studio
APP="target/debug/Tsumami Studio Dev.app"
mkdir -p "$APP/Contents/MacOS"
cp target/debug/tsumami-studio "$APP/Contents/MacOS/tsumami-studio"
# アプリの Info.plist(カメラ・マイクの説明)に、.app として起動するための項目を足す
PLIST="$APP/Contents/Info.plist"
cp app/src-tauri/Info.plist "$PLIST"
for kv in CFBundleExecutable=tsumami-studio CFBundleIdentifier=dev.tsumami.studio.dev \
  "CFBundleName=Tsumami Studio Dev" CFBundlePackageType=APPL CFBundleShortVersionString=0.1.0; do
  plutil -replace "${kv%%=*}" -string "${kv#*=}" "$PLIST"
done
# 署名がないと許可を覚えられないので、その場の署名(ad-hoc)を付ける.
# ad-hoc の署名はビルドごとに中身のハッシュが変わり、macOS が許可を忘れるので、
# 「このアプリ」の条件をバンドル ID だけにして、ビルドし直しても許可(カメラ・画面収録)が残るようにする
codesign --force --sign - -r='designated => identifier "dev.tsumami.studio.dev"' "$APP"
LOG="$PWD/target/debug/tsumami-dev.log"
set -- open -n "$APP" --stdout "$LOG" --stderr "$LOG"
for v in $(env | grep '^TSUMAMI_' | cut -d= -f1); do
  eval "set -- \"\$@\" --env \"$v=\$$v\""
done
"$@"
echo "起動しました. ログ: $LOG"

#!/bin/sh
# Mac から SSH で Ubuntu VM の Tsumami Studio をビルド・起動し、数秒後に VM の画面を撮る.
#   tools/vm/ssh-linux.sh ["自動操作"]
# 前提: VM にログイン済み(デスクトップのセッションに表示する)、SSH の転送 127.0.0.1:2222
# 撮影画像は tools/vm/local/out/linux.png
set -eu
cd "$(dirname "$0")"
mkdir -p local/out
SSH="ssh -p 2222 -o BatchMode=yes tsumami@127.0.0.1"
$SSH 'pkill -f "[t]arget/debug/tsumami-studio" || true'
ENV='export XDG_RUNTIME_DIR=/run/user/$(id -u) WAYLAND_DISPLAY=wayland-0 DISPLAY=:0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus XDG_SESSION_TYPE=wayland;'
# ビルド(失敗したらここで止まる)
$SSH ". ~/.cargo/env; rsync -a --delete --exclude target --exclude node_modules --exclude .git --exclude app/frontend/target --exclude tools/vm/local --exclude tools/deps/local /media/sf_tsumami-studio/ ~/tsumami-studio/ && cd ~/tsumami-studio && { cargo build -p tsumami-studio > /tmp/tsumami-build.log 2>&1; s=\$?; grep -E '^(error|warning)' -A12 /tmp/tsumami-build.log | head -80; exit \$s; }"
# 起動(デスクトップのセッションに表示する)
$SSH "$ENV cd ~/tsumami-studio && (TSUMAMI_AUTO='${1:-}' TSUMAMI_DATA_DIR=\$HOME/.tsumami-test nohup ./target/debug/tsumami-studio > /tmp/tsumami-run.log 2>&1 &)"
sleep "${WAIT:-12}"
VBoxManage controlvm tsumami-ubuntu screenshotpng local/out/linux.png
echo "tools/vm/local/out/linux.png"

#!/bin/bash
# クラウドのサーバーでアプリを Xvfb の上で起動する(ubuntu で実行).
#   run-app.sh <名前> <netns|-> <TSUMAMI_AUTO> [profile.json]
# ログ ~/net/<名前>.log、データ ~/net/data-<名前>
set -eu
name=$1 ns=$2 auto=$3 prof=${4:-}
mkdir -p ~/net/data-$name /tmp/xdg-ubuntu; chmod 700 /tmp/xdg-ubuntu
[ -n "$prof" ] && cp "$prof" ~/net/data-$name/profile.json
# 1 つの Xvfb を共有する(既定 :99)
D=${DISP:-:99}; BIN=${BIN:-/usr/local/bin/tsumami-studio}
if ! pgrep -f "Xvfb $D " >/dev/null; then
  nohup Xvfb $D -screen 0 1920x1080x24 -nolisten tcp > /tmp/xvfb.log 2>&1 &
  sleep 1
fi
envs=(DISPLAY=$D GDK_BACKEND=x11 XDG_RUNTIME_DIR=/tmp/xdg-ubuntu TSUMAMI_KEY_STORE=file TSUMAMI_NO_OUTPUT=1 TSUMAMI_NO_PORTMAP=1
  TSUMAMI_DATA_DIR=$HOME/net/data-$name TSUMAMI_TITLE=$name "TSUMAMI_POS=${POS:-0,0,960,540}" "TSUMAMI_AUTO=$auto"
  "RUST_LOG=info,wgpu_core=warn,wgpu_hal=warn,naga=warn,str0m=warn" ${EXTRA_ENV:-})
if [ "$ns" = - ]; then
  nohup env "${envs[@]}" $BIN > ~/net/$name.log 2>&1 &
else
  nohup sudo ip netns exec $ns sudo -u ubuntu env "${envs[@]}" $BIN > ~/net/$name.log 2>&1 &
fi
echo started $name

#!/bin/sh
# 共有フォルダのリポジトリを VM のローカルにコピーして、Tsumami Studio をビルド・起動する(VM 内で実行する).
#   sh /media/sf_tsumami-studio/tools/vm/run-linux.sh ["自動操作"]
# 自動操作は TSUMAMI_AUTO(app/src-tauri/src/auto.rs). UI は Mac でビルドした app/frontend/dist を使う
# ログは ~/tsumami-studio/out/run.log と、共有フォルダの tools/vm/local/out/linux.log
set -eu
SRC=/media/sf_tsumami-studio
DST="$HOME/tsumami-studio"
mkdir -p "$DST"
rsync -a --delete --exclude target --exclude node_modules --exclude .git --exclude 'app/frontend/project/target' \
  --exclude 'app/frontend/target' --exclude 'tools/vm/local' --exclude 'tools/deps/local' "$SRC/" "$DST/"
cd "$DST"
mkdir -p out
. "$HOME/.cargo/env"
cargo build -p tsumami-studio
{
  echo "[env] $(lsb_release -ds 2>/dev/null) / XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-}"
  TSUMAMI_AUTO="${1:-}" TSUMAMI_DATA_DIR="$HOME/.tsumami-test" ./target/debug/tsumami-studio 2>&1
} | tee out/run.log
mkdir -p "$SRC/tools/vm/local/out" && cp out/run.log "$SRC/tools/vm/local/out/linux.log"

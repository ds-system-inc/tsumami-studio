#!/bin/sh
# Ubuntu の検証用 VM に、Tsumami Studio のビルドに必要なものを入れる(VM 内で実行する).
#   sh /media/sf_tsumami-studio/tools/vm/setup-linux.sh
set -eu
sudo apt update
# Tauri 2 の前提(https://v2.tauri.app/start/prerequisites/)
sudo apt install -y libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev \
  libayatana-appindicator3-dev librsvg2-dev rsync mesa-utils vulkan-tools
# 音声(cpal / ALSA)、Opus(cmake)、OpenH264(nasm)、カメラ(V4L2)、画面の取り込み(PipeWire・xcb)
sudo apt install -y libasound2-dev cmake nasm libclang-dev libv4l-dev libpipewire-0.3-dev libgbm-dev \
  libxcb1-dev libxrandr-dev libdbus-1-dev pkg-config
# X11 の表示の確認(Xephyr・マウスの操作)
sudo apt install -y xserver-xephyr xdotool
# 録画の MKV と RTMP 配信(システムの FFmpeg を使う)
sudo apt install -y ffmpeg
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
echo
echo "完了. 新しい端末を開いて(PATH を読み直すため)、次を実行してください:"
echo "  sh /media/sf_tsumami-studio/tools/vm/run-linux.sh"

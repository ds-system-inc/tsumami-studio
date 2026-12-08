#!/bin/sh
# Mac から SSH で Win11Dev の Tsumami Studio をビルド・起動し、数秒後に VM の画面を撮る.
#   tools/vm/ssh-windows.sh ["自動操作"]
# 前提: setup-ssh-windows.ps1 を実行済み、Windows にログイン済み(タスク TsumamiPoc でデスクトップに表示する)
# 接続先(ユーザー名@IP)は環境変数 WIN_HOST か tools/vm/local/win-host.txt. 撮影画像は tools/vm/local/out/windows.png
# 追加の環境変数は WIN_ENV="名前=値,名前=値"
set -eu
cd "$(dirname "$0")"
mkdir -p local/out
HOST=${WIN_HOST:-$(cat local/win-host.txt 2>/dev/null || true)}
[ -n "$HOST" ] || { echo "WIN_HOST か tools/vm/local/win-host.txt に接続先(ユーザー名@IP)を書いてください"; exit 1; }
SSH="ssh -o BatchMode=yes $HOST"
PRE='[Console]::OutputEncoding = [Text.Encoding]::UTF8; $env:Path += ";$env:USERPROFILE\.cargo\bin;C:\Program Files\CMake\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Links;C:\Program Files\NASM";'
$SSH "$PRE"' Get-Process tsumami-studio -ErrorAction SilentlyContinue | Stop-Process -Force;
  robocopy \\VBoxSvr\tsumami-studio C:\tsumami-poc\studio /MIR /XD target node_modules .git local /NFL /NDL /NJH /NJS /NP | Out-Null;
  Copy-Item C:\tsumami-poc\studio\tools\vm\launch-windows.ps1 C:\tsumami-poc\launch.ps1 -Force;
  Set-Location C:\tsumami-poc\studio;
  cargo build -p tsumami-studio 2>&1 | ForEach-Object { "$_" } | Select-String -Pattern "^(error|warning)" -Context 0,8 | Select-Object -First 20' | tee /tmp/tsumami-win-build.txt || true
# PowerShell の終了コードは当てにならないので、エラー行の有無でビルドの成否を見る
if grep -q "^> *error" /tmp/tsumami-win-build.txt; then echo "ビルドに失敗しました"; exit 1; fi
$SSH "Set-Content C:\tsumami-poc\args.txt '${1:-}'; Set-Content C:\tsumami-poc\env.txt '$(echo "${WIN_ENV:-}" | tr , "\n")'; Start-ScheduledTask -TaskName TsumamiPoc"
sleep "${WAIT:-12}"
# 画面が消灯していると撮影に失敗したり古い画面が返ったりするので、Shift を送って起こしてから撮る
VBoxManage controlvm Win11Dev keyboardputscancode 2a aa
sleep 3
VBoxManage controlvm Win11Dev screenshotpng local/out/windows.png
echo "tools/vm/local/out/windows.png"

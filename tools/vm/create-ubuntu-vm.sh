#!/bin/sh
# Linux の検証用 VM (VirtualBox, Ubuntu 24.04 Desktop) を作り、自動インストールする. macOS ホストで実行する.
#
# 事前に用意するもの:
#   - ISO: ~/VirtualBox VMs/iso/ubuntu-24.04.5.1-desktop-amd64.iso
#   - VM 内のユーザー tsumami のパスワードを書いたファイル: ~/.config/tsumami-vm/ubuntu-password
#     (このスクリプトはファイルの場所を VirtualBox に渡すだけで、中身は読まない)
set -eu
NAME=tsumami-ubuntu
ISO="$HOME/VirtualBox VMs/iso/ubuntu-24.04.5.1-desktop-amd64.iso"
PASSWORD_FILE="$HOME/.config/tsumami-vm/ubuntu-password"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
DISK="$HOME/VirtualBox VMs/$NAME/$NAME.vdi"

[ -f "$ISO" ] || { echo "ISO がありません: $ISO"; exit 1; }
[ -f "$PASSWORD_FILE" ] || { echo "パスワードファイルがありません: $PASSWORD_FILE"; exit 1; }
if VBoxManage showvminfo "$NAME" >/dev/null 2>&1; then
  echo "VM $NAME は既にあります"; exit 1
fi

VBoxManage createvm --name "$NAME" --ostype Ubuntu24_LTS_64 --register
# 3D アクセラレーションは切る. macOS ホストでは VirtualBox の 3D が OpenGL 2.1 で動き、
# 画面の出力が実装されていないため、Ubuntu の画面にノイズが乗る(ゲストはソフトウェア描画になる)
VBoxManage modifyvm "$NAME" \
  --memory 8192 --cpus 6 --firmware efi \
  --graphicscontroller vmsvga --vram 128 --accelerate-3d off \
  --nic1 nat --clipboard-mode bidirectional --audio-enabled off
VBoxManage createmedium disk --filename "$DISK" --size 61440 --format VDI
VBoxManage storagectl "$NAME" --name SATA --add sata --controller IntelAhci --portcount 2
VBoxManage storageattach "$NAME" --storagectl SATA --port 0 --device 0 --type hdd --medium "$DISK"

# リポジトリを共有フォルダにする(VM 内では /media/sf_tsumami-studio に自動マウントされる)
VBoxManage sharedfolder add "$NAME" --name tsumami-studio --hostpath "$REPO" --automount

VBoxManage unattended install "$NAME" \
  --iso="$ISO" \
  --user=tsumami --full-user-name="Tsumami" --password-file="$PASSWORD_FILE" \
  --hostname=tsumami-ubuntu.local \
  --locale=ja_JP --country=JP --time-zone=Asia/Tokyo \
  --install-additions \
  --post-install-command="usermod -aG vboxsf tsumami" \
  --start-vm=gui

echo "インストールを開始しました. 完了まで 15〜30 分ほどかかります."

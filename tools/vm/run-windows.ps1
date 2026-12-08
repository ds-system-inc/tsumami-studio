# 共有フォルダのリポジトリを VM のローカルにコピーして、Tsumami Studio をビルド・起動する.
#   \\VBoxSvr\tsumami-studio\tools\vm\run-windows.ps1 ["自動操作"]
# UI は Mac でビルドした app\frontend\dist を使う. ログは C:\tsumami-poc\studio\out\run.log
$ErrorActionPreference = 'Stop'
$src = '\\VBoxSvr\tsumami-studio'
$dst = 'C:\tsumami-poc\studio'
robocopy $src $dst /MIR /XD target node_modules .git local /NFL /NDL /NJH /NJS /NP | Out-Null
if ($LASTEXITCODE -ge 8) { throw "robocopy に失敗しました ($LASTEXITCODE)" }
Set-Location $dst
New-Item -ItemType Directory -Force out | Out-Null
cargo build -p tsumami-studio
if ($LASTEXITCODE -ne 0) { throw 'ビルドに失敗しました' }
$env:TSUMAMI_AUTO = $args -join ','
$env:TSUMAMI_DATA_DIR = "$env:LOCALAPPDATA\tsumami-test"
$ErrorActionPreference = 'Continue'
& .\target\debug\tsumami-studio.exe 2>&1 | Tee-Object -FilePath "out\run.log"

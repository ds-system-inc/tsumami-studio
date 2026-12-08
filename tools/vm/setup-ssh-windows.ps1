# Win11Dev に OpenSSH Server を入れ、Mac から公開鍵だけでログインできるようにする.
# 管理者の PowerShell で実行する:
#   Set-ExecutionPolicy -Scope Process Bypass; \\VBoxSvr\tsumami-studio\tools\vm\setup-ssh-windows.ps1 -AllowFrom <Mac の IP>
# - 接続を許すのは -AllowFrom の IP(Mac の IP)だけ. パスワードでのログインは禁止する
# - SSH から起動したアプリはデスクトップに出ないため、ログイン中のデスクトップで起動するタスク TsumamiPoc も作る
param([Parameter(Mandatory = $true)][string]$AllowFrom)
$ErrorActionPreference = 'Stop'

# 32 ビット版の PowerShell (x86) では Windows の機能を正しく追加できないので、64 ビット版で実行し直す
if ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess) {
    Write-Host '32 ビット版の PowerShell なので、64 ビット版で実行し直します'
    & "$env:WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -AllowFrom $AllowFrom
    exit $LASTEXITCODE
}

Write-Host '== OpenSSH Server =='
$cap = Get-WindowsCapability -Online | Where-Object Name -like 'OpenSSH.Server*'
if (-not $cap) { throw 'OpenSSH.Server の機能が見つかりません' }
Write-Host "$($cap.Name): $($cap.State)"
if ($cap.State -ne 'Installed') {
    # InstallPending のまま止まっていることがあるので、追加をやり直す
    try { Add-WindowsCapability -Online -Name $cap.Name | Out-Null } catch { Write-Host "Windows の機能として追加できませんでした: $_" }
}
if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) {
    # Windows の機能として入らない場合は、Microsoft 公式の Win32-OpenSSH を winget で入れる
    Write-Host 'winget で Microsoft.OpenSSH.Preview を入れます'
    winget install --id Microsoft.OpenSSH.Preview -e --accept-source-agreements --accept-package-agreements
}
if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) { throw 'sshd サービスが作られていません' }
Set-Service sshd -StartupType Automatic
Start-Service sshd

Write-Host '== 公開鍵 =='
$pub = (Get-Content (Join-Path $PSScriptRoot 'local\mac-id_rsa.pub') -Raw).Trim()
# 管理者グループのユーザーは administrators_authorized_keys が使われるので、両方に書く
$adminKeys = 'C:\ProgramData\ssh\administrators_authorized_keys'
$userKeys = Join-Path $env:USERPROFILE '.ssh\authorized_keys'
New-Item -ItemType Directory -Force (Split-Path $userKeys) | Out-Null
foreach ($f in @($adminKeys, $userKeys)) {
    if (-not (Test-Path $f) -or -not ((Get-Content $f -Raw) -like "*$pub*")) { Add-Content -Path $f -Value $pub -Encoding ascii }
}
icacls $adminKeys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

Write-Host '== パスワードでのログインを禁止 =='
$conf = 'C:\ProgramData\ssh\sshd_config'
$text = Get-Content $conf -Raw
$text = $text -replace '(?m)^#?\s*PasswordAuthentication\s+\w+', 'PasswordAuthentication no'
if ($text -notmatch '(?m)^PasswordAuthentication no') { $text = "PasswordAuthentication no`r`n" + $text }
Set-Content -Path $conf -Value $text -Encoding ascii
# ログインシェルを PowerShell にする
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Value "$env:WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe" -PropertyType String -Force | Out-Null
Restart-Service sshd

Write-Host "== ファイアウォール: $AllowFrom からだけ許可 =="
$rule = Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue
if (-not $rule) {
    New-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -DisplayName 'OpenSSH Server (sshd)' -Direction Inbound -Protocol TCP -LocalPort 22 -Action Allow | Out-Null
}
Set-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -RemoteAddress $AllowFrom -Profile Any -Enabled True
# インストーラーが別の名前で作った、22 番ポートをすべての接続元に開ける規則は無効にする
Get-NetFirewallPortFilter -Protocol TCP | Where-Object LocalPort -eq '22' | Get-NetFirewallRule |
    Where-Object { $_.Name -ne 'OpenSSH-Server-In-TCP' -and $_.Direction -eq 'Inbound' -and $_.Enabled -eq 'True' } |
    ForEach-Object { Write-Host "無効にします: $($_.DisplayName)"; Disable-NetFirewallRule -Name $_.Name }

Write-Host '== デスクトップで検証用アプリを起動するタスク TsumamiPoc =='
New-Item -ItemType Directory -Force 'C:\tsumami-poc' | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'launch-windows.ps1') 'C:\tsumami-poc\launch.ps1' -Force
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -ExecutionPolicy Bypass -WindowStyle Minimized -File C:\tsumami-poc\launch.ps1'
$principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType Interactive
Register-ScheduledTask -TaskName 'TsumamiPoc' -Action $action -Principal $principal -Force | Out-Null

$ip = (Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -like '192.168.*' } | Select-Object -First 1).IPAddress
Write-Host ''
Write-Host "完了. Mac から: ssh $env:USERNAME@$ip"

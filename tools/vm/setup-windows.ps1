# Windows の検証用 VM に、検証用アプリのビルドに必要なものを入れる.
# 管理者の PowerShell で実行する(途中で UAC の確認が出ます):
#   Set-ExecutionPolicy -Scope Process Bypass; \\VBoxSvr\tsumami-studio\tools\vm\setup-windows.ps1
$ErrorActionPreference = 'Stop'

# 32 ビット版の PowerShell (x86) では Windows の機能を正しく追加できないので、64 ビット版で実行し直す
if ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess) {
    Write-Host '32 ビット版の PowerShell なので、64 ビット版で実行し直します'
    & "$env:WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath
    exit $LASTEXITCODE
}

Write-Host '== Rust (rustup) =='
if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
    winget install --id Rustlang.Rustup -e --accept-source-agreements --accept-package-agreements
} else {
    Write-Host 'rustup はインストール済み'
}

Write-Host '== Visual Studio Build Tools (C++ によるデスクトップ開発) =='
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$hasVc = (Test-Path $vswhere) -and (& $vswhere -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath)
if (-not $hasVc) {
    winget install --id Microsoft.VisualStudio.2022.BuildTools -e --accept-source-agreements --accept-package-agreements `
        --override '--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
} else {
    Write-Host 'C++ Build Tools はインストール済み'
}

Write-Host '== CMake(Opus のビルド)・NASM(OpenH264)=='
if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) { winget install --id Kitware.CMake -e --accept-source-agreements --accept-package-agreements }
if (-not (Get-Command nasm -ErrorAction SilentlyContinue)) { winget install --id NASM.NASM -e --accept-source-agreements --accept-package-agreements }

Write-Host '== WebView2 Runtime =='
$wv2 = Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue
if ($wv2) { Write-Host "WebView2 $($wv2.pv)" } else { Write-Host 'WebView2 が見つかりません. https://developer.microsoft.com/microsoft-edge/webview2/ から Evergreen Runtime を入れてください' }

Write-Host ''
Write-Host '完了. 新しい PowerShell を開いて(PATH を読み直すため)、次を実行してください:'
Write-Host '  rustup default stable-msvc'
Write-Host '  \\VBoxSvr\tsumami-studio\tools\vm\run-windows.ps1'

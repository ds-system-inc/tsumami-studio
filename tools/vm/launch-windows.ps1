# タスク TsumamiPoc から、ログイン中のデスクトップで Tsumami Studio を起動する.
# 自動操作は C:\tsumami-poc\args.txt から読む. ログは C:\tsumami-poc\studio\out\run.log
$dir = 'C:\tsumami-poc\studio'
$env:TSUMAMI_AUTO = (Get-Content 'C:\tsumami-poc\args.txt' -Raw -ErrorAction SilentlyContinue)
if ($env:TSUMAMI_AUTO) { $env:TSUMAMI_AUTO = $env:TSUMAMI_AUTO.Trim() }
$env:TSUMAMI_DATA_DIR = "$env:LOCALAPPDATA\tsumami-test"
# 追加の環境変数(C:\tsumami-poc\env.txt. 1 行に「名前=値」. ssh-windows.sh の WIN_ENV から書く)
Get-Content 'C:\tsumami-poc\env.txt' -ErrorAction SilentlyContinue | Where-Object { $_ -match '^\s*([^=\s]+)=(.*)$' } | ForEach-Object { Set-Item "env:$($Matches[1])" $Matches[2].Trim() }
Set-Location $dir
New-Item -ItemType Directory -Force out | Out-Null
$p = Start-Process -FilePath "$dir\target\debug\tsumami-studio.exe" -PassThru -NoNewWindow `
    -RedirectStandardError "out\run.log" -RedirectStandardOutput "out\run.out.log"
$p.Id | Set-Content 'C:\tsumami-poc\pid.txt'

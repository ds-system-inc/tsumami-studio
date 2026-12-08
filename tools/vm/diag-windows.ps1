# SSH につながらないときの診断. 結果を local\out\win-diag.txt に書く(Mac から読む)
$out = Join-Path $PSScriptRoot 'local\out\win-diag.txt'
& {
    '== sshd =='; Get-Service sshd | Format-List Name, Status, StartType
    '== listen 22 =='; Get-NetTCPConnection -LocalPort 22 -State Listen -ErrorAction SilentlyContinue | Format-Table LocalAddress, LocalPort, OwningProcess
    '== IP =='; Get-NetIPAddress -AddressFamily IPv4 | Format-Table InterfaceAlias, IPAddress
    '== network profile =='; Get-NetConnectionProfile | Format-List Name, InterfaceAlias, NetworkCategory
    '== firewall profiles =='; Get-NetFirewallProfile | Format-Table Name, Enabled, DefaultInboundAction, AllowLocalFirewallRules
    '== rules for port 22 =='
    Get-NetFirewallPortFilter -Protocol TCP | Where-Object LocalPort -eq '22' | Get-NetFirewallRule |
        ForEach-Object { $a = $_ | Get-NetFirewallAddressFilter; [pscustomobject]@{Name = $_.Name; Enabled = $_.Enabled; Action = $_.Action; Profile = $_.Profile; Remote = ($a.RemoteAddress -join ',') } } | Format-Table -AutoSize
    '== security products =='
    Get-CimInstance -Namespace root/SecurityCenter2 -ClassName FirewallProduct -ErrorAction SilentlyContinue | Format-Table displayName
    Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntiVirusProduct -ErrorAction SilentlyContinue | Format-Table displayName
    '== sshd log =='; Get-WinEvent -LogName 'OpenSSH/Operational' -MaxEvents 10 -ErrorAction SilentlyContinue | Format-Table TimeCreated, Message -Wrap
    '== test local =='; Test-NetConnection 127.0.0.1 -Port 22 | Format-List TcpTestSucceeded
} *>&1 | Out-String -Width 200 | Set-Content -Path $out -Encoding utf8
Write-Host "書き出しました: $out"

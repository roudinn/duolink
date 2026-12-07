$ErrorActionPreference = 'Stop'
try {
    $names = @('DuoLink-v3-Tunnel', 'DuoLink-v3-App')
    $rules = @(Get-NetFirewallRule -PolicyStore ActiveStore -Name $names -ErrorAction SilentlyContinue)
    $tunnel = $rules | Where-Object {
        $_.Name -eq $names[0] -and $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' -and $_.Profile.ToString() -eq 'Any'
    } | Select-Object -First 1
    $app = $rules | Where-Object {
        $_.Name -eq $names[1] -and $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' -and $_.Profile.ToString() -eq 'Any'
    } | Select-Object -First 1
    if (-not $tunnel -or -not $app) { exit 1 }

    $port = $tunnel | Get-NetFirewallPortFilter | Select-Object -First 1
    $appPort = $app | Get-NetFirewallPortFilter | Select-Object -First 1
    $program = ($app | Get-NetFirewallApplicationFilter | Select-Object -First 1).Program
    if (-not $port -or -not $appPort -or -not $program) { exit 1 }
    if ($port.Protocol -ne 'UDP' -or [string]$port.LocalPort -ne $env:DUOLINK_CHECK_PORT -or
        $appPort.Protocol -ne 'UDP' -or
        [Environment]::ExpandEnvironmentVariables($program) -ine $env:DUOLINK_CHECK_PROGRAM) { exit 1 }

    # An explicit Inbound Block rule takes precedence over Allow in Windows Firewall.
    $blocked = @(Get-NetFirewallApplicationFilter -PolicyStore ActiveStore -ErrorAction SilentlyContinue |
        Where-Object { $_.Program -and [Environment]::ExpandEnvironmentVariables($_.Program) -ieq $env:DUOLINK_CHECK_PROGRAM } |
        Get-NetFirewallRule -PolicyStore ActiveStore -ErrorAction SilentlyContinue |
        Where-Object { $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' })
    if ($blocked.Count -gt 0) { exit 1 }

    exit 0
}
catch {
    exit 2
}

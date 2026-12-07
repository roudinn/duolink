# Elevated part of DuoLink setup. Started by DuoLink.exe through a single UAC prompt.
# Every installer is verified against the SHA-256 pinned in DuoLink before it runs.
param(
    [string]$ViGEm = '',
    [string]$ViGEmSha = '',
    [switch]$Firewall,
    [int]$Port = 48170,
    [string]$Program = '',
    [string]$Log = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-Hash([string]$Path, [string]$Expected) {
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    if ($actual -ne $Expected.ToUpperInvariant()) { throw "Checksum mismatch: $Path" }
}

function New-AdminTempDir {
    $root = Join-Path $env:SystemRoot 'Temp'
    $dir = Join-Path $root ("duolink-" + [Guid]::NewGuid().ToString('N'))
    $created = New-Item -ItemType Directory -Path $dir -Force
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in 'S-1-5-18', 'S-1-5-32-544') {
        $id = New-Object System.Security.Principal.SecurityIdentifier($sid)
        $rule = New-Object System.Security.AccessControl.FileSystemAccessRule(
            $id,
            [System.Security.AccessControl.FileSystemRights]::FullControl,
            ([System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit),
            [System.Security.AccessControl.PropagationFlags]::None,
            [System.Security.AccessControl.AccessControlType]::Allow
        )
        $acl.AddAccessRule($rule)
    }
    Set-Acl -LiteralPath $created.FullName -AclObject $acl
    return $created.FullName
}

$transcriptStarted = $false
$stageDir = $null

try {
    if ($Log) {
        Start-Transcript -LiteralPath $Log -Force | Out-Null
        $transcriptStarted = $true
    }
    $restartNeeded = $false
    if ($ViGEm) {
        # Copy into an admin-only directory before hashing so a non-admin process
        # cannot swap the installer between verification and execution (TOCTOU).
        $stageDir = New-AdminTempDir
        $staged = Join-Path $stageDir 'ViGEmBus_Setup.exe'
        Copy-Item -LiteralPath $ViGEm -Destination $staged -Force
        Assert-Hash $staged $ViGEmSha
        Write-Output 'Installing ViGEmBus'
        $exitCode = -1
        for ($attempt = 1; $attempt -le 3; $attempt++) {
            $process = Start-Process -FilePath $staged -ArgumentList '/exenoui', '/qn', '/norestart' -WindowStyle Hidden -PassThru
            if (-not $process.WaitForExit(180000)) {
                try { $process.Kill() } catch {}
                throw 'ViGEmBus installer timed out after 180s'
            }
            $exitCode = $process.ExitCode
            # 1618: another Windows Installer session is in progress; retry briefly.
            if ($exitCode -eq 1618 -and $attempt -lt 3) {
                Write-Output "Windows Installer busy (1618), retrying ($attempt/3)..."
                Start-Sleep -Seconds 5
                continue
            }
            break
        }
        # 0: success, 1638: same/newer version already installed, 3010/1641: reboot needed.
        if ($exitCode -notin 0, 1638, 3010, 1641) { throw "ViGEmBus installer exited with code $exitCode" }
        $restartNeeded = $exitCode -in 3010, 1641
    }
    if ($Firewall) {
        Write-Output 'Configuring firewall'
        # Firewall setup is best-effort: if the service is disabled or the call
        # is denied, the ports are not being filtered, so streaming still works.
        # Never let a firewall error abort the install/stream start.
        try {
            try {
                Get-NetFirewallRule -Name 'DuoLink-v1-*', 'DuoLink-v2-*', 'DuoLink-v3-*' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
            } catch {}
            # A rule left over from a dismissed Windows prompt would block DuoLink outright.
            if ($Program) {
                try {
                    Get-NetFirewallApplicationFilter -Program $Program -ErrorAction SilentlyContinue |
                        Get-NetFirewallRule -ErrorAction SilentlyContinue |
                        Where-Object { $_.Action -eq 'Block' -and $_.Direction -eq 'Inbound' } |
                        Remove-NetFirewallRule -ErrorAction SilentlyContinue
                } catch {}
            }
            # One UDP port carries the whole stream. Sunshine itself only listens on 127.0.0.1.
            New-NetFirewallRule -Name 'DuoLink-v3-Tunnel' -DisplayName 'DuoLink' -Direction Inbound -Action Allow `
                -Protocol UDP -LocalPort $Port -Profile Any | Out-Null
            if ($Program) {
                New-NetFirewallRule -Name 'DuoLink-v3-App' -DisplayName 'DuoLink (приложение)' -Direction Inbound -Action Allow `
                    -Program $Program -Protocol UDP -Profile Any | Out-Null
            }
        }
        catch {
            Write-Output "Firewall setup skipped (not fatal): $($_.Exception.Message)"
        }
    }
    if ($restartNeeded) { exit 20 }
    exit 0
}
catch {
    Write-Output $_.Exception.Message
    exit 1
}
finally {
    if ($stageDir -and (Test-Path -LiteralPath $stageDir)) {
        try { Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue } catch {}
    }
    if ($transcriptStarted) {
        try { Stop-Transcript | Out-Null } catch {}
    }
}

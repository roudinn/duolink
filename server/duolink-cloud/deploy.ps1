# One-click deploy for DuoLink Cloud on Cloudflare Workers Free Plan (0 RUB/month, no credit card).
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "=== DuoLink Cloud Deploy (Cloudflare Workers Free Plan) ===" -ForegroundColor Cyan

if (-not (Get-Command npx -ErrorAction SilentlyContinue)) {
    Write-Error "Node.js (npx) is required. Install Node.js LTS from https://nodejs.org"
}

Write-Host "`n[1/4] Checking Cloudflare login..." -ForegroundColor Yellow
npx --yes wrangler whoami
if ($LASTEXITCODE -ne 0) {
    Write-Host "Opening browser to log in to Cloudflare (free account, no card needed)..." -ForegroundColor Green
    npx --yes wrangler login
    if ($LASTEXITCODE -ne 0) { throw "Cloudflare login failed." }
}

Write-Host "`n[2/4] Ensuring D1 SQLite database 'duolink-cloud' exists..." -ForegroundColor Yellow
$toml = Get-Content ".\wrangler.toml" -Raw
if ($toml -match "REPLACE_WITH_D1_DATABASE_ID") {
    $createOut = npx --yes wrangler d1 create duolink-cloud 2>&1 | Out-String
    Write-Host $createOut
    if ($createOut -match 'database_id\s*=\s*"([0-9a-fA-F-]+)"') {
        $dbId = $Matches[1]
    } else {
        $listOut = npx --yes wrangler d1 list --json 2>&1 | Out-String
        $dbs = $listOut | ConvertFrom-Json
        $found = $dbs | Where-Object { $_.name -eq "duolink-cloud" } | Select-Object -First 1
        if (-not $found) { throw "Could not find or create D1 database 'duolink-cloud'." }
        $dbId = $found.uuid
    }
    $toml = $toml -replace "REPLACE_WITH_D1_DATABASE_ID", $dbId
    Set-Content ".\wrangler.toml" $toml -Encoding UTF8
    Write-Host "Updated wrangler.toml with database_id = $dbId" -ForegroundColor Green
}

Write-Host "`n[3/4] Applying SQLite schema..." -ForegroundColor Yellow
npx --yes wrangler d1 execute duolink-cloud --remote --file=.\schema.sql
if ($LASTEXITCODE -ne 0) { throw "Failed to apply D1 schema." }

Write-Host "`n[4/4] Deploying Worker + Durable Object RelayHub..." -ForegroundColor Yellow
$deployOut = npx --yes wrangler deploy 2>&1 | Out-String
Write-Host $deployOut
if ($LASTEXITCODE -ne 0) { throw "Worker deployment failed." }

if ($deployOut -match '(https://[a-zA-Z0-9.-]+\.workers\.dev)') {
    $workerUrl = $Matches[1]
    Write-Host "`nSUCCESS! Your free 24/7 DuoLink Cloud URL:" -ForegroundColor Green
    Write-Host "  $workerUrl" -ForegroundColor White
    Write-Host "`nPaste this URL in DuoLink -> Настройки -> Сеть -> Облачный узел" -ForegroundColor Cyan
    Write-Host "Or bake it into builds via: `$env:DUOLINK_CLOUD_URL = '$workerUrl'" -ForegroundColor DarkGray
}

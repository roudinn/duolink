# Launches two independent DuoLink instances (separate profiles) to test chats, groups,
# calls and screen share with yourself on one PC.
#   powershell -ExecutionPolicy Bypass -File scripts\dev-two.ps1 [-Build]
param([switch]$Build)

$repo = Split-Path -Parent $PSScriptRoot
$cmake = "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin"
if ($Build) {
    $env:PATH = "$cmake;$env:PATH"
    Push-Location $repo
    cargo build
    if ($LASTEXITCODE -ne 0) { Pop-Location; exit $LASTEXITCODE }
    Pop-Location
}
$exe = Join-Path $repo "target\debug\duolink.exe"
if (-not (Test-Path $exe)) { throw "Нет $exe — запустите с -Build." }

Get-Process -Name duolink, DuoLink -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 400

$env:DUOLINK_PORTABLE = "1"
$env:DUOLINK_NO_UPDATE = "1"
foreach ($name in "A", "B") {
    $env:DUOLINK_DATA_DIR = Join-Path $repo ".qa\$name"
    New-Item -ItemType Directory -Path $env:DUOLINK_DATA_DIR -Force | Out-Null
    Start-Process -FilePath $exe -WorkingDirectory $repo
    Start-Sleep -Milliseconds 900
}
Write-Output "Запущено 2 окна: профиль A и профиль B (.qa\A, .qa\B)."
Write-Output "В каждом задайте ник, затем в одном скопируйте 'код друга' (Настройки) и добавьте им другой профиль."

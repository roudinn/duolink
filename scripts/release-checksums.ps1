param(
    [Parameter(Mandatory)]
    [string[]]$Assets,
    [Parameter(Mandatory)]
    [string]$Output
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
$resolved = foreach ($asset in $Assets) {
    if (-not (Test-Path -LiteralPath $asset -PathType Leaf)) {
        throw "Release asset not found or not a file: $asset"
    }
    $item = Get-Item -LiteralPath $asset
    if (-not [string]::Equals($item.FullName, $outputPath, 'OrdinalIgnoreCase')) {
        $item
    }
}
$files = [Collections.Generic.List[IO.FileInfo]]::new()
foreach ($item in $resolved) { $files.Add($item) }
if ($files.Count -eq 0) {
    throw 'No release asset files to hash'
}
$files.Sort([Comparison[IO.FileInfo]]{ param($a, $b) [StringComparer]::Ordinal.Compare($a.Name, $b.Name) })
if (($files | Group-Object Name | Where-Object Count -gt 1)) {
    throw 'Release asset names must be unique'
}

$lines = foreach ($file in $files) {
    $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $($file.Name)"
}
$parent = [System.IO.Path]::GetDirectoryName($outputPath)
if ($parent -and -not (Test-Path -LiteralPath $parent)) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
}
$tmp = "$outputPath.tmp.$([Guid]::NewGuid().ToString('N'))"
try {
    [IO.File]::WriteAllText($tmp, ($lines -join "`n") + "`n", (New-Object Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $outputPath -Force
}
finally {
    if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
}

param(
    [string]$Version
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

if (-not $Version) {
    $toml = Get-Content -Raw "Cargo.toml"
    if ($toml -match 'version\s*=\s*"([^"]+)"') {
        $Version = "v$($Matches[1])"
    } else {
        throw "Could not determine workspace version from Cargo.toml"
    }
}

cargo build --release --workspace
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$distDir = Join-Path $PSScriptRoot "..\dist"
$stageName = "socksoverrdp-rs-$Version-x86_64-pc-windows-msvc"
$stageDir = Join-Path $distDir $stageName
$zipPath = Join-Path $distDir "$stageName.zip"

if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item "target\release\RdpSessionHelper.exe" $stageDir
Copy-Item "target\release\socks_over_rdp_plugin.dll" $stageDir
Copy-Item "README.md" $stageDir

Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipPath
Remove-Item -Recurse -Force $stageDir

$hash = (Get-FileHash -Algorithm SHA256 $zipPath).Hash.ToLowerInvariant()
$sumLine = "$hash  $stageName.zip"
Set-Content -Encoding Ascii -Path (Join-Path $distDir "SHA256SUMS.txt") -Value $sumLine

Write-Host "Packaged: $zipPath"
Write-Host "SHA256:   $sumLine"

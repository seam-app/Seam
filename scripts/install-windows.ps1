# Installs or updates Seam on Windows from the latest GitHub release.
#
#   irm https://raw.githubusercontent.com/zrscom/Seam/main/scripts/install-windows.ps1 | iex
#
# A download made here is not marked as coming from the internet, so the browser and
# SmartScreen warnings do not appear. Seam installs for the current user; no administrator
# rights are needed.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$repo = 'zrscom/Seam'
Write-Host 'Looking up the latest Seam release...'
$release = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest" -Headers @{ 'User-Agent' = 'seam-installer' }
$asset = $release.assets | Where-Object { $_.name -like '*_x64-setup.exe' } | Select-Object -First 1
if (-not $asset) { throw 'Could not find a Windows installer in the latest release.' }

$installer = Join-Path $env:TEMP $asset.name
Write-Host "Downloading $($asset.name)..."
Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $installer -UseBasicParsing

try {
    Write-Host 'Installing...'
    # /S: silent. The installer closes a running copy of Seam by itself.
    $process = Start-Process -FilePath $installer -ArgumentList '/S' -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "The installer failed with code $($process.ExitCode)." }
} finally {
    Remove-Item $installer -Force -ErrorAction SilentlyContinue
}

$dir = Join-Path $env:LOCALAPPDATA 'Seam'
$app = Get-ChildItem -Path $dir -Filter '*.exe' -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -notlike 'unins*' } | Select-Object -First 1
if ($app) {
    Start-Process -FilePath $app.FullName
    Write-Host "Seam $($release.tag_name) is installed and running."
} else {
    Write-Host "Seam $($release.tag_name) is installed. Start it from the Start menu."
}

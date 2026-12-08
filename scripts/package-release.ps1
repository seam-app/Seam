# Builds the Windows installer and the Mac source zip into installers\.
# When TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PATH is set in the environment,
# also produces the signed Tauri v2 updater signature (.exe.sig) bound to the app version.
# Usage: powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1
# Commit first: the zip contains HEAD, and the installer must match it.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if (git status --porcelain) { throw 'Commit or discard changes first, so that the installer and the zip match.' }
    $version = (Get-Content app\src-tauri\tauri.conf.json -Raw | ConvertFrom-Json).version
    $workspaceVersion = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
    $appCargoVersion = (Select-String -Path app\src-tauri\Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
    if ($version -ne $workspaceVersion -or $version -ne $appCargoVersion) {
        throw "Version mismatch: Cargo.toml=$workspaceVersion, app/src-tauri/Cargo.toml=$appCargoVersion, tauri.conf.json=$version"
    }

    $target = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).target_directory
    $hasSigningKey = (-not [string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY)) -or (-not [string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY_PATH))

    $tempConfig = $null
    Push-Location app\src-tauri
    try {
        if ($hasSigningKey) {
            Write-Host "Signing key detected in environment: building NSIS installer + signed updater artifact (.exe.sig)..."
            $tempConfig = Join-Path ([System.IO.Path]::GetTempPath()) ("seam-updater-cfg-" + [guid]::NewGuid().ToString() + ".json")
            [System.IO.File]::WriteAllText($tempConfig, '{"bundle":{"createUpdaterArtifacts":true}}')
            cargo tauri build --bundles nsis --config $tempConfig
        } else {
            Write-Host "TAURI_SIGNING_PRIVATE_KEY not set: building local NSIS installer only (no .exe.sig updater artifact)."
            cargo tauri build --bundles nsis
        }
    } finally {
        Pop-Location
        if ($tempConfig -and (Test-Path $tempConfig)) {
            Remove-Item $tempConfig -Force -ErrorAction SilentlyContinue
        }
    }
    if ($LASTEXITCODE -ne 0) { throw "cargo tauri build failed ($LASTEXITCODE)" }

    $out = Join-Path $root 'installers'
    New-Item -ItemType Directory -Force $out | Out-Null
    $nsisDir = Join-Path $target 'release\bundle\nsis'
    $setupExe = Join-Path $nsisDir "Seam_${version}_x64-setup.exe"
    Copy-Item $setupExe $out -Force

    if ($hasSigningKey) {
        $setupSig = "$setupExe.sig"
        if (-not (Test-Path $setupSig)) {
            throw "Expected updater signature at $setupSig, but it was not generated."
        }
        Copy-Item $setupSig $out -Force
    }

    git archive --format=zip -o (Join-Path $out "seam-$version-src.zip") HEAD
    if ($LASTEXITCODE -ne 0) { throw 'git archive failed' }
    Get-ChildItem $out -Filter "*$version*" | Select-Object Name, Length
} finally { Pop-Location }

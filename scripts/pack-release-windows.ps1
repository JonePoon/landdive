<#
.SYNOPSIS
    Package Landdive commercial Windows portable release ZIP, SHA256SUMS, and optional Inno Setup installer.
#>
[CmdletBinding()]
param(
    [string]$RepoRoot = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
    $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
}

# 1. Read version from Cargo.toml ([package] section)
$cargoPath = Join-Path $RepoRoot "Cargo.toml"
if (-not (Test-Path $cargoPath)) {
    throw "Cargo.toml not found at $cargoPath"
}

$version = $null
$inPackage = $false
foreach ($line in Get-Content -Path $cargoPath -Encoding UTF8) {
    if ($line -match '^\s*\[package\]\s*$') {
        $inPackage = $true
        continue
    }
    if ($inPackage -and $line -match '^\s*\[') {
        break
    }
    if ($inPackage -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
        $version = $Matches[1]
        break
    }
}
if (-not $version) {
    throw "Failed to parse [package] version from $cargoPath"
}

Write-Host "[pack-release] Detected Landdive version: v$version"

# 2. Verify required release files exist
$requiredFiles = @(
    "landdive.exe",
    "LICENSE",
    "THIRD_PARTY_NOTICES.txt",
    "README.md"
)

$sourcePaths = @()
foreach ($rel in $requiredFiles) {
    $full = Join-Path $RepoRoot $rel
    if (-not (Test-Path $full)) {
        throw "Required release file missing: $full"
    }
    $sourcePaths += $full
}

# 3. Prepare dist/ and build portable ZIP
$distDir = Join-Path $RepoRoot "dist"
New-Item -ItemType Directory -Force -Path $distDir | Out-Null

$zipName = "Landdive-v$version-windows-x86_64.zip"
$zipPath = Join-Path $distDir $zipName
if (Test-Path $zipPath) {
    Remove-Item -Force $zipPath
}

Compress-Archive -Path $sourcePaths -DestinationPath $zipPath -CompressionLevel Optimal
$zipInfo = Get-Item $zipPath
Write-Host ("[pack-release] Created {0} ({1:N0} bytes)" -f $zipPath, $zipInfo.Length)

# 4. Generate standard dist/SHA256SUMS (portable ZIP + landdive.exe)
$exePath = Join-Path $RepoRoot "landdive.exe"
$zipHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$exeHash = (Get-FileHash -Path $exePath -Algorithm SHA256).Hash.ToLowerInvariant()

$sumsLines = @(
    "$zipHash  $zipName",
    "$exeHash  landdive.exe"
)
$sumsPath = Join-Path $distDir "SHA256SUMS"
[System.IO.File]::WriteAllText($sumsPath, ($sumsLines -join "`n") + "`n", (New-Object System.Text.UTF8Encoding($false)))
Write-Host "[pack-release] Wrote $sumsPath"

# 5. Optional Inno Setup installer build if ISCC.exe is installed
$issPath = Join-Path $RepoRoot "packaging\windows\landdive.iss"
$isccCmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
$isccPath = if ($isccCmd) { $isccCmd.Source } else { $null }
if (-not $isccPath) {
    foreach ($candidate in @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 5\ISCC.exe"
    )) {
        if ($candidate -and (Test-Path $candidate)) {
            $isccPath = $candidate
            break
        }
    }
}

if ($isccPath -and (Test-Path $issPath)) {
    Write-Host "[pack-release] Found ISCC.exe at $isccPath; compiling $issPath ..."
    & $isccPath "/DMyAppVersion=$version" "/O$distDir" $issPath
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE"
    }
    Write-Host "[pack-release] Inno Setup installer compiled into $distDir"
} elseif (-not (Test-Path $issPath)) {
    Write-Host "[pack-release] Note: $issPath not found; skipping Inno Setup build."
} else {
    Write-Host "[pack-release] Note: ISCC.exe (Inno Setup) not found in PATH or standard Program Files paths; skipped installer build. Portable ZIP and SHA256SUMS are ready."
}

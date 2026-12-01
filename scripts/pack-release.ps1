<#
.SYNOPSIS
    Builds, audits, and packages a clean-room Hotline Windows release archive.
.DESCRIPTION
    Validates a SemVer version tag, optionally runs scripts/verify-release-gate.ps1,
    builds lean victory.exe and the GUI launcher with VICTORY_BUILD_LABEL set,
    stages Hotline's release layout, audits staging to guarantee zero game files
    or vendor DLLs, and produces Hotline-v<Version>-win64.zip + .sha256 under a
    git-ignored output directory (default: out\releases).
.PARAMETER Version
    SemVer release version (e.g., "0.1.0-dev.1", "0.1.0-rc.1", "0.1.0"). A leading
    "v" is accepted and stripped automatically.
.PARAMETER RunGate
    Run scripts\verify-release-gate.ps1 before building and packaging.
.PARAMETER SkipBuild
    Skip cargo build and package already-compiled binaries in target\release\.
.PARAMETER OutDir
    Destination directory for the release zip and .sha256 file. Defaults to
    <repo>\out\releases (ignored by .gitignore's /out/ rule).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [switch]$RunGate,
    [switch]$SkipBuild,
    [string]$OutDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

# --- 1. Validate SemVer ---
$cleanVersion = $Version.Trim()
if ($cleanVersion.StartsWith("v", [System.StringComparison]::OrdinalIgnoreCase)) {
    $cleanVersion = $cleanVersion.Substring(1)
}

if ($cleanVersion -notmatch '^\d+\.\d+\.\d+(-(dev|rc)\.\d+)?$') {
    throw "Invalid SemVer version '$Version'. Expected MAJOR.MINOR.PATCH[-dev.N|-rc.N] (e.g. 0.1.0-dev.1 or 0.1.0)."
}

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "out\releases"
}

Write-Host "Packaging Hotline v$cleanVersion" -ForegroundColor Cyan
Write-Host "Output directory: $OutDir" -ForegroundColor DarkGray

# --- 2. Optional Pre-Release Gate ---
if ($RunGate) {
    $gateScript = Join-Path $PSScriptRoot "verify-release-gate.ps1"
    Write-Host "Running pre-release verification gate..." -ForegroundColor Cyan
    & $gateScript
    if ($LASTEXITCODE -ne 0) {
        throw "verify-release-gate.ps1 failed with exit code $LASTEXITCODE. Aborting release packaging."
    }
} else {
    Write-Host "NOTE: -RunGate not passed; ensure scripts\verify-release-gate.ps1 passed before publishing." -ForegroundColor Yellow
}

# --- 3. Build Lean Binaries with VICTORY_BUILD_LABEL ---
if (-not $SkipBuild) {
    $prevBuildLabel = $env:VICTORY_BUILD_LABEL
    Push-Location $RepoRoot
    try {
        $env:VICTORY_BUILD_LABEL = $cleanVersion
        Write-Host "Building lean runtime (VICTORY_BUILD_LABEL=$cleanVersion)..." -ForegroundColor Cyan
        & cargo build --locked --release -p victory
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --locked --release -p victory failed (exit $LASTEXITCODE)."
        }

        Write-Host "Building GUI launcher (VICTORY_BUILD_LABEL=$cleanVersion)..." -ForegroundColor Cyan
        & cargo build --locked --release -p mangrove
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --locked --release -p mangrove failed (exit $LASTEXITCODE)."
        }
    } finally {
        if ($null -eq $prevBuildLabel) {
            Remove-Item Env:VICTORY_BUILD_LABEL -ErrorAction SilentlyContinue
        } else {
            $env:VICTORY_BUILD_LABEL = $prevBuildLabel
        }
        Pop-Location
    }
}

$victoryExe  = Join-Path $RepoRoot "target\release\victory.exe"
$launcherExe = Join-Path $RepoRoot "target\release\mangrove.exe"

foreach ($bin in @($victoryExe, $launcherExe)) {
    if (-not (Test-Path -LiteralPath $bin)) {
        throw "Required release binary not found: $bin"
    }
}

# --- 4. Stage Clean Release Folder ---
$packageBase = "Hotline-v$cleanVersion-win64"
$stageParent = Join-Path $OutDir ".staging-$packageBase"
$stageRoot   = Join-Path $stageParent $packageBase
$stagePlay   = Join-Path $stageRoot "play-hotline"
$stagePreset = Join-Path $stagePlay "presets"
$stageDocs   = Join-Path $stageRoot "docs"

if (Test-Path -LiteralPath $stageParent) {
    Remove-Item -LiteralPath $stageParent -Recurse -Force
}

New-Item -ItemType Directory -Path $stagePreset -Force | Out-Null
New-Item -ItemType Directory -Path $stageDocs -Force | Out-Null

# Top-level documentation & license
$rootFiles = @("README.md", "CHANGES.md", "CREDITS.md", "LICENSE")
foreach ($file in $rootFiles) {
    $src = Join-Path $RepoRoot $file
    if (-not (Test-Path -LiteralPath $src)) {
        throw "Required release document missing: $src"
    }
    Copy-Item -LiteralPath $src -Destination (Join-Path $stageRoot $file)
}

$hwDoc = Join-Path $RepoRoot "docs\HARDWARE-PROFILES.md"
if (-not (Test-Path -LiteralPath $hwDoc)) {
    throw "Required hardware profile guide missing: $hwDoc"
}
Copy-Item -LiteralPath $hwDoc -Destination (Join-Path $stageDocs "HARDWARE-PROFILES.md")

# Binaries: GUI launcher beside play-hotline\, victory.exe inside play-hotline\
Copy-Item -LiteralPath $launcherExe -Destination (Join-Path $stageRoot "Hotline.exe")
Copy-Item -LiteralPath $victoryExe  -Destination (Join-Path $stagePlay "victory.exe")

# Launcher scripts & presets (strict allowlist; never copy user local files or logs)
$srcPlayDir = Join-Path $RepoRoot "play-hotline"
Get-ChildItem -Path $srcPlayDir -File | Where-Object {
    $_.Extension -in @(".cmd", ".ps1")
} | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $stagePlay $_.Name)
}

$srcPresetsDir = Join-Path $srcPlayDir "presets"
if (-not (Test-Path -LiteralPath $srcPresetsDir)) {
    throw "Missing presets directory: $srcPresetsDir"
}
Get-ChildItem -Path $srcPresetsDir -File -Filter "*.txt" | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $stagePreset $_.Name)
}

# --- 5. Strict Clean-Room Staging Audit ---
$allowedExes = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
[void]$allowedExes.Add("Hotline.exe")
[void]$allowedExes.Add("play-hotline\victory.exe")

$forbiddenExts = @(
    ".dll", ".pdb", ".lib", ".sys", ".rpf", ".pak", ".xvd", ".xvc", ".msixvc",
    ".dds", ".ktx", ".ktx2", ".dxbc", ".dxil", ".cso", ".spv", ".bin", ".dat",
    ".log", ".etl", ".rdc", ".wav", ".xma", ".ogg", ".mp4", ".bik", ".bk2"
)

$forbiddenNamePatterns = @(
    '^sl\..+\.dll$',
    '^nvngx_.+\.dll$',
    '^D3D12Core\.dll$',
    '^my-settings\.txt$',
    '^mod-menu-settings\.txt$',
    '^discord-app-id\.local\.txt$',
    '^victory-report\.txt$'
)

$auditFailures = [System.Collections.Generic.List[string]]::new()
$stagedFiles = Get-ChildItem -Path $stageRoot -File -Recurse

foreach ($f in $stagedFiles) {
    $rel = $f.FullName.Substring($stageRoot.Length + 1)
    $ext = $f.Extension.ToLowerInvariant()

    if ($ext -eq ".exe") {
        if (-not $allowedExes.Contains($rel)) {
            $auditFailures.Add("Unexpected executable in staging: $rel")
        }
    } elseif ($ext -in $forbiddenExts) {
        $auditFailures.Add("Forbidden file extension in staging: $rel")
    }

    foreach ($pat in $forbiddenNamePatterns) {
        if ($f.Name -match $pat) {
            $auditFailures.Add("Forbidden filename in staging: $rel")
        }
    }
}

if ($auditFailures.Count -gt 0) {
    foreach ($msg in $auditFailures) {
        Write-Host "AUDIT FAIL: $msg" -ForegroundColor Red
    }
    Remove-Item -LiteralPath $stageParent -Recurse -Force -ErrorAction SilentlyContinue
    throw "Staging audit failed with $($auditFailures.Count) violation(s). Release aborted."
}

Write-Host "Staging clean-room audit passed ($($stagedFiles.Count) files verified)." -ForegroundColor Green

# --- 6. Create Zip & SHA-256 Checksum ---
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$zipName    = "$packageBase.zip"
$zipPath    = Join-Path $OutDir $zipName
$sha256Path = Join-Path $OutDir "$packageBase.sha256"

if (Test-Path -LiteralPath $zipPath) {
    Remove-Item -LiteralPath $zipPath -Force
}

Compress-Archive -Path $stageRoot -DestinationPath $zipPath -CompressionLevel Optimal -Force

$hashHex = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$shaLine = "$hashHex  $zipName"
[System.IO.File]::WriteAllText($sha256Path, "$shaLine`n", [System.Text.UTF8Encoding]::new($false))

# Clean up temporary staging folder
Remove-Item -LiteralPath $stageParent -Recurse -Force

$zipSizeMb = "{0:N2}" -f ((Get-Item -LiteralPath $zipPath).Length / 1MB)
Write-Host ""
Write-Host "=== Hotline Release Artifact Ready ===" -ForegroundColor Green
Write-Host "Archive : $zipPath ($zipSizeMb MB)"
Write-Host "SHA-256 : $sha256Path"
Write-Host "Digest  : $shaLine"
exit 0

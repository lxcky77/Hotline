<#
.SYNOPSIS
    Runs Hotline's offline pre-release verification gate.
.DESCRIPTION
    Executes Rule #1 asset-policy checks, clean-room UI branding verification,
    workspace crate test suites, single-threaded victory-gpu critical suites,
    and MCP Python helper tests. Exits non-zero on any failure.
.PARAMETER Quick
    Run the hardware-independent CI subset only (skips slower GPU/shader suites).
.PARAMETER SkipPython
    Skip the Python unittest check for tools/victory-mcp/test_server.py.
#>
[CmdletBinding()]
param(
    [switch]$Quick,
    [switch]$SkipPython
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Results = [System.Collections.Generic.List[object]]::new()

function Invoke-GateStep {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][scriptblock]$Action
    )

    Write-Host ""
    Write-Host "=== [$Name] ===" -ForegroundColor Cyan
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $passed = $false
    $detail = ""

    try {
        & $Action
        $passed = $true
        $detail = "OK"
    } catch {
        $passed = $false
        $detail = $_.Exception.Message
        Write-Host "FAIL: $detail" -ForegroundColor Red
    } finally {
        $sw.Stop()
    }

    $Results.Add([PSCustomObject]@{
        Step     = $Name
        Status   = if ($passed) { "PASS" } else { "FAIL" }
        Duration = "{0:N1}s" -f $sw.Elapsed.TotalSeconds
        Detail   = $detail
    }) | Out-Null
}

function Invoke-CheckedCommand {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$Arguments
    )

    Push-Location $RepoRoot
    try {
        Write-Host "> $FilePath $($Arguments -join ' ')" -ForegroundColor DarkGray
        & $FilePath @Arguments
        if ($LASTEXITCODE -ne 0) {
            throw "Command exited with code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

function Test-CleanRoomUiBranding {
    $legacyToken = ("Man" + "grove")
    $violations = [System.Collections.Generic.List[string]]::new()

    # 1. Verify golden draw-list files contain zero legacy brand strings.
    $goldenDir = Join-Path $RepoRoot "crates\victory-gpu\tests\golden\modmenu-frame"
    if (Test-Path $goldenDir) {
        Get-ChildItem -Path $goldenDir -File -Recurse | ForEach-Object {
            $hits = Select-String -Path $_.FullName -Pattern $legacyToken -CaseSensitive
            foreach ($h in $hits) {
                $rel = $_.FullName.Substring($RepoRoot.Length + 1)
                $violations.Add("${rel}:$($h.LineNumber): legacy brand token in golden file")
            }
        }
    }

    # 2. Verify non-test modmenu source files emit zero legacy brand strings.
    $modmenuDir = Join-Path $RepoRoot "crates\victory-gpu\src\host\modmenu"
    if (Test-Path $modmenuDir) {
        Get-ChildItem -Path $modmenuDir -Filter "*.rs" -File -Recurse | Where-Object {
            $_.Name -ne "tests.rs"
        } | ForEach-Object {
            $hits = Select-String -Path $_.FullName -Pattern $legacyToken -CaseSensitive
            foreach ($h in $hits) {
                $rel = $_.FullName.Substring($RepoRoot.Length + 1)
                $violations.Add("${rel}:$($h.LineNumber): legacy brand token in modmenu UI source")
            }
        }
    }

    # 3. Verify Hotline standalone docs and GitHub templates stay free of legacy branding.
    $standaloneFiles = @(
        "README.md",
        "CONTRIBUTING.md",
        "docs\RELEASING.md",
        "docs\BUILDING-AND-TESTING.md",
        "docs\DEBUGGING-AND-TRIAGE.md",
        ".github\PULL_REQUEST_TEMPLATE.md",
        ".github\workflows\ci.yml",
        ".github\ISSUE_TEMPLATE\bug-report.yml",
        ".github\ISSUE_TEMPLATE\hardware-tier-report.yml",
        ".github\ISSUE_TEMPLATE\config.yml"
    )
    foreach ($rel in $standaloneFiles) {
        $full = Join-Path $RepoRoot $rel
        if (Test-Path $full) {
            $hits = Select-String -Path $full -Pattern $legacyToken -CaseSensitive
            foreach ($h in $hits) {
                $violations.Add("${rel}:$($h.LineNumber): legacy brand token in standalone doc/template")
            }
        }
    }

    if ($violations.Count -gt 0) {
        foreach ($v in $violations) {
            Write-Host "  BRAND VIOLATION: $v" -ForegroundColor Red
        }
        throw "$($violations.Count) UI/doc branding violation(s) found."
    }

    Write-Host "Clean-room UI & standalone doc branding check: 0 violations." -ForegroundColor Green
}

# --- Step 1: Asset Policy (Rule #1) ---
Invoke-GateStep -Name "Asset Policy (cargo xtask policy)" -Action {
    Invoke-CheckedCommand -FilePath "cargo" -Arguments @("xtask", "policy")
}

# --- Step 2: Clean-Room UI & Standalone Branding Check ---
Invoke-GateStep -Name "Clean-Room UI & Doc Branding" -Action {
    Test-CleanRoomUiBranding
}

# --- Step 3: Core & Workspace Crates ---
$corePackages = @("xtask", "victory-core", "victory-formats", "victory-pe", "mangrove")
if (-not $Quick) {
    $corePackages += @("victory-shader", "victory-hle")
}

foreach ($pkg in $corePackages) {
    $pkgName = $pkg
    Invoke-GateStep -Name "Crate tests: $pkgName" -Action {
        Invoke-CheckedCommand -FilePath "cargo" -Arguments @("test", "--locked", "-p", $pkgName)
    }
}

if ($Quick) {
    Invoke-GateStep -Name "Crate tests: victory-hle (menu_gate)" -Action {
        Invoke-CheckedCommand -FilePath "cargo" -Arguments @("test", "--locked", "-p", "victory-hle", "--lib", "menu_gate")
    }
}

# --- Step 4: victory-gpu Single-Threaded Critical Suites ---
# Shared process-global VICTORY_* env state requires --test-threads=1.
$gpuSuites = if ($Quick) {
    @("switches", "release_defaults")
} else {
    @(
        "switches",
        "release_defaults",
        "modmenu",
        "watch::",
        "host::",
        "shadow",
        "wcnoback",
        "hwrt",
        "bar_windows",
        "bufferheaps",
        "cores",
        "pipeline::",
        "streamline"
    )
}

foreach ($suite in $gpuSuites) {
    $suiteFilter = $suite
    Invoke-GateStep -Name "victory-gpu ($suiteFilter) [1-thread]" -Action {
        Invoke-CheckedCommand -FilePath "cargo" -Arguments @(
            "test", "--locked", "-p", "victory-gpu", "--lib", $suiteFilter, "--", "--test-threads=1"
        )
    }
}

# --- Step 5: MCP Python Helper Tests ---
if (-not $SkipPython) {
    Invoke-GateStep -Name "Python unittest: victory-mcp" -Action {
        $pythonCmd = Get-Command "python" -ErrorAction SilentlyContinue
        if ($null -ne $pythonCmd) {
            Invoke-CheckedCommand -FilePath "python" -Arguments @("-m", "unittest", "tools/victory-mcp/test_server.py")
        } else {
            $pyLauncher = Get-Command "py" -ErrorAction SilentlyContinue
            if ($null -eq $pyLauncher) {
                throw "Neither 'python' nor 'py' was found on PATH."
            }
            Invoke-CheckedCommand -FilePath "py" -Arguments @("-3", "-m", "unittest", "tools/victory-mcp/test_server.py")
        }
    }
}

# --- Summary Table ---
Write-Host ""
Write-Host "================ Hotline Release Gate Summary ================" -ForegroundColor White
$failedCount = 0
foreach ($row in $Results) {
    $color = if ($row.Status -eq "PASS") { "Green" } else { "Red" }
    if ($row.Status -ne "PASS") { $failedCount++ }
    $line = "{0,-6} {1,-44} {2,8}  {3}" -f $row.Status, $row.Step, $row.Duration, $row.Detail
    Write-Host $line -ForegroundColor $color
}
Write-Host "==============================================================" -ForegroundColor White

if ($failedCount -gt 0) {
    Write-Host "Release gate FAILED ($failedCount / $($Results.Count) step(s) failed)." -ForegroundColor Red
    exit 1
}

Write-Host "Release gate PASSED ($($Results.Count) / $($Results.Count) steps green)." -ForegroundColor Green
exit 0

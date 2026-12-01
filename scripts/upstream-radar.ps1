<#
.SYNOPSIS
    Read-only triage digest generator for tracked PC-port ecosystem repositories.
.DESCRIPTION
    Inspects latest commit activity across the repositories listed in
    docs/UPSTREAM-RADAR.md and outputs a Markdown digest for Hotline's 6-question
    adoption rubric. Strictly read-only: NEVER modifies git branches, remotes,
    git config, or the working tree.
.PARAMETER Days
    Lookback window in days when querying GitHub commits via `gh api` (default: 7).
.PARAMETER MaxCommits
    Maximum number of recent commits to display per repository (default: 10).
.PARAMETER OutFile
    Optional output path to save the Markdown digest (use a git-ignored path such
    as out\radar-digest.md or $env:TEMP\radar-digest.md).
.PARAMETER NoFetch
    Strictly offline mode: makes zero network requests and inspects only matching
    local git remotes already present in this clone.
.PARAMETER UseGitLsRemote
    Force `git ls-remote` head inspection instead of `gh api`.
#>
[CmdletBinding()]
param(
    [ValidateRange(1, 365)]
    [int]$Days = 7,

    [ValidateRange(1, 50)]
    [int]$MaxCommits = 10,

    [string]$OutFile = "",
    [switch]$NoFetch,
    [switch]$UseGitLsRemote
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$NowUtc   = [DateTime]::UtcNow
$SinceIso = $NowUtc.AddDays(-$Days).ToString("yyyy-MM-ddTHH:mm:ssZ")

$TrackedRepos = @(
    [PSCustomObject]@{ Slug = "Marvisak/VIctory";              Focus = "Upstream core (loader, D3D12, shader translator)" },
    [PSCustomObject]@{ Slug = "trustno1-coder/VIctory-NVIDIA"; Focus = "NVIDIA warp/VGPR, Streamline/DLSS & DXR/HWRT line" },
    [PSCustomObject]@{ Slug = "Marsietiss/Mangrove";           Focus = "Measured A/B, Win32 launcher & F8 menu line" },
    [PSCustomObject]@{ Slug = "TaynanGT/Vice-Tay";             Focus = "Runtime, copy-back & memory/window fixes" },
    [PSCustomObject]@{ Slug = "Linox-IDK/LNX-victory";         Focus = "NVIDIA 8 GB VRAM & native DXR BVH experiments" },
    [PSCustomObject]@{ Slug = "pablogonz12/Scarlight";         Focus = "Cross-platform, sync & profiling work" }
)

function Get-LocalRemoteMap {
    $map = @{}
    $gitCmd = Get-Command "git" -ErrorAction SilentlyContinue
    if ($null -eq $gitCmd) { return $map }

    $lines = & git -C $RepoRoot remote -v 2>$null
    if ($LASTEXITCODE -ne 0) { return $map }

    foreach ($line in $lines) {
        if ($line -match '^(\S+)\s+(\S+)\s+\(fetch\)$') {
            $remoteName = $Matches[1]
            $remoteUrl  = $Matches[2]
            if ($remoteUrl -match 'github\.com[:/]([^/]+/[^/.]+?)(?:\.git)?$') {
                $slug = $Matches[1].ToLowerInvariant()
                if (-not $map.ContainsKey($slug)) {
                    $map[$slug] = $remoteName
                }
            }
        }
    }
    return $map
}

function Get-LocalCommitsForRemote {
    param(
        [Parameter(Mandatory = $true)][string]$RemoteName,
        [Parameter(Mandatory = $true)][int]$Limit
    )

    $refs = & git -C $RepoRoot for-each-ref --format="%(refname:short)" "refs/remotes/$RemoteName" 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $refs) {
        return @()
    }

    $targetRef = ($refs | Where-Object { $_ -match "/(main|master)$" } | Select-Object -First 1)
    if (-not $targetRef) {
        $targetRef = ($refs | Select-Object -First 1)
    }

    $raw = & git -C $RepoRoot log -n $Limit --date=short --format="%h`t%ad`t%an`t%s" $targetRef 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $raw) {
        return @()
    }

    $items = [System.Collections.Generic.List[object]]::new()
    foreach ($row in $raw) {
        $parts = $row -split "`t", 4
        if ($parts.Count -eq 4) {
            $items.Add([PSCustomObject]@{
                Sha     = $parts[0]
                Date    = $parts[1]
                Author  = $parts[2]
                Subject = $parts[3]
                Ref     = $targetRef
            }) | Out-Null
        }
    }
    return $items
}

function Get-GitHubCommitsViaGh {
    param(
        [Parameter(Mandatory = $true)][string]$Slug,
        [Parameter(Mandatory = $true)][string]$Since,
        [Parameter(Mandatory = $true)][int]$Limit
    )

    $endpoint = "repos/$Slug/commits?since=$Since&per_page=$Limit"
    $json = & gh api $endpoint 2>$null
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($json)) {
        return $null
    }

    $parsed = $json | ConvertFrom-Json
    $items = [System.Collections.Generic.List[object]]::new()
    foreach ($c in $parsed) {
        $sha = if ($c.sha) { $c.sha.Substring(0, [Math]::Min(8, $c.sha.Length)) } else { "?" }
        $date = if ($c.commit.author.date) { $c.commit.author.date.Substring(0, 10) } else { "?" }
        $author = if ($c.author -and $c.author.login) { $c.author.login } elseif ($c.commit.author.name) { $c.commit.author.name } else { "unknown" }
        $msg = if ($c.commit.message) { ($c.commit.message -split "`r?`n")[0] } else { "" }
        $items.Add([PSCustomObject]@{
            Sha     = $sha
            Date    = $date
            Author  = $author
            Subject = $msg
        }) | Out-Null
    }
    return $items
}

function Get-HeadViaLsRemote {
    param([Parameter(Mandatory = $true)][string]$Slug)

    $url = "https://github.com/$Slug.git"
    $out = & git ls-remote --symref $url HEAD 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $out) {
        return $null
    }
    $branch = "HEAD"
    $sha = ""
    foreach ($line in $out) {
        if ($line -match '^ref:\s+refs/heads/(\S+)\s+HEAD$') {
            $branch = $Matches[1]
        } elseif ($line -match '^([0-9a-fA-F]{7,40})\s+HEAD$') {
            $sha = $Matches[1].Substring(0, 8)
        }
    }
    if ([string]::IsNullOrWhiteSpace($sha)) { return $null }
    return [PSCustomObject]@{ Branch = $branch; Sha = $sha }
}

function Escape-MdCell {
    param([string]$Text)
    if ($null -eq $Text) { return "" }
    return ($Text -replace '\|', '\|' -replace '\r?\n', ' ').Trim()
}

$hasGh = ($null -ne (Get-Command "gh" -ErrorAction SilentlyContinue))
$localRemotes = Get-LocalRemoteMap
$modeLabel = if ($NoFetch) {
    "Offline (-NoFetch, local remotes only)"
} elseif ($UseGitLsRemote -or -not $hasGh) {
    "Network read-only (git ls-remote)"
} else {
    "Network read-only (gh api, fallback git ls-remote)"
}

$md = [System.Text.StringBuilder]::new()
[void]$md.AppendLine("# Hotline Upstream Radar Digest")
[void]$md.AppendLine("")
[void]$md.AppendLine("- **Generated (UTC):** $($NowUtc.ToString('yyyy-MM-dd HH:mm:ss'))Z")
[void]$md.AppendLine("- **Mode:** $modeLabel")
[void]$md.AppendLine("- **Window:** Last $Days day(s) (since ``$SinceIso``), up to $MaxCommits commits per repo")
[void]$md.AppendLine("- **Leaderboard Reference:** https://portwatch-vi.xyz/#race")
[void]$md.AppendLine("- **Adoption Rubric:** See ``docs/UPSTREAM-RADAR.md``")
[void]$md.AppendLine("")

foreach ($repo in $TrackedRepos) {
    [void]$md.AppendLine("## ``$($repo.Slug)``")
    [void]$md.AppendLine("*Focus:* $($repo.Focus) — https://github.com/$($repo.Slug)")
    [void]$md.AppendLine("")

    if ($NoFetch) {
        $slugKey = $repo.Slug.ToLowerInvariant()
        if ($localRemotes.ContainsKey($slugKey)) {
            $remoteName = $localRemotes[$slugKey]
            $commits = @(Get-LocalCommitsForRemote -RemoteName $remoteName -Limit $MaxCommits)
            if ($commits.Count -gt 0) {
                [void]$md.AppendLine("Local remote ``$remoteName`` (``$($commits[0].Ref)``, not fetched):")
                [void]$md.AppendLine("")
                [void]$md.AppendLine("| SHA | Date | Author | Subject |")
                [void]$md.AppendLine("|---|---|---|---|")
                foreach ($c in $commits) {
                    [void]$md.AppendLine("| ``$($c.Sha)`` | $($c.Date) | $(Escape-MdCell $c.Author) | $(Escape-MdCell $c.Subject) |")
                }
            } else {
                [void]$md.AppendLine("_Local remote ``$remoteName`` has no cached remote-tracking refs yet (offline mode)._")
            }
        } else {
            [void]$md.AppendLine("_No local git remote configured for ``$($repo.Slug)`` (offline ``-NoFetch`` mode; run without ``-NoFetch`` to query remotely)._")
        }
        [void]$md.AppendLine("")
        continue
    }

    $ghCommits = $null
    if ($hasGh -and -not $UseGitLsRemote) {
        $ghCommits = Get-GitHubCommitsViaGh -Slug $repo.Slug -Since $SinceIso -Limit $MaxCommits
    }

    if ($null -ne $ghCommits) {
        $list = @($ghCommits)
        if ($list.Count -eq 0) {
            [void]$md.AppendLine("_No commits in the last $Days day(s)._")
        } else {
            [void]$md.AppendLine("| SHA | Date | Author | Subject |")
            [void]$md.AppendLine("|---|---|---|---|")
            foreach ($c in $list) {
                [void]$md.AppendLine("| ``$($c.Sha)`` | $($c.Date) | $(Escape-MdCell $c.Author) | $(Escape-MdCell $c.Subject) |")
            }
        }
    } else {
        $head = Get-HeadViaLsRemote -Slug $repo.Slug
        if ($null -ne $head) {
            [void]$md.AppendLine("- Remote HEAD: ``$($head.Branch)`` @ ``$($head.Sha)`` _(install/authenticate ``gh`` CLI for full commit log summaries)_")
        } else {
            [void]$md.AppendLine("_Unavailable (network error, rate limit, or repository inaccessible)._")
        }
    }
    [void]$md.AppendLine("")
}

[void]$md.AppendLine("## Triage Scratchpad (6-Question Rubric)")
[void]$md.AppendLine("")
[void]$md.AppendLine("| Candidate (Repo / Commit / PR) | Root Cause? | Driver/Update Safe? | Phase 1 + 2? | Cache Rekey? | Risk | Verdict (`Adopt`/`Port`/`Watch`/`Reject`) |")
[void]$md.AppendLine("|---|---|---|---|---|---|---|")
[void]$md.AppendLine("| _none triaged yet_ | — | — | — | — | — | — |")

$digest = $md.ToString()

if (-not [string]::IsNullOrWhiteSpace($OutFile)) {
    $resolvedOut = if ([System.IO.Path]::IsPathRooted($OutFile)) { $OutFile } else { Join-Path (Get-Location).Path $OutFile }
    $parent = Split-Path -Parent $resolvedOut
    if (-not [string]::IsNullOrWhiteSpace($parent) -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    [System.IO.File]::WriteAllText($resolvedOut, $digest, [System.Text.UTF8Encoding]::new($false))
    Write-Host "Radar digest written to: $resolvedOut" -ForegroundColor Green
} else {
    Write-Output $digest
}
exit 0

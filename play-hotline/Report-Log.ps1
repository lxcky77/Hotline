# Report-Log.ps1 - makes a short report from the newest Hotline / VIctory run for issue reports.
# Usage: run Report-Log.cmd (next to this file). Writes victory-report.txt next to the run's log
# and copies it to your Desktop. Contains no personal data except your hardware names
# (folder paths are cut to their last part).
#   Report-Log.cmd                     the newest run under bvh-runs\
#   Report-Log.cmd -RunDir <folder>    that run folder
#   Report-Log.cmd -NoDesktop          do not copy the report to the Desktop
param([string]$RunDir = "", [switch]$NoDesktop)
$ErrorActionPreference = "SilentlyContinue"
$work = Split-Path -Parent $PSScriptRoot
if (-not $RunDir) {
    $RunDir = Get-ChildItem (Join-Path $work "bvh-runs") -Directory |
        Where-Object { Test-Path (Join-Path $_.FullName "victory.log") } |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1 -ExpandProperty FullName
}
$log = Join-Path $RunDir "victory.log"
if (-not (Test-Path $log)) { Write-Host "No victory.log found under $work\bvh-runs"; exit 1 }
$esc = [char]27
$lines = Get-Content $log -ReadCount 0 | ForEach-Object { $_ -replace "$esc\[[0-9;]*m", "" }
$out = New-Object System.Collections.Generic.List[string]
function Add($s) { $out.Add($s) }
function Med($a) { if (-not $a -or $a.Count -eq 0) { return "-" }; $s = $a | Sort-Object; return [math]::Round($s[[int][math]::Floor($s.Count / 2)], 1) }
function Body($l) { return ($l.Trim() -replace '^\S+Z\s+(INFO|WARN|ERROR|DEBUG)\s+\S+:\s+', '') }
function Fields($l) { $h = @{}; foreach ($m in [regex]::Matches($l, '(\w+)=("[^"]*"|\[[^\]]*\]|\{[^}]*\}|\S+)')) { $h[$m.Groups[1].Value] = $m.Groups[2].Value.TrimEnd(',') }; return $h }
function Pick($f, $names) { return (($names | Where-Object { $f.ContainsKey($_) } | ForEach-Object { "$_=$($f[$_])" }) -join " ") }
function Count($v) { if ($v -eq '18446744073709551615') { return "no limit" }; return $v }
function Leaf($p) { if (-not $p) { return "-" }; return (Split-Path -Leaf $p) }
$t0 = $null
foreach ($l in $lines) { if ($l -match '^(\d{4}-\d\d-\d\dT[0-9:.]+)Z') { $t0 = [datetime]$matches[1]; break } }
function At($l) { if ($t0 -and $l -match '^(\d{4}-\d\d-\d\dT[0-9:.]+)Z') { return ("+" + [math]::Round((([datetime]$matches[1]) - $t0).TotalSeconds) + " s") }; return "" }

Add "== Hotline / VIctory tester report =="
Add ("run folder: " + (Split-Path -Leaf $RunDir))
# hardware
$cpu = ((Get-CimInstance Win32_Processor | Select-Object -First 1).Name -replace '\s+', ' ').Trim()
$cores = (Get-CimInstance Win32_Processor | Measure-Object NumberOfLogicalProcessors -Sum).Sum
$ram = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB, 1)
$gpus = Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) (driver $($_.DriverVersion))" }
$pf = Get-CimInstance Win32_PageFileUsage | ForEach-Object { "$(Split-Path -Leaf $_.Name) $($_.AllocatedBaseSize) MB" }
$nt = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$winver = if ($nt.CurrentBuild) {
    "Windows " + $(if ([int]$nt.CurrentBuild -ge 22000) { "11" } else { "10" }) + " build $($nt.CurrentBuild)" + $(if ($nt.UBR) { ".$($nt.UBR)" } else { "" }) + $(if ($nt.DisplayVersion) { " ($($nt.DisplayVersion))" } else { "" })
} else { "unknown (" + [Environment]::OSVersion.VersionString + ")" }
Add "Windows: $winver"
Add "CPU: $cpu ($cores logical processors)"
Add "RAM: $ram GB"
Add ("GPU: " + ($gpus -join "; "))
Add ("pagefile: " + $(if ($pf) { $pf -join "; " } else { "none / system managed" }))
Add ""
# build and setup
foreach ($pat in @('^build ', '^console ', '^frame rate:', 'host pipeline library loaded', 'pipelines known from earlier runs', '^upscaling ')) {
    $m = $lines | Where-Object { $_ -match $pat } | Select-Object -First 1
    if ($m) { Add (Body $m) }
}
foreach ($p in @(
        @('d3d12 runtime ', 'D3D12 runtime: no line'),
        @('host capabilities ', 'host capabilities (upload_heaps): no line'),
        @('card memory the CPU maps ', 'card memory the CPU maps: no line'),
        @('card buffer limits ', 'card buffer limits: no line'))) {
    $m = $lines | Where-Object { $_ -match $p[0] } | Select-Object -First 1
    if ($m) { Add ((Body $m) -replace '(?i)core=.*?\\system32\\d3d12core\.dll', 'core=System32\D3D12Core.dll' -replace '(?i)core=.*?\\D3D12\\D3D12Core\.dll', 'core=D3D12\D3D12Core.dll(beside the exe)') } else { Add $p[1] }
}
$envf = Join-Path $RunDir "env.txt"
$envs = @{}
if (Test-Path $envf) {
    foreach ($e in (Get-Content $envf)) { if ($e -match '^([A-Za-z_0-9]+)=(.*)$') { $envs[$matches[1]] = $matches[2] } }
    Add ("exe: " + (Leaf $envs['EXE']))
    $keys = 'VICTORY_DISPLAY_MODE|VICTORY_DLSS|VICTORY_DLSS_MODE|VICTORY_FRAMEGEN|VICTORY_BVH_BUILDER|VICTORY_FRAME_UNCAP|VICTORY_OWN_CPUS|VICTORY_FILE_BUFFERED|VICTORY_WATCH_LARGE_XMEM|VICTORY_LATE_WAIT_LISTS|VICTORY_UNIFIED_BACK|VICTORY_SKIP_VIEW_ASK|VICTORY_CARD_BUFFER_HEAPS|VICTORY_TITLE_BUFFER_HEAPS|VICTORY_WINDOWS_BAR_MB|VICTORY_CARD_BUFFERS_MB|VICTORY_RENDERER_TEMPORAL|VICTORY_PIPELINE_WORKERS|VICTORY_PIPELINE_SLOW|VICTORY_PSO_EXTRA_PREWARM|VICTORY_PSO_BASE_FIRST|VICTORY_FIRST_FRAMES_WAIT|VICTORY_TILE_LISTS|VICTORY_LOW_RAM|VICTORY_LOW_RAM_[A-Z_]+|VICTORY_MEMORY_MAP|VICTORY_PSO_EXTRA_WORKERS|VICTORY_PIPELINE_PREFETCH|VICTORY_PREFETCH_SLOW|VICTORY_GATE_HOLES|VICTORY_GATE_UNTIL_SCENE|VICTORY_WORLD_ENTRY_LINE|VICTORY_LIST_POOL_BIG|VICTORY_TEXTURE_KEEP|VICTORY_SWAP_BUFFERS'
    Get-Content $envf | Where-Object { $_ -match "^($keys)=" } | ForEach-Object { Add ("env " + $_) }
    foreach ($k in 'VICTORY_EARLY_SEED', 'VICTORY_PREFETCH_ORDER', 'VICTORY_PREFETCH_BOOK') { if ($envs[$k]) { $leaves = ($envs[$k] -split '[;,]' | Where-Object { $_ } | ForEach-Object { "..\" + (Leaf $_) }) -join ';'; Add ("env $k=" + $leaves) } }
} else {
    Add "exe: - (no env.txt in the run folder)"
}
Add ""
# start-up: pipelines, early seed, world-entry gate
Add "start-up and pipelines:"
$seed = $lines | Where-Object { $_ -match 'early list seed (read|not read)' } | Select-Object -First 1
if ($seed -match 'early list seed read') {
    $f = Fields $seed
    Add ("  early seed: loaded " + (At $seed) + ", pipelines=$($f['pipelines']) slow=$($f['slow']) compute=$($f['compute'])")
} elseif ($seed) {
    Add ("  early seed: MISSING - not found or not a seed (" + (Leaf $envs['VICTORY_EARLY_SEED']) + ")")
} elseif ($envs['VICTORY_EARLY_SEED']) {
    Add "  early seed: set but no seed line in the log"
} else {
    Add "  early seed: not used"
}
$wk = $lines | Where-Object { $_ -match 'pipeline workers above the default count' } | Select-Object -First 1
if ($wk) {
    $f = Fields $wk
    Add ("  pipeline workers above the default count: workers=$($f['workers']) (default $($f['default'])), slow at once $($f['slow_at_once']), processors=$($f['processors']), limited_ram=$($f['limited_ram'])")
} else {
    $wk0 = $lines | Where-Object { $_ -match 'pipeline workers workers=' } | Select-Object -First 1
    Add ("  pipeline workers: the default count" + $(if ($wk0) { " (workers=" + (Fields $wk0)['workers'] + ")" } else { "" }))
}
$wx = $lines | Where-Object { $_ -match 'pipeline workers: extra ones' } | Select-Object -First 1
if ($wx) { Add ("  extra workers for draw-requested pipelines: " + (Fields $wx)['extra']) }
$ws = $lines | Where-Object { $_ -match 'slow pipelines at once until world entry' } | Select-Object -First 1
if ($ws) { Add ("  slow pipelines at once until world entry: " + (Count (Fields $ws)['slow_at_once'])) }
$po = $lines | Where-Object { $_ -match 'prefetch order (read|not read)' } | Select-Object -First 1
if ($po -match 'order read') { $f = Fields $po; Add ("  first-use order: loaded " + (At $po) + ", " + (Pick $f 'pipelines', 'first_scene')) }
elseif ($po) { Add ("  first-use order: MISSING - not read (" + (Leaf $envs['VICTORY_PREFETCH_ORDER']) + ")") }
elseif ($envs['VICTORY_PREFETCH_ORDER']) { Add "  first-use order: set but no order line in the log" }
$pf1 = $lines | Where-Object { $_ -match 'pipeline prefetch: the early list described' } | Select-Object -First 1
$pf2 = $lines | Where-Object { $_ -match 'pipeline prefetch: later tiers started' } | Select-Object -First 1
$pf0 = $lines | Where-Object { $_ -match 'no pipeline prefetch' } | Select-Object -First 1
if ($pf1) {
    $f = Fields $pf1
    Add ("  prefetch first tier " + (At $pf1) + ": " + (Pick $f 'books', 'wanted', 'found', 'described', 'first_tier', 'started', 'no_shader', 'bad', 'scene_known', 'scene_left', 'ms'))
    if ($f['described'] -eq '0') { Add "    (nothing described: no pipeline books / shaders found yet, so the prefetch starts nothing before the title asks)" }
}
if ($pf2) { $f = Fields $pf2; Add ("  prefetch later tiers " + (At $pf2) + ": " + (Pick $f 'after_s', 'started', 'scene_known', 'scene_left', 'world_entered', 'queued')) }
if ($pf0) { Add ("  prefetch: NOT started - " + ((Body $pf0) -replace '(.{0,160}).*', '$1')) }
if (-not ($pf1 -or $pf2 -or $pf0)) { Add ("  prefetch: " + $(if ($envs['VICTORY_PIPELINE_PREFETCH'] -eq '1') { "set but no prefetch line in the log" } else { "not used" })) }
$gate = $lines | Where-Object { $_ -match 'world-entry gate (armed|open|closed)' }
if ($gate) {
    foreach ($g in $gate | Select-Object -First 6) {
        $f = Fields $g
        if ($g -match 'gate armed') { Add ("  world-entry gate armed " + (At $g) + ": " + (Pick $f 'seconds', 'frame_ms', 'drops')) }
        elseif ($g -match 'gate open') { Add ("  world-entry gate open " + (At $g) + ": " + (Pick $f 'frame', 'drops_this_frame', 'drops_total', 'queued', 'scene_set', 'scene_left', 'holes_only', 'until_scene')) }
        else {
            if ($f['waited_s']) { $f['waited_s'] = [math]::Round([double]$f['waited_s'], 1) }
            if ($f['open_s']) { $f['open_s'] = [math]::Round([double]$f['open_s'], 1) }
            Add ("  world-entry gate closed " + (At $g) + ": " + (Pick $f 'waits', 'made', 'waited_s', 'open_s', 'blending_dropped', 'drops_total', 'scene_left', 'why'))
        }
    }
    $gw = $lines | Where-Object { $_ -match 'world-entry gate waited for' } | Select-Object -Last 1
    if ($gw) { $f = Fields $gw; Add ("  world-entry gate waited for (last): " + (Pick $f 'pipelines', 'by_class')) }
} else {
    Add "  world-entry gate: no gate lines (VICTORY_FIRST_FRAMES_WAIT unset or never armed)"
}
$we = $lines | Where-Object { $_ -match 'pipelines ready at world entry' } | Select-Object -First 1
if ($we) {
    $f = Fields $we
    $head = if ($we -match '(pipelines ready at world entry: [^(]+)') { $matches[1].Trim() } else { 'pipelines ready at world entry' }
    Add ("  " + $head + " " + (At $we) + "; " + (Pick $f 'compiling', 'prefetched', 'prefetch_started', 'adopted', 'later_started', 'jobs_done', 'drops_total'))
} elseif ($envs['VICTORY_WORLD_ENTRY_LINE'] -eq '1') {
    Add "  pipelines ready at world entry: no line (the world was not entered, or the run ended first)"
}
$pso = $lines | Where-Object { $_ -match 'pso pending:' }
if ($pso) {
    $last = $pso | Select-Object -Last 1
    $f = Fields $last
    Add ("  pipeline drops ('pso pending', last of $($pso.Count) lines, " + (At $last) + "): drops_total=$($f['drops_total']) frames=$($f['frames']) worst_frame=$($f['worst_frame']) queued=$($f['queued'])")
    Add ("    waits: demand p50 $($f['demand_p50_ms']) ms / p99 $($f['demand_p99_ms']) ms ($($f['demand_claims']) claims), request p50 $($f['request_p50_ms']) ms / p99 $($f['request_p99_ms']) ms ($($f['request_claims']) claims)")
} else {
    Add "  pipeline drops: none ('pso pending' never logged)"
}
Add ""
# frames in the world (4+ digit draws, nothing compiling)
$fr = foreach ($l in $lines) {
    if ($l -match '([0-9.]+) fps, ([0-9.]+) ms/frame \(([0-9.]+) preparing.*?; ([0-9.]+) on the GPU.*?, ([0-9]+) draws/frame.*?\(([0-9]+) being made\)') {
        [pscustomobject]@{ fps = [double]$matches[1]; ms = [double]$matches[2]; prep = [double]$matches[3]; gpu = [double]$matches[4]; draws = [int]$matches[5]; made = [int]$matches[6] }
    }
}
$world = $fr | Where-Object { $_.draws -ge 1000 -and $_.made -eq 0 }
$cold = $fr | Where-Object { $_.made -gt 0 }
Add ("frame lines: $($fr.Count) total, $($world.Count) in the world with nothing compiling, $($cold.Count) while pipelines were being made (max " + $(if ($cold) { ($cold | Measure-Object made -Maximum).Maximum } else { 0 }) + " at once)")
if ($world) {
    Add ("in-world median: " + (Med $world.fps) + " fps, " + (Med $world.ms) + " ms/frame, CPU prep " + (Med $world.prep) + " ms, GPU " + (Med $world.gpu) + " ms, draws " + (Med $world.draws))
    $sorted = $world.fps | Sort-Object
    Add ("in-world fps: worst 10% " + [math]::Round($sorted[[int][math]::Floor($sorted.Count / 10)], 1) + ", min " + $sorted[0] + ", max " + $sorted[-1])
}
$pace = foreach ($l in $lines) { if ($l -match 'frame pacing:.*frames=([0-9]+) .*max_ms=([0-9.]+)') { [pscustomobject]@{ frames = [int]$matches[1]; max = [double]$matches[2] } } }
$pw = $pace | Where-Object { $_.frames -ge 50 }
if ($pw) {
    $over = ($pw | Where-Object { $_.max -ge 200 }).Count
    Add ("frame pacing: $($pw.Count) windows of 5 s with frames, longest frame median " + (Med $pw.max) + " ms, worst " + (($pw | Measure-Object max -Maximum).Maximum) + " ms, $over windows with a frame of 200 ms or more")
}
$cw = $lines | Where-Object { $_ -match "the card's clock per frame" } | Select-Object -Last 1
if ($cw -match 'card about ([0-9]+)% busy') { Add "card busy (last): $($matches[1])%" }
Add ""
# shadow / cloud tile lists (VICTORY_TILE_LISTS)
$tl = $lines | Where-Object { $_ -match 'GPU tile lists \(VICTORY_TILE_LISTS=' } | Select-Object -Last 1
if ($tl) {
    $t = Body $tl
    $mode = if ($t -match 'VICTORY_TILE_LISTS=(\w+)') { $matches[1] } else { '?' }
    $parts = @()
    if ($t -match 'title bytes over tile data: ([0-9.]+) refreshes \(([0-9.]+) of them copied, ([0-9]+) bytes[^;]*; ([0-9.]+) left out\)') { $parts += "refreshes over tile data $($matches[1])/frame, copied $($matches[2]), left out $($matches[4])" }
    if ($t -match '([0-9.]+) put in under flights'' writes, ([0-9.]+) left out') { $parts += "under flights $($matches[1]), left out $($matches[2])" }
    if ($t -match '([0-9.]+) waits before') { $parts += "fences $($matches[1])/frame" }
    if ($t -match '([0-9]+) ranges held(?: \(([0-9]+) taken, ([0-9]+) let go)?') { $parts += ("ranges held $($matches[1])" + $(if ($matches[2]) { " (taken $($matches[2]), let go $($matches[3]))" } else { "" })) }
    Add ("tile lists (last line, " + (At $tl) + "): mode=$mode; " + ($parts -join "; "))
} else {
    Add ("tile lists: no counter line (VICTORY_TILE_LISTS=" + $(if ($envs['VICTORY_TILE_LISTS']) { $envs['VICTORY_TILE_LISTS'] } else { 'unset = off' }) + ")")
}
Add ""
# memory
$mem = $lines | Where-Object { $_ -match 'memory in brief' }
$pfmax = 0; foreach ($m in $mem) { if ($m -match '([0-9]+) page faults/s') { $pfmax = [math]::Max($pfmax, [int]$matches[1]) } }
$lastmem = $mem | Select-Object -Last 1
if ($lastmem) { Add ("memory (last): " + (($lastmem -replace '^.*memory in brief:\s*', '') -replace '(.{0,260}).*', '$1')) }
Add "page faults/s (max): $pfmax"
$press = ($lines | Where-Object { $_ -match 'under pressure|memory pressure|Not enough memory|0x8007000E' }).Count
Add "memory pressure / out-of-memory lines: $press"
$lrs = $lines | Where-Object { $_ -match 'low RAM shedding \(VICTORY_LOW_RAM\)' } | Select-Object -First 1
if ($lrs) { $f = Fields $lrs; Add ("low RAM (VICTORY_LOW_RAM): " + (Pick $f 'on', 'floor_mb', 'target_mb', 'per_pass_mb', 'windows_cap_mb', 'textures_cap_mb', 'total_mb', 'simulated_mb')) }
else { Add ("low RAM (VICTORY_LOW_RAM): no settings line (" + $(if ($envs['VICTORY_LOW_RAM']) { "VICTORY_LOW_RAM=" + $envs['VICTORY_LOW_RAM'] } else { "unset = off" }) + ")") }
$low = $lines | Where-Object { $_ -match 'low RAM: (shedding|let go|a window|windows past|host texture copies past)' }
if ($low) {
    Add ("low RAM events: " + (($low | Group-Object { if ($_ -match 'low RAM: ([a-z ]+)') { $matches[1].Trim() } } | ForEach-Object { "$($_.Count)x $($_.Name)" }) -join "; "))
    Add ("  last: " + ((Body ($low | Select-Object -Last 1)) -replace '(.{0,220}).*', '$1'))
}
$maps = foreach ($l in $lines) { if ($l -match 'memory map \(([0-9]+) regions, ([0-9]+) ms\)') { [int]$matches[2] } }
$mmset = if ($envs.ContainsKey('VICTORY_MEMORY_MAP')) { "VICTORY_MEMORY_MAP=" + $envs['VICTORY_MEMORY_MAP'] } else { "VICTORY_MEMORY_MAP unset = on in diagnostics builds" }
if ($maps) { Add ("memory map walk ($mmset): $($maps.Count) walks, longest " + (($maps | Measure-Object -Maximum).Maximum) + " ms") }
else { Add ("memory map walk ($mmset): none in the log") }
Add ""
# GPU work by shader / pass (VICTORY_GPU_PASS_TIMES=1), newest lines
$gps = $lines | Where-Object { $_ -match 'gpuprof start:' } | Select-Object -First 1
$gpp = $lines | Where-Object { $_ -match 'gpuprof placement' } | Select-Object -Last 1
$gpt = $lines | Where-Object { $_ -match 'gpuprof top:' } | Select-Object -Last 1
if ($gps -or $gpt -or $gpp) {
    Add "GPU profile (gpuprof):"
    if ($gps) { Add ("  " + (Body $gps)) }
    if ($gpp) { Add ("  " + ((Body $gpp) -replace ' ; ', "$([char]10)    ")) }
    if ($gpt) { Add ("  " + ((Body $gpt) -replace 'items=\[', "items:$([char]10)    " -replace ' ; ', "$([char]10)    " -replace '\]$', '')) }
    Add ""
}
# problems
$warn = $lines | Where-Object { $_ -match '\s(WARN|ERROR)\s' } | ForEach-Object { ($_ -replace '^\S+Z\s+', '') -replace '(\S+\s+\S+:\s+[^=:(]{0,70}).*', '$1' }
Add "warnings/errors by kind (top 12):"
$warn | Group-Object | Sort-Object Count -Descending | Select-Object -First 12 | ForEach-Object { Add ("  " + $_.Count + "x " + $_.Name) }
$exc = $lines | Where-Object { $_ -match 'exception|panicked|device removed|DXGI_ERROR' } | Select-Object -First 5
if ($exc) { Add "crash/exception lines:"; $exc | ForEach-Object { Add ("  " + $_.Trim().Substring(0, [math]::Min(220, $_.Trim().Length))) } }
$exit = Join-Path $RunDir "exit.txt"
if (Test-Path $exit) { Add ("exit: " + (Get-Content $exit -Raw).Trim()) } else { Add "exit: (no exit.txt - game still running or killed)" }
$menu = $lines | Where-Object { $_ -match 'modmenu|mod menu' -and $_ -match 'changed|action|refused|failed' } | Select-Object -Last 8
if ($menu) { Add ""; Add "last menu actions:"; $menu | ForEach-Object { $b = Body $_; Add ("  " + $b.Substring(0, [math]::Min(200, $b.Length))) } }

# strip folder paths and computer name
$pcname = $env:COMPUTERNAME
$clean = $out | ForEach-Object {
    $c = $_ -replace '\\\\\?\\', '' -replace '(?i)\b[a-z]:\\(?:[^\\\r\n,;:()"=]+\\)+', '...\'
    if ($pcname -and $pcname.Length -ge 4) { $c = $c -replace ('(?i)\b' + [regex]::Escape($pcname) + '\b'), '<pc>' }
    $c
}
$report = Join-Path $RunDir "victory-report.txt"
$clean | Set-Content -Encoding utf8 $report
Write-Host ($clean -join "`n")
Write-Host ""
Write-Host "Saved: $report"
if (-not $NoDesktop) {
    $desk = [Environment]::GetFolderPath("Desktop")
    Copy-Item $report (Join-Path $desk "victory-report.txt") -Force
    Write-Host "Copied to your Desktop: victory-report.txt  (send this file, plus victory.log if asked)"
}

@echo off
rem Mangrove 0.4.5-dev.2 launcher for PCs with 16 GB of RAM (as Play-mangrove.cmd, plus low-RAM shedding and smaller host-memory pools; a tester's 16 GB PC still ran out of memory at world entry with it on 0.4.5-dev.1; not run by us on this build). Arguments: 1st = s or x (console; default s = Series S), 2nd = rt (ray-traced lighting) or cap (frame capture) or -, 3rd = 30 (capped at 30 fps; default uncapped 60), 4th = auto (scripted menu keys); fg in any place = frame generation on from the start (it is off by default: switch it on in the F8 menu, Graphics, Frame generation); by default everything shaders write is copied back (correct faces); copyall in any place = accepted, changes nothing (that is the default); fastcopy in any place = copy-back by memory class on (faster, but known to stretch faces and people; this launcher keeps 32 lists in the air; rt turns it off again); fast = accepted, changes nothing (its settings are the default now).
rem Layout: this file sits in play-coolfox\ next to victory.exe; the title goes in game\ beside play-coolfox\; saves, caches and logs go to bvh-runs\ beside it.
setlocal
set "W=%~dp0.."
rem a game folder set beforehand (set VICTORY_GAME_DIR=D:\Games\MyDump) is kept; otherwise game\ beside play-coolfox\
set "GAME_IN=%VICTORY_GAME_DIR%"
rem Discord activity, on by default. To turn it off, put 0 in discord-app-id.local.txt beside this file (or set VICTORY_DISCORD_APP_ID=0 beforehand). Put your own app ID there to use that instead.
set "DISCORD_APP_ID=%VICTORY_DISCORD_APP_ID%"
for /f "delims==" %%v in ('set VICTORY_ 2^>nul') do set "%%v="
if not defined DISCORD_APP_ID if exist "%~dp0discord-app-id.local.txt" set /p "DISCORD_APP_ID="<"%~dp0discord-app-id.local.txt"
if not defined DISCORD_APP_ID set "DISCORD_APP_ID=1576370539780645025"
set "VICTORY_DISCORD_APP_ID=%DISCORD_APP_ID%"
rem the icon of the default app, and the text shown when hovering over it
if "%DISCORD_APP_ID%"=="1576370539780645025" set "VICTORY_DISCORD_IMAGE=https://cdn.discordapp.com/app-icons/1576370539780645025/908b497fa32762ba216d76d60fe194e9.png"
set "VICTORY_DISCORD_HOVER=Playing on Mangrove 0.4.5-dev.2"
for /f %%t in ('powershell -NoProfile -Command "Get-Date -Format yyyyMMdd-HHmmss"') do set "TS=%%t"
set "CONSOLE=series-s"
if /i "%~1"=="x" set "CONSOLE=series-x"
set "RUN=%W%\bvh-runs\%TS%-mangrove-16gb-%CONSOLE%-play"
mkdir "%RUN%"
rem --- rig (menu, control port, run folder, paths, log) ---
rem mod1: the menu and the control port; the run folder for its log tail and screenshots
set "VICTORY_MOD_MENU=1"
rem the F8 menu is drawn inside the picture and never takes the keyboard from the title (VICTORY_MENU_FRAME)
set "VICTORY_MENU_INPUT=1"
set "VICTORY_MENU_FRAME=1"
rem the local control port does not listen by default; a developer adds VICTORY_CONTROL=1 to my-settings.txt
set "VICTORY_CONTROL=0"
set "VICTORY_CONTROL_PORT=47800"
set "VICTORY_RUN_DIR=%RUN%"
set "VICTORY_MOD_SETTINGS=%W%\play-coolfox\mod-menu-settings.txt"
rem mod2: memory writes from the control port, only to the allow-list of this run folder
set "VICTORY_CONTROL_WRITE=1"
rem mod3: the clock and time-scale switches read their offsets from this local file (never committed)
set "VICTORY_MOD_ADDRESSES=%W%\mod-addresses.local.txt"
echo # write_memory allow-list: ^<address^>:^<bytes^> a line, e.g. image+0x1234:4 > "%RUN%\memory-write-allow.txt"
set "VICTORY_GAME_DIR=%W%\game"
if defined GAME_IN set "VICTORY_GAME_DIR=%GAME_IN%"
if not exist "%VICTORY_GAME_DIR%\game_scarlett_master.exe" echo The title was not found in "%VICTORY_GAME_DIR%": put your own copy in game\ beside play-coolfox\, or set VICTORY_GAME_DIR to its folder.
set "VICTORY_DATA_DIR=%W%\bvh-runs\data-9376"
robocopy "%VICTORY_DATA_DIR%\7952987A\saves" "%W%\bvh-runs\data-9376-backup\%TS%" /e /njh /njs /nfl /ndl >nul
rem a cache folder of its own for this version: the first start fills it (slow), later starts load it
set "VICTORY_CACHE_DIR=%W%\bvh-runs\cache-0.4.5"
set "VICTORY_LOG=warn,victory_gpu::bufpool=info,victory_gpu::host=info,victory_gpu::pipeline=info,victory_gpu::lazy=info,victory_hle::mousehook=info,victory_hle::controls=info,victory_hle::modules::dstorage=info,victory_gpu::device=info,victory_gpu::deser=info,victory_gpu::frame=info,victory_gpu::list=info,victory_gpu::queue=info,victory_gpu::copykeep=info,victory_gpu::descriptor=info,victory_gpu::copystat=info,victory_gpu::streamline=info,victory_hle::modules::fidelityfx=info"
set "VICTORY_TIMER_LOG=1"
rem trustno1 #2783: no address-space walk for the memory map line (diagnostics builds walk it every sixth memory line, 0.15-0.75 s on a thread of its own; its queries hold up other threads' memory calls)
set "VICTORY_MEMORY_MAP=0"
rem pipelines this run makes are written down, for "victory warm --used" before later runs
set "VICTORY_PIPELINE_BOOK=1"
rem 4th argument "auto": scripted menu keys (unattended runs)
if /i "%~4"=="auto" set "VICTORY_KEYS=30:Enter,35:Enter,50:Right,50.65:Enter,65:Enter,90:Enter,120:Enter"
if /i "%~5"=="prof" set "VICTORY_GUARD_LOCK_PROFILE=1"
if /i "%~6"=="alt" set "VICTORY_GUARD_SPIN=alt"
if /i "%~2"=="cap" set "VICTORY_CAPTURE=%RUN%\frames"
if /i "%~2"=="cap" mkdir "%RUN%\frames"
if /i "%~2"=="cap" set "VICTORY_DUMP_TARGETS=1"
if /i "%~2"=="cap" set "VICTORY_DUMP_P10=1"
if /i "%~2"=="cap" set "VICTORY_DUMP_BUFFERS=0x98343fe00:58368"
if /i "%~2"=="cap" set "VICTORY_LOG=%VICTORY_LOG%,victory_gpu::capture=info,victory_gpu::ambient=info"
rem --- switches (rem BAKE-> = judged win, later made the code default; keep the line until that exe is run) ---
rem prewarm: make the 64 KiB host copies during loading in batches (recipe Vice-Tay #178/#397)
set "VICTORY_TITLE_PREWARM_COUNT=3584"
rem water transmission passes (console wave64) as two 32-lane waves: no white "snow" sea on NVIDIA (coolfox-play 00d46122)
set "VICTORY_WAVE_WIDE_ONLY=6871d6e4b3ac9a10,926c46bab3b86bd6,a10179ab7eda0dc3,369cbe906ea72764,2cc4c197ee29e291"
rem batch-25 switches (all OFF = unset)
rem VICTORY_RENDERER_TEMPORAL off (FidelityFX), as dev.11
rem mod16b: RAZPORT list_pool_big / mapped_cache + UPLOAD_POOL + physical standby pressure fix + PR #394 RAM reclaim + 16 stripes + VRAM keep=1
set "VICTORY_LIST_POOL_BIG=1"
set "VICTORY_MAPPED_CACHE=1"
set "VICTORY_UPLOAD_POOL=1"
set "VICTORY_PRESSURE_PHYSICAL=1"
set "VICTORY_MAPPING_STRIPES=16"
rem VICTORY_TEXTURE_KEEP unset (off): with it on, trees flashed white
rem mod16cr: Chezzuss/VIctory#7 refresh_from_writers (live 0=off / 1=PR #7 / 2=PR #7 + cap-512 fix) + under-others diagnostics
set "VICTORY_REFRESH_FROM_WRITERS=1"
rem the title keeps seeing itself as the active window (f8f94cd1; part of the tested baseline)
set "VICTORY_KEEP_ACTIVE=1"
rem shipped mem10 (rtx5080/native c4e952d3): placed padding, guards tell the texture pass; 32 lists in the air (below)
set "VICTORY_PLACED_PADDING=1"
set "VICTORY_GUARD_TELLS_TEXTURES=1"
rem 16 GB launcher: 32 lists in the air (256 hold more memory), kept even with fastcopy; copy-back by memory class is off by default. Untested on a 16 GB PC with this build.
set "VICTORY_LATE_WAIT_LISTS=32"
set "VICTORY_HOST_TEXTURE_SCOPE=1"
rem mem11b: AVZ #376 differ off (relay landing 13.5 -> 29.9 ms with it on in 045534)
set "VICTORY_CPU2_DIFFER=0"
rem NX1 set (2026-11-26 18:36, clean, 23.7 fps heavy vs 20.0): uncapped 60 + perf switches. 3rd arg 30 = capped.
set "VICTORY_FRAME_UNCAP=max"
if "%~3"=="30" set "VICTORY_FRAME_UNCAP="
set "VICTORY_GUARD_OUTSIDE=1"
set "VICTORY_CARD_CHANGED_LIST=1"
rem VICTORY_CACHE_CORES off (A/B: ~1.5 ms faster)
set "VICTORY_DSTORAGE_EXPLICIT=1"
set "VICTORY_DSTORAGE_EVENTS=1"
rem DLSS Super Resolution (NVIDIA Streamline) in place of the title's upscaler where its files are there (run Get-DLSS.cmd once; nothing from NVIDIA is shipped here). The mode stays quality: never DLAA on Series S.
rem Without them: the title's own temporal pass (no leaf flicker, as 0.3.0-dev.1); VICTORY_RENDERER_TEMPORAL is not used while DLSS runs.
set "VICTORY_RENDERER_TEMPORAL=1"
set "VICTORY_DLSS=1"
set "VICTORY_DLSS_MODE=quality"
set "VICTORY_STREAMLINE_PRESENT=1"
set "VICTORY_STREAMLINE_DIR=%LOCALAPPDATA%\victory\nvidia-sdk\Streamline\bin\x64"
if not exist "%VICTORY_STREAMLINE_DIR%\sl.interposer.dll" echo DLSS files not found in "%VICTORY_STREAMLINE_DIR%": the title's own upscaling is used. For DLSS run Get-DLSS.cmd once ^(it downloads from NVIDIA; nothing from NVIDIA is shipped here^).
set "VICTORY_PSO_DEMAND_FIRST=1"
rem extra workers for pipelines draws asked for: about a third of this CPU's logical processors, as one of the F8 menu's choices (24 or more: 8; 12 to 23: 4; fewer: 0)
set "VICTORY_PSO_EXTRA_WORKERS=8"
if %NUMBER_OF_PROCESSORS% lss 24 set "VICTORY_PSO_EXTRA_WORKERS=4"
if %NUMBER_OF_PROCESSORS% lss 12 set "VICTORY_PSO_EXTRA_WORKERS=0"
set "VICTORY_PSO_BOOST=1"
set "VICTORY_PSO_DEMAND_MOST=1"
set "VICTORY_PSO_DEDUPE=1"
rem VICTORY_ATTR_SKIP=2 removed 07:10: the title CPU reads write-combine memory (probe, 71 sites); adaptive version in progress
set "VICTORY_ABSENT_ONCE=1"
set "VICTORY_SETTLE_ROOM=1"
set "VICTORY_CHECKS_BEFORE_HOST=1"
set "VICTORY_ASK_EARLY=2"
rem mod13 switches (launch-time env, default off = old path): set "VICTORY_ASK_FINE=1" / set "VICTORY_DRAW_KEEP=1"
set "VICTORY_BURY_LAG=16"
set "VICTORY_TITLE_PRIORITIES=0"
rem run MEM4 (clean vs NX1, 24.0 fps / 44.0 ms heavy): far-tree tint fix + library save off-play + Series S target room
set "VICTORY_AMBIENT_HUE=1"
set "VICTORY_LIBRARY_STORE_LATER=1"
set "VICTORY_LIBRARY_SAVE_S=300"
set "VICTORY_TARGETS_ROOM_SETTLED=1"
rem Series S renders smaller targets (1,299 MB of them measured, about 3,000 MB on Series X): the texture queue keeps 1,536 MB of the card for them, not the exe's 3,072
if "%CONSOLE%"=="series-s" set "VICTORY_CARD_ROOM_FOR_TARGETS_MB=1536"
set "VICTORY_TARGET_PRIORITY=1"
rem cool_fox's Play-VIctory.cmd pareto-residency settings
set "VICTORY_AMBIENT_AIR=1.5"
rem TEXTURE_NO_WAIT=0 (rainbow fix) reverted 15:50: run S with it had broken water and sky; retest alone later
set "VICTORY_TEXTURE_NO_WAIT=1"
set "VICTORY_CARD_REHASH_RUNS=1"
set "VICTORY_JOIN_COPIES=1"
set "VICTORY_INDIRECT_WINDOW=1"
set "VICTORY_RELAY_COPY=1"
set "VICTORY_CARD_STEPS=2"
set "VICTORY_INDIRECT_BATCH=2"
set "VICTORY_MAP_THREADS=1"
rem helper threads from this CPU's logical processors: wide work a quarter of them (2 to 8, the exe's own rule; 8 on 32), list translation half of them (2 to 8; the exe's own default is 8 whatever the CPU)
set /a "WT=%NUMBER_OF_PROCESSORS%/4"
if %WT% gtr 8 set "WT=8"
if %WT% lss 2 set "WT=2"
if not defined VICTORY_WIDE_THREADS set "VICTORY_WIDE_THREADS=%WT%"
set /a "TT=%NUMBER_OF_PROCESSORS%/2"
if %TT% gtr 8 set "TT=8"
if %TT% lss 2 set "TT=2"
set "VICTORY_THIN_THREADS=%TT%"
set "VICTORY_SHOW_AFTER=1"
set "VICTORY_AMBIENT=0.8"
set "VICTORY_THIN=1"
set "VICTORY_JOIN_PARTS=8"
set "VICTORY_UPLOAD_AHEAD=1"
set "VICTORY_FILE_BUFFERED=1"
set "VICTORY_BAKE_PASS_SKIP=1"
set "VICTORY_WIDE_EACH_INLINE=1"
set "VICTORY_CARD_PASS_BATCH=1"
set "VICTORY_CHANGED_RUNS=1"
set "VICTORY_SEND_ONE_PASS=1"
set "VICTORY_LAND_ON_HELPER=1"
set "VICTORY_PLACED_ORDER=1"
set "VICTORY_WIDE_CHUNK=8"
set "VICTORY_WAIT_SPIN=50"
set "VICTORY_CARD_BUFFERS_MIN_KB=64"
set "VICTORY_WATER_SCATTER=title"
rem dkdknight 3fecdc50: wide card compare (their city A/B -4..5 ms/frame)
set "VICTORY_COMPARE_WIDE=1"
rem scout 1255: texture pool off (141119: card -1.6 GB, prep 39.1 -> 34.3 ms)
rem ours: no glowing eyes (ray-traced reflections cleared while the structure builder is off)
set "VICTORY_REFLECTION=miss"
rem relay race guard (AVZ #138: RELAY=2 + CARD_STEPS=2 without it lands stale pieces)
set "VICTORY_FETCH_CHECK=1"
if /i "%~2"=="rt" set "VICTORY_BVH_BUILDER=1"
if /i "%~2"=="rt" set "VICTORY_REFLECTION="
rem mod19 launch-only switches (trustno1 #501 lazy compare, #497 wait once); both default off in the exe
set "VICTORY_LAZY_COMPARE_MB=64"
set "VICTORY_LAZY_NARROW=1"
set "VICTORY_PIPELINE_WAIT_ONCE=1"
rem mod32 launch switches ON (live switches also flip in the menu / set_switch)
set "VICTORY_TEXTURE_HELD_CAP=128"
rem mod34 ports (only act with rt): size copies of the builder behind the list; memory.rs tells its own writes
set "VICTORY_BVH_SIZE_COPY=1"
rem mod37 lazy landing (#1184 + keep_ahead) ON; #1173 VICTORY_PIPELINE_PRESSURE left unset=off
set "VICTORY_LAZY_LAND=1"
rem mod40 swap buffers: triple buffering explicitly ON (exe default=2)
set "VICTORY_SWAP_BUFFERS=3"
rem PIPE-SPEED-1: cold-start pipeline speed, all four items ON (each its own switch; all unset = the old code)
rem 1 workers: the count adapts to this CPU (logical processors - 4, or two thirds of them if more; 4 to 20), known-slow compiles at once half of that (up to 10); the extra workers prewarm too (live: pso_extra_prewarm)
set /a "PW=%NUMBER_OF_PROCESSORS%-4"
set /a "PW2=%NUMBER_OF_PROCESSORS%*2/3"
if %PW2% gtr %PW% set "PW=%PW2%"
if %PW% lss 4 set "PW=4"
if %PW% gtr 20 set "PW=20"
rem 16 GB: at most 8 workers (each compile holds memory; the exe's own default is 8 at most under 32 GiB)
if %PW% gtr 8 set "PW=8"
set /a "PS=%PW%/2"
if %PS% gtr 10 set "PS=10"
if %PS% lss 1 set "PS=1"
set "VICTORY_PIPELINE_WORKERS=%PW%"
set "VICTORY_PIPELINE_SLOW=%PS%"
set "VICTORY_PSO_EXTRA_PREWARM=1"
rem 2 order: compute first, then one pipeline per shader set, variants after; the slow lane runs from the start (live: pso_base_first)
set "VICTORY_PSO_BASE_FIRST=1"
rem 3 seeded early list: a hash-only seed (keys, slow ms, shader hashes; no shader code), bundled as early-seed-0.4.5.bin; one seed and one order serve both console modes: a run in x asks for the same pipeline keys as runs in s (made from runs in s and one in x with rt, 30 Nov)
set "VICTORY_EARLY_SEED=%~dp0early-seed-0.4.5.bin"
rem 4 world-entry gate: once a frame drops 64 draws for pending pipelines, for 60 s draws wait up to 250 ms a frame instead of being dropped
set "VICTORY_FIRST_FRAMES_WAIT=60,250,64"
rem PIPE-SPEED-2: first-use order, gentler gate, and prefetch
rem 1 prefetch at the title's first pipeline (trustno1 #1268 idea): needs this PC's own pipeline book with its shaders; on an empty cache it starts nothing
set "VICTORY_PIPELINE_PREFETCH=1"
rem    slow compiles at once until world entry (0 = no limit; VICTORY_PIPELINE_SLOW after)
set "VICTORY_PREFETCH_SLOW=0"
rem 2 first-use order (hash-only keys, bundled as first-use-0.4.5.txt): the first-scene set (menus + new-game opening + first minute) first, later tiers after
set "VICTORY_PREFETCH_ORDER=%~dp0first-use-0.4.5.txt"
rem 3 gentler gate: only draws whose drop leaves a hole wait (compute, depth, opaque); blending ones drop at once; closes when the first-scene set is made
set "VICTORY_GATE_HOLES=1"
set "VICTORY_GATE_UNTIL_SCENE=1"
rem 4 the line at world entry: pipelines ready at world entry: X of Y first-scene set, Z queued
set "VICTORY_WORLD_ENTRY_LINE=1"
rem SHADOW-TILES: the title's GPU-made shadow and fog/cloud tile lists kept from title bytes and fenced (live: tile_lists)
set "VICTORY_TILE_LISTS=both"
rem clouds: the cloud ray-tile sort's local-memory atomics in loops fenced and its out-of-range local memory reads 0 (ports of gurvancampion 2d58acc5a = readmet3xt-lab/foxhound 9f8838b, with trustno1 #938's face exemption); held to the cloud sort program by default
set "VICTORY_LDS_LOOP_ATOMICS=1"
set "VICTORY_LDS_BOUNDS=1"
rem world entry: new host memory in one burst (level 2: stock kept, windows off the table lock, 4 queues)
set "VICTORY_ENTRY_BURST=2"
rem freezes: the title's mapping calls and frees no longer wait behind the guards' lock; write faults change protection after letting go of it (level 3; live switch map_decouple)
set "VICTORY_MAP_DECOUPLE=3"
rem loading: draws that would leave a hole wait for their pipeline at every scene, and after a loading screen with no frame budget (level 3, the load hold; live switch gate_always)
set "VICTORY_GATE_ALWAYS=3"
rem freed physical page numbers given out again (Dont-DMCA-ME 108a8971), a block whose mapping is smaller than the block opens the pages that exist (Marker689 454043c5)
set "VICTORY_PAGE_RECYCLE=1"
set "VICTORY_SMALL_MAP_OPEN=1"
rem DirectStorage workers below normal, raised while requests wait (Melsinus b8b55ab5)
set "VICTORY_DSTORAGE_PRIORITY=below"
set "VICTORY_DSTORAGE_BOOST_MS=16"
rem repeat-launch "BAD state" fix: every sampler (static and heap) made through one kept list right after the device (1 is also the exe's default)
set "VICTORY_SAMPLER_FIRST=1"
rem the pipeline packet's wave-32 bit and launch settings as the console keeps them
set "VICTORY_PIPELINE_PACKET=1"
rem green tree tops: a texture slot with no view yet shows a neutral gray texture, not a null view that turns green (port of trustno1 #1179, EduardoMFOliveira)
set "VICTORY_NEUTRAL_UNMAKE=1"
rem streaming: the title's page-mapping calls go before texture refreshes, textures DirectStorage just wrote go first, real-time queues get 3 workers of their own (needs DSTORAGE_PRIORITY=below, set above)
set "VICTORY_MAP_FIRST=1"
set "VICTORY_STREAM_FIRST=1"
set "VICTORY_DSTORAGE_RT_WORKERS=3"
rem streaming ports: DirectStorage buffers not zeroed before being written over (trustno1 #3607), a file stays open until its reads finish (#3586), shared card-copy piece hashes (#3592)
set "VICTORY_DSTORAGE_OVERWRITE=1"
set "VICTORY_DSTORAGE_FILE_HOLD=1"
set "VICTORY_HASH_SLICES=1"
rem OFF on purpose: show_new_only (texture flicker), present_drain (clean at 64 lists but no faster), flight_capture (no visible gain), title_raise, the stream trace and the DirectStorage log
set "VICTORY_SHOW_NEW_ONLY=0"
set "VICTORY_PRESENT_DRAIN=0"
set "VICTORY_FLIGHT_CAPTURE=0"
rem frame generation (DLSS FG): ready but off; the F8 menu (Graphics, Frame generation) switches it on, or start with the argument fg. The NVIDIA App's frame generation override, if set for victory.exe, wins over this.
for %%a in (%*) do if /i "%%~a"=="fg" set "VICTORY_FRAMEGEN=1"
rem --- 0.4.5-dev.2 defaults: the set judged in the batch runs on an RTX 5080 (frame generation off), with the safe pair: 32 lists in the air above, copy-back by memory class off below ---
rem descriptor table entries a list already brought up to date are left as they are (table_same; after trustno1-coder 426f5764a, 101Leafy)
set "VICTORY_TABLE_SAME=1"
rem our helper threads on the processors whose last-level cache is not the title's (two-die processors; one die: nothing changes; after DoubleGhosty/cool_fox #183)
set "VICTORY_OWN_CPUS=auto"
rem our own writes of title memory flush only what reads the written bytes (written_at; after trustno1-coder #3524), mark only the 4 KiB parts they met (wrote_parts), and blocking fence waits wait for their own value (fence_narrow; both after trustno1 #3500, SackDipo). wrote_parts and fence_narrow were the argument fast in 0.4.0-dev.1.
set "VICTORY_WRITTEN_AT=1"
set "VICTORY_WROTE_PARTS=1"
set "VICTORY_FENCE_NARROW=1"
rem pages other views show too change protection outside the guards' lock (alias_protect_unlocked; after ScymicX, trustno1-coder #3760)
set "VICTORY_ALIAS_PROTECT_UNLOCKED=1"
rem copy-back by memory class (after x86, trustno1-coder #3838): shader writes into memory the game reads back rarely stay on the graphics card instead of being copied back to the game's memory every frame.
rem    NOT how the console works: the game may read some of that memory and then sees older bytes. Off with ray-traced lighting (rt), where upstream testers saw the lighting blink; held off in the exe too.
rem    DEFAULT: off (0) with 32 lists in the air = everything shaders write is copied back to the game's memory, as the console does: correct faces.
rem    FASTCOPY (opt-in): copy-back by memory class on (live switch unified_back) with the lists kept at 32 here. Faster, but measured to stretch faces and people on every launch, and switching it off in the F8 menu afterwards does not heal it. rt always forces the safe pair; copyall is accepted and changes nothing.
rem    unified_keep_stores 0 = a page the game wrote goes up whole; wc_pieces 2 and unified_alias 1 = the measured set; the read blocks: memory the game was seen reading is always copied back
set "VICTORY_UNIFIED_BACK=0"
set "VICTORY_UNIFIED_KEEP_STORES=0"
set "VICTORY_UNIFIED_NONCOHERENT=0"
set "VICTORY_WC_PIECES=2"
set "VICTORY_UNIFIED_ALIAS=1"
set "VICTORY_UNIFIED_READ_BLOCKS=%~dp0unified-read-blocks.txt"
set "VICTORY_LOG=%VICTORY_LOG%,victory_gpu::memclass=info"
rem copyall: accepted, changes nothing (the default already copies everything back)
for %%a in (%*) do if /i "%%~a"=="fastcopy" set "VICTORY_UNIFIED_BACK=1"
rem rt comes last: ray-traced lighting always gets the safe pair, even with fastcopy
if /i "%~2"=="rt" set "VICTORY_UNIFIED_BACK=0"
if /i "%~2"=="rt" set "VICTORY_LATE_WAIT_LISTS=32"
rem left unset (off, the old path): port_guard, cheap_prep, written_epochs, bury_aside, sweep_aside, prep_split, stretch_route, submit_split, pass_frame, frame_throttle, range_memo, parallel_copy_back, texback_whole, texback_dedupe, open_unlocked, wc_no_back, land_free; and the test-run variables VICTORY_START_*, VICTORY_CUTSCENE_WATCH, VICTORY_CAMERA_KEEP, VICTORY_WINDOW
rem fast: accepted and changes nothing in this version (wrote_parts and fence_narrow are the default now; this launcher keeps 32 lists in the air, even with fastcopy). The F8 lists row offers only 16 and 32, never 512.
rem --- 16 GB RAM (as Mangrove 0.3.0-dev.1 Play-mangrove-16gb.cmd) ---
rem low-RAM shedding: under 1536 MB free RAM, idle host copies (title memory windows, texture copies) go, least lately used first, up to 256 MB a second, until free RAM is 512 MB above that floor (VICTORY_LOW_RAM_FLOOR_MB / _TARGET_MB / _SHED_MB / _WINDOWS_MB / _TEXTURES_MB; _PIPELINES=1 also slows pipeline making, off)
set "VICTORY_LOW_RAM=1"
rem after every memory line: our live buffers in the memory shared with the card, by who asked, against what the system counts there, and the rest unexplained (a few calls per new buffer; neutral on frame time in our runs). Says what fills that memory on a PC that runs out.
set "VICTORY_OTHER_COUNT=1"
rem 16 GB RAM preset: smaller host-memory pools so the game does not page; also frees unmapped placed copies
set "VICTORY_LIST_POOL_BIG=0"
set "VICTORY_MAPPED_CACHE=0"
set "VICTORY_UPLOAD_POOL=0"
set "VICTORY_TEXTURE_KEEP=0"
set "VICTORY_UPLOAD_AHEAD=0"
set "VICTORY_LAZY_COMPARE_MB=0"
set "VICTORY_SNAPSHOT_POOL=64"
set "VICTORY_SCRATCH_SPARE_MB=128"
set "VICTORY_TEXTURE_HELD_CAP=128"
set "VICTORY_PIPELINE_PRESSURE=1"
set "VICTORY_PRESSURE_PHYSICAL=1"
set "VICTORY_SWEEP_UNMAPPED=1"
set "VICTORY_SWAP_BUFFERS=2"
set "EXE=%~dp0victory.exe"
rem --- settings file from the launcher window (Mangrove.exe). Its path comes in MANGROVE_SETTINGS_FILE, which is unset when this file is started by hand: then nothing here runs. Each line VICTORY_NAME=value is set after every default above, if NAME has only capitals, digits and _ and the value only letters, digits and _ . , : = + - (not starting with =); lines starting with # are comments; any other line is skipped and counted. A line that ends in LF alone is skipped and counted too, so a file saved with LF-only line endings is skipped whole (but for a last line with no line end); the window always writes CRLF. ---
if defined MANGROVE_SETTINGS_FILE if not exist "%MANGROVE_SETTINGS_FILE%" echo The launcher's settings file was not found: "%MANGROVE_SETTINGS_FILE%"
if defined MANGROVE_SETTINGS_FILE set "MANGROVE_SETTINGS_SKIPPED=0"
if defined MANGROVE_SETTINGS_FILE if exist "%MANGROVE_SETTINGS_FILE%" for /f "usebackq tokens=1,* delims==" %%a in (`findstr /r /x /c:"VICTORY_[ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_][ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_]*=[-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.,:+][-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.,:+=]*" /c:"VICTORY_[ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_][ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_]*=" ^< "%%MANGROVE_SETTINGS_FILE%%"`) do set "%%a=%%b"
if defined MANGROVE_SETTINGS_FILE if exist "%MANGROVE_SETTINGS_FILE%" for /f "usebackq eol=# delims=" %%a in (`findstr /r /v /x /c:"VICTORY_[ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_][ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_]*=[-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.,:+][-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.,:+=]*" /c:"VICTORY_[ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_][ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_]*=" /c:"#.*" ^< "%%MANGROVE_SETTINGS_FILE%%"`) do set /a "MANGROVE_SETTINGS_SKIPPED+=1"
if defined MANGROVE_SETTINGS_FILE if not "%MANGROVE_SETTINGS_SKIPPED%"=="0" echo %MANGROVE_SETTINGS_SKIPPED% lines of the launcher's settings file were skipped (not VICTORY_NAME=value with a plain value).
rem --- end of the settings file from the launcher window ---
set > "%RUN%\env.txt"
cd /d "%W%"
"%EXE%" run "%VICTORY_GAME_DIR%\game_scarlett_master.exe" --execute --console %CONSOLE% >> "%RUN%\victory.log" 2>&1
echo exit %ERRORLEVEL% > "%RUN%\exit.txt"

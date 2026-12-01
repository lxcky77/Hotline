use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

victory_core::launch_var!("VICTORY_SKIP_CPU_CHECK", "0", "Starts the title on a CPU without AVX2 (1; under CPU emulation such as Intel SDE)");

#[cfg(any(windows, test))]
const SKIP_CPU_CHECK_ENV: &str = "VICTORY_SKIP_CPU_CHECK";

#[cfg(any(windows, test))]
fn skip_cpu_check(value: Option<&str>) -> bool {
    value == Some("1")
}

#[cfg(any(windows, test))]
fn check_cpu_features_with(has_avx2: bool, skip_env: Option<&str>) -> Result<()> {
    if has_avx2 || skip_cpu_check(skip_env) {
        return Ok(());
    }
    anyhow::bail!(
        "this CPU does not support AVX2, which Xbox Series titles require; \
         set {SKIP_CPU_CHECK_ENV}=1 to bypass this check (for example under CPU emulation such as Intel SDE)"
    );
}

/// Pre-flight check before executing title code: Xbox Series binaries are
/// compiled for Zen 2 and require AVX2.
#[cfg(windows)]
fn check_cpu_features() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_avx2 = true;
    let skip = std::env::var(SKIP_CPU_CHECK_ENV).ok();
    check_cpu_features_with(has_avx2, skip.as_deref())
}

victory_core::launch_var!("VICTORY_RENDERER_TEMPORAL", "0", "The renderer's temporal path, with a patched image of its own (1)");

/// The scene scale to patch the title's FidelityFX path in at
/// (`renderer_upscaler::prepare_upscaler`), if at all, and what to say of a
/// change to what was asked.
///
/// `wanted`: something needs that path (DLSS or frame generation). With DLSS
/// taking the upscalings (`dlss_available`) any scale up to the title's own
/// 2/3 goes. Without it the title's own FidelityFX upscales, and its shipping
/// FSR4 carries the Series S tables only (1280x720 or 1920x1080 in, 1920x1080
/// out): at another size its context is not made and the title, which does
/// not look, divides by zero at its first upscaling (0xc0000094). So without
/// DLSS the path is left out on Series X, and on Series S the scene is at
/// 1280x720. DLAA's full-size scene has no room in the title's memory (its
/// allocator stops it while loading, 0x80000003), so it is quality.
/// (James's 3cde852d; DLAA as in VIctory-NVIDIA #663.)
#[cfg(windows)]
fn upscaler_mode(
    wanted: bool,
    dlss_available: bool,
    series_s: bool,
    asked: victory_hle::streamline::Mode,
) -> (Option<victory_hle::streamline::Mode>, Option<&'static str>) {
    use victory_hle::streamline::Mode;
    match (wanted, dlss_available, series_s) {
        (false, _, _) => (None, None),
        (true, true, _) if asked == Mode::Dlaa => (
            Some(Mode::Quality),
            Some("dlaa needs a scene the size of the output, which the title has no room for: quality instead"),
        ),
        (true, true, _) => (Some(asked), None),
        (true, false, false) => (
            None,
            Some(
                "the title's FidelityFX path is left out: without DLSS the title's own FidelityFX upscales, which takes the Series S sizes only (1920x1080 out), and on Series X the title stops at its first upscaling; frame generation needs VICTORY_DLSS=1 there",
            ),
        ),
        (true, false, true) if asked == Mode::Quality => (Some(asked), None),
        (true, false, true) if asked == Mode::Dlaa => (
            Some(Mode::Quality),
            Some("scene at 1280x720 (quality): without DLSS the title's own FidelityFX upscales, and the title has room for no larger scene"),
        ),
        (true, false, true) => (
            Some(Mode::Quality),
            Some("scene at 1280x720 (quality): without DLSS the title's own FidelityFX upscales, which takes 1280x720 in only here (1920x1080 does not fit in memory)"),
        ),
    }
}

/// The mode Streamline is started with (it keeps and logs it): `asked` as far
/// as [`upscaler_mode`] is sure to change it before Streamline has said what
/// is available. DLAA with DLSS asked is quality whether DLSS is there or not,
/// and so is any mode on Series S with frame generation alone. (DLSS asked but
/// not available on Series S is known only afterwards: no DLSS runs then.)
#[cfg(windows)]
fn launch_mode(dlss_asked: bool, series_s: bool, asked: victory_hle::streamline::Mode) -> victory_hle::streamline::Mode {
    use victory_hle::streamline::Mode;
    match (dlss_asked, series_s) {
        (true, _) if asked == Mode::Dlaa => Mode::Quality,
        (false, true) => Mode::Quality,
        _ => asked,
    }
}

/// The end of the `upscaling` line: the scene's scale if the FidelityFX path
/// was patched in (`patched`), else what that leaves DLSS and frame
/// generation (`available`: either is) with.
#[cfg(windows)]
fn scene_status(available: bool, series_s: bool, patched: Option<victory_hle::streamline::Mode>) -> String {
    match patched {
        Some(m) => format!(", scene at the {} scale ({})", m.name(), m.scale()),
        None if !available => String::new(),
        None if series_s => ", renderer not patched: the title's own FidelityFX path and scale".into(),
        None => ", but idle: renderer 7 not patched in, the title's own temporal pass (renderer 6) gives them no upscalings".into(),
    }
}

#[cfg(windows)]
pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Console,
) -> Result<()> {
    use std::sync::Arc;
    use victory_hle::{HleResolver, HostPolicy};
    use victory_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    if execute {
        check_cpu_features()?;
    }
    // A title that relaunched itself: the old process must be gone first.
    victory_hle::modules::lifecycle::wait_for_previous();
    let cfg = victory_core::Config::load()?;
    victory_hle::modules::controls::configure(cfg.controls.as_ref())
        .map_err(anyhow::Error::msg)?;
    victory_hle::modules::controls::configure_menu(
        cfg.source.as_deref().unwrap_or_else(|| Path::new("victory.toml")),
    )?;
    // DLSS and frame generation (`VICTORY_DLSS`, `VICTORY_FRAMEGEN`): Streamline
    // is loaded before anything of the title or the host GPU, and fails soft;
    // only if it offers one of them does the title render through its
    // FidelityFX path, which DLSS takes over (`renderer_upscaler`; Series S
    // takes it by itself).
    let mut asked = victory_hle::streamline::Asked::from_env().map_err(anyhow::Error::msg)?;
    let series_s = matches!(console, Console::SeriesS);
    let asked_mode = asked.mode;
    asked.mode = launch_mode(asked.dlss, series_s, asked_mode);
    let available = victory_hle::streamline::init(&asked);
    let (upscaler, changed) = upscaler_mode(
        available.dlss || available.framegen,
        available.dlss,
        series_s,
        asked_mode,
    );
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let mut prepared = victory_loader::prepare(&original)?;
    let hash = prepared.original_hash.to_hex();
    match victory_game::identify(&hash) {
        Some(build) => println!("build          {} ({hash})", build.label),
        None => println!("build          unknown ({hash})"),
    }
    // To stdout, which the launchers send to the log whatever its filter:
    // every log names the build and the switches it ran with.
    println!("emulator       {}", identity());
    println!("switches       {}", switches(std::env::vars_os()));

    // VICTORY_RENDERER_TEMPORAL=1: the title's own temporal pass (renderer 6)
    // in place of its FidelityFX path (trustno1-coder/VIctory-NVIDIA #1299).
    // Not with DLSS or frame generation, which take that path over. The
    // patched image has a cache directory of its own; unset: as before.
    let temporal = std::env::var("VICTORY_RENDERER_TEMPORAL").as_deref() == Ok("1");
    let mut patched = None;
    let images = if let Some(mode) = upscaler {
        if temporal {
            println!("display        VICTORY_RENDERER_TEMPORAL=1 ignored: DLSS or frame generation takes the FidelityFX path");
        }
        match crate::renderer_upscaler::prepare_upscaler(&mut prepared, mode) {
            Ok(()) => {
                patched = Some(mode);
                println!("display        the title's output, scene at {} of it through its FidelityFX path (renderer 7, {})", mode.scale(), mode.name());
                cfg.cache_subdir(&format!("images/upscaler-{}", mode.name()))?
            }
            Err(e) => {
                println!("display        the title's FidelityFX path was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else if temporal {
        match crate::renderer_temporal::prepare_temporal(&mut prepared) {
            Ok(()) => {
                println!("display        the title's own temporal pass (renderer 6), not its FidelityFX path (VICTORY_RENDERER_TEMPORAL=1)");
                cfg.cache_subdir("images/renderer-temporal")?
            }
            Err(e) => {
                println!("display        the renderer was not patched: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else {
        cfg.cache_subdir("images")?
    };
    // Said only now: DLSS and frame generation get upscalings only through
    // renderer 7, so what they do hangs on whether the patch took.
    if asked.any() {
        use victory_hle::streamline::plan::FramegenAsk;
        println!(
            "upscaling      DLSS {}, frame generation {}{}",
            if available.dlss { "on" } else if asked.dlss { "asked, not available" } else { "off" },
            match (available.framegen, asked.framegen_ask) {
                (true, FramegenAsk::Default) => "ready, off by default (F8 Graphics > Frame generation, VICTORY_FRAMEGEN=1 or the launcher argument fg)",
                (true, _) => "on",
                (false, FramegenAsk::Default) => "off (not available here: see the log)",
                (false, FramegenAsk::ForcedOff) => "off (VICTORY_FRAMEGEN=0)",
                (false, _) if asked.framegen => "asked, not available",
                (false, _) => "off",
            },
            scene_status(available.dlss || available.framegen, series_s, patched)
        );
    }
    // After the line above: a report (`Report-Log.ps1`) takes the first.
    if let Some(why) = changed {
        eprintln!("upscaling      {why}");
    }
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let image = victory_loader::load(&prepared, &images)?;
    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: run 65's memory map).
    let image_name = prepared.file_name();
    drop(prepared);
    drop(original);
    victory_hle::runtime::set_main_image(image.base());
    victory_hle::runtime::set_image_path(image.base(), exe);
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    victory_hle::modules::files::mount_at('G', title_dir);
    let temp = cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    victory_hle::modules::files::mount_at('T', &temp);
    victory_hle::runtime::set_title(victory_hle::runtime::Title { storage, ..title });
    victory_hle::console::set(match console {
        Console::SeriesX => victory_hle::console::Console::SeriesX,
        Console::SeriesS => victory_hle::console::Console::SeriesS,
    });
    println!("console        {}", victory_hle::console::current().name());
    let dlls = victory_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        victory_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }
    let imported: Vec<&str> = image
        .info()
        .imports
        .iter()
        .map(|m| m.dll.as_str())
        .collect();
    let mapped: Vec<&str> = dlls.iter().map(|(name, _)| name.as_str()).collect();
    let absent = absent_title_dlls(&imported, &mapped, &wanted);
    if !absent.is_empty() {
        let message = format!(
            "{} not in {}, and neither the host nor VIctory provides {}: the package is \
             incomplete; copy every file of the package next to the executable",
            absent.join(", "),
            title_dir.display(),
            if absent.len() == 1 { "it" } else { "them" },
        );
        println!("missing dlls   {message}");
        // None of their imports can be bound, so the title stops at its first
        // call into one (the title 1.0.2.1 at +0x2237178 during
        // System Init, #930) with nothing saying why. Stubs only if asked for.
        if execute && matches!(unimplemented, Unimplemented::Trap) {
            anyhow::bail!(
                "the title's own DLLs are missing: {message} (`--unimplemented zero` runs it anyway)"
            );
        }
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    // The title's FidelityFX calls go through ours when DLSS or frame
    // generation is on (bound as before otherwise).
    let interposed = victory_hle::modules::fidelityfx::Interpose { inner: &with_dlls };
    show(&exe_name, image.bind_imports(&interposed, policy)?);
    // The frame rate (VICTORY_FRAME_INTERVAL_MS, off without it): our frame
    // clock ticks at that interval (victory-gpu), and the title is given
    // the matching rate in place of its setting's 30 (VICTORY_TITLE_FPS
    // overrides it; `off` leaves the title alone).
    // VICTORY_LOAD_FPS=<rate> (avatarmanz #449): the title runs at that rate
    // while it loads and at its playing rate after (the one above, or its
    // 30): at 25 or more frames a second it baked its characters' skin
    // before the textures were there, and every head was without it for the
    // run (Linux, RX 7900 XTX, #400); at 5 they were there. The end of
    // loading is victory-gpu's (no bake for ten seconds). Unset: as before.
    #[cfg(windows)]
    if execute
        && let Some(load) = std::env::var("VICTORY_LOAD_FPS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|r| (1..1000).contains(r))
    {
        use victory_loader::frame_rate::{Patched, SITES, apply, change, title_rate};
        let play = victory_loader::frame_rate::asked_interval_ms()
            .and_then(|ms| title_rate(ms, std::env::var("VICTORY_TITLE_FPS").ok().as_deref()))
            .unwrap_or(30);
        let size = image.info().size_of_image as usize;
        let base = image.base();
        // SAFETY: the image stays mapped and nothing of it has run yet.
        let done = unsafe { apply(base, size, load, &SITES) };
        let patched = done.iter().filter(|d| **d == Patched::Done).count();
        println!("frame rate: the title's rate {load} while it loads, {play} after ({patched} of {} reads of its setting patched)", SITES.len());
        if patched > 0 {
            std::thread::spawn(move || {
                while !victory_core::LOADING_OVER.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                // SAFETY: the title's image, mapped for the run.
                let changed = unsafe { change(base, size, load, play, &SITES) };
                println!("frame rate: loading over, the title's rate {play} from now ({changed} sites)");
            });
        }
    } else if execute && let Some(ms) = victory_loader::frame_rate::asked_interval_ms() {
        use victory_loader::frame_rate::{Patched, SITES, apply, title_interval_us, title_rate};
        let asked = std::env::var("VICTORY_TITLE_FPS").ok();
        match title_rate(ms, asked.as_deref()) {
            Some(rate) => {
                let size = image.info().size_of_image as usize;
                // SAFETY: the image stays mapped and nothing of it has run yet.
                let done = unsafe { apply(image.base(), size, rate, &SITES) };
                let patched = done.iter().filter(|d| **d == Patched::Done).count();
                println!(
                    "frame rate: our clock {ms} ms; the title's rate {rate} ({patched} of {} reads of its setting patched; it asks for {} us at 60 Hz)",
                    SITES.len(),
                    title_interval_us(rate, false)
                );
            }
            None => println!("frame rate: our clock {ms} ms; the title's own rate (30) left as it is"),
        }
    }
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped, and nothing of it has run yet.
        unsafe { victory_loader::write_sites::apply_asked(&image_name, image.base(), size) };
        if std::env::var_os("VICTORY_CONTROL_WRITE").is_some_and(|v| v == "1")
            && std::env::var_os("VICTORY_TELEPORT").is_none_or(|v| v != "0")
        {
            // SAFETY: the image stays mapped, and nothing of it has run yet.
            let hooked = unsafe { victory_loader::teleport::apply(image.base(), size) };
            if hooked {
                println!(
                    "teleport: hooked main tick (+{:#x})",
                    victory_loader::teleport::TICK_CALL_RVA
                );
            } else {
                println!("teleport: skipped (bytes differ or image too small)");
            }
        }
    }
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    #[cfg(windows)]
    crate::discord::start();
    victory_loader::report_crashes();
    victory_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    victory_hle::runtime::use_console_timers();
    // SAFETY: the title image is mapped and bound, and no title thread runs yet.
    unsafe { victory_hle::mousehook::install(image.base()) };
    #[cfg(feature = "diagnostics")]
    diagnostics(&image, &cfg);
    quiet_title_watchdog(image.base(), image.info().size_of_image as usize);
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    victory_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    let size = image.info().size_of_image as usize;
    // `VICTORY_TILE_FILL_STOP=0` (FLICKER-REGRESS-3, launch only: the fill
    // runs once, at load): the title's own loop, as in dev.21 (28810ce13).
    if tile_fill_stop(std::env::var("VICTORY_TILE_FILL_STOP").ok().as_deref()) {
        // SAFETY: the image stays mapped, and nothing of it has run yet.
        unsafe { victory_loader::stop_past_the_table(image.base(), size) };
    } else {
        println!("tile fill: left as the title has it (VICTORY_TILE_FILL_STOP=0)");
    }
    // SAFETY: imports are bound; from here on we run title code.
    let main = unsafe { Arc::new(image).spawn_main(dlls)? };
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    println!("title exited with {code}");
    Ok(())
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
fn diagnostics(image: &victory_loader::LoadedImage, cfg: &victory_core::Config) {
    victory_loader::dump_stacks_on_schedule();
    victory_loader::profile_on_schedule(victory_hle::frame_phase);
    victory_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    timers(image.base(), image.info().size_of_image as usize);
    poke(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `VICTORY_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("VICTORY_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    victory_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}

/// Debugging aid: `VICTORY_WATCH=<rva>,...` (hex) logs the u32 at each
/// title+rva whenever it changes, polled every 5 ms (an engine's state, say).
#[cfg(all(windows, feature = "diagnostics"))]
fn watch(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_WATCH") else {
        return;
    };
    let rvas: Vec<usize> = list
        .split(',')
        .filter_map(|r| usize::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok())
        .filter(|&rva| rva + 4 <= size)
        .collect();
    std::thread::spawn(move || {
        let mut seen = vec![None; rvas.len()];
        loop {
            for (&rva, seen) in rvas.iter().zip(&mut seen) {
                // SAFETY: four bytes inside the mapped image, checked above.
                let value = unsafe { ((base + rva) as *const u32).read_volatile() };
                if *seen != Some(value) {
                    eprintln!("VIctory: title+{rva:#x} = {value:#x}");
                    *seen = Some(value);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

/// Debugging aid: `VICTORY_TIMER_LOG=1` logs the title's timers once a
/// second (`victory_loader::frame_rate`): its frame time and limiter flag,
/// and each timer's two times, step in seconds and in milliseconds. Whether
/// game time keeps to the wall clock at any frame rate is read from these.
#[cfg(all(windows, feature = "diagnostics"))]
fn timers(base: usize, size: usize) {
    use victory_loader::frame_rate::{FRAME_US, LIMITER_ON, TIMERS};
    if std::env::var("VICTORY_TIMER_LOG").ok().as_deref() != Some("1") {
        return;
    }
    if TIMERS.iter().chain([&FRAME_US, &LIMITER_ON]).any(|&rva| rva + 0x14 > size) {
        return;
    }
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let u32_at = |rva: usize| {
            // SAFETY: inside the mapped image (checked above), title data.
            unsafe { ((base + rva) as *const u32).read_volatile() }
        };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let timers: Vec<String> = TIMERS
                .iter()
                .map(|&t| {
                    let step = f32::from_bits(u32_at(t + 0xc));
                    format!("{} {} {step:.4} {}", u32_at(t), u32_at(t + 4), u32_at(t + 0x10))
                })
                .collect();
            eprintln!(
                "VIctory: the title's timers at {} ms: frame_us {} limiter {} frames {}; timers (time ms, frames, step s, step ms): {}",
                start.elapsed().as_millis(),
                u32_at(FRAME_US),
                u32_at(LIMITER_ON) & 0xff,
                victory_hle::frames_begun(),
                timers.join(" | ")
            );
        }
    });
}

victory_core::launch_var!("VICTORY_TITLE_WATCHDOG", "0", "The title's 30 s heartbeat watchdog is left running (1); as it is, it is told to quit so a long stall is not ended as a crash");

/// The title's watchdog thread ends the process when the title's heartbeat has not changed for 30
/// one-second ticks: it writes `0x4D8BD421` to address 0 (`+0x23cf683`, an access violation
/// that reads as a crash). Here a stall that recovers (a long cold shader build or stream-in)
/// is not a hang. Bit 0 of the byte at `+0x71b6340` is the watchdog's quit flag: set, its thread
/// leaves before it counts (found in trustno1-coder/VIctory-NVIDIA#1428). Set here only for the
/// image this was read from: the trap must be where it was found. Set again every half second,
/// as the title may clear it while it starts. `VICTORY_TITLE_WATCHDOG=1`: left alone.
#[cfg(windows)]
fn quiet_title_watchdog(base: usize, size: usize) {
    const TRAP: usize = 0x23cf683;
    const TRAP_BYTES: [u8; 11] = [0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d];
    const QUIT: usize = 0x71b6340;
    if std::env::var_os("VICTORY_TITLE_WATCHDOG").is_some_and(|v| v == "1") {
        return;
    }
    if TRAP + TRAP_BYTES.len() > size || QUIT >= size {
        return;
    }
    // SAFETY: inside the mapped image (checked above); code is readable.
    let found = unsafe { std::slice::from_raw_parts((base + TRAP) as *const u8, TRAP_BYTES.len()) };
    if found != TRAP_BYTES {
        eprintln!("VIctory: the title's watchdog was not found where it is in the image this was made for: left alone");
        return;
    }
    eprintln!(
        "VIctory: the title's 30 s watchdog is told to quit, so a long stall is not ended as a crash at +0x23cf683 \
         (VICTORY_TITLE_WATCHDOG=1: left alone)"
    );
    let flag = base + QUIT;
    let started = std::thread::Builder::new().name("victory-watchdog-off".to_owned()).spawn(move || {
        loop {
            // SAFETY: a byte of the image's writable data (the flag the watchdog reads), checked above.
            let byte = unsafe { &*(flag as *const std::sync::atomic::AtomicU8) };
            byte.fetch_or(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
    if let Err(error) = started {
        eprintln!("VIctory: the title's watchdog could not be told to quit: {error}");
    }
}

#[cfg(not(windows))]
fn quiet_title_watchdog(_: usize, _: usize) {}

/// Debugging aid: `VICTORY_POKE=<rva>:<byte>,...` (hex) writes the byte at
/// each title+rva twice a second. A title that ends itself when its main
/// loop has not ticked for a while (the title: 30 s) runs on
/// through slower frames with its tick flag poked. The address must be
/// writable title data.
#[cfg(all(windows, feature = "diagnostics"))]
fn poke(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_POKE") else {
        return;
    };
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let pokes: Vec<(usize, u8)> = list
        .split(',')
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(rva, byte)| Some((hex(rva)?, u8::try_from(hex(byte)?).ok()?)))
        .filter(|&(rva, _)| rva < size)
        .collect();
    std::thread::spawn(move || {
        loop {
            for &(rva, byte) in &pokes {
                // SAFETY: a byte inside the mapped image, checked above.
                unsafe { ((base + rva) as *mut u8).write_volatile(byte) };
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// Whether the tile-fill bound is written (upstream #3787): unless the
/// variable is `0`.
#[cfg(windows)]
fn tile_fill_stop(var: Option<&str>) -> bool {
    var.is_none_or(|v| v.trim() != "0")
}

/// DLLs the host or our runtime provide are never taken from the title.
/// The commit, branch and diagnostics feature of this build, so every log
/// names the build it came from (after flamingo 7b960f6a6).
#[cfg(windows)]
fn identity() -> String {
    let commit = Some(env!("VICTORY_BUILD_COMMIT")).filter(|c| !c.is_empty()).unwrap_or("unknown commit");
    let branch = Some(env!("VICTORY_BUILD_BRANCH")).filter(|c| !c.is_empty()).unwrap_or("unknown branch");
    let diagnostics = if cfg!(feature = "diagnostics") { ", diagnostics" } else { "" };
    format!("{commit} ({branch}){diagnostics}")
}

/// Every `VICTORY_` variable that is set, sorted, so every log names the
/// switches it ran with (after flamingo 7b960f6a6).
#[cfg(windows)]
fn switches(vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> String {
    let mut set: Vec<String> = vars
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        // Windows names are not case sensitive.
        .filter(|(k, _)| k.to_ascii_uppercase().starts_with("VICTORY_"))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    set.sort();
    if set.is_empty() { "none".into() } else { set.join(" ") }
}

#[cfg(windows)]
fn title_dll(host: &victory_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !victory_hle::registry().iter().any(|m| m.serves(dll))
}

/// The DLLs among `imported` (the main image's static imports) that must
/// come from the title's folder (`wanted`) but were not mapped from it:
/// none of their imports can be bound. Each named once, case ignored.
#[cfg(any(windows, test))]
fn absent_title_dlls(
    imported: &[&str],
    mapped: &[&str],
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut absent: Vec<String> = Vec::new();
    for &dll in imported {
        let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(dll));
        if wanted(dll) && !known(mapped) && !absent.iter().any(|a| a.eq_ignore_ascii_case(dll)) {
            absent.push(dll.to_owned());
        }
    }
    absent
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
#[cfg(windows)]
struct LateDlls {
    host: victory_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, set_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = victory_loader::load_title_dll(
                    file,
                    &self.title_dir,
                    &self.cache_dir,
                    &wanted,
                )?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                for (name, dll) in &new {
                    println!(
                        "title dll      {name} at {:#x} (loaded by the title)",
                        dll.base()
                    );
                    show(name, dll.bind_imports(&resolver, self.policy)?);
                    set_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible before their `DllMain`s run, which may load more.
                mapped.extend(new.iter().cloned());
                new
            };
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                // SAFETY: bound above, dependencies attached first.
                let attached = unsafe { dll.attach() };
                attached
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let Some((i, error)) = failed else {
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new {
                forget_image(dll.base());
                // SAFETY: detached, and no title code holds it yet.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[cfg(windows)]
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

#[cfg(windows)]
impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = (Some(me), owner.1 + 1);
        }
        let result = f();
        let mut owner = lock();
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.free.notify_one();
        }
        result
    }
}

#[cfg(test)]
mod absent_tests {
    use super::absent_title_dlls;

    #[test]
    fn title_dlls_missing_from_the_folder_are_named_once() {
        // The host provides kernel32, our runtime d3d12_xs; the rest are the
        // title's own (#930: the four DLLs beside the executable missing).
        let wanted = |dll: &str| {
            !["KERNEL32.dll", "d3d12_xs.dll"]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(dll))
        };
        let imported = [
            "KERNEL32.dll",
            "d3d12_xs.dll",
            "XboxBvhBuilder.dll",
            "MSVCP140.dll",
            "Bink2Scarlett.dll",
            "xboxbvhbuilder.dll",
        ];
        let mapped = ["msvcp140.dll"];
        assert_eq!(
            absent_title_dlls(&imported, &mapped, &wanted),
            ["XboxBvhBuilder.dll", "Bink2Scarlett.dll"]
        );
    }

    #[test]
    fn a_complete_package_has_nothing_absent() {
        let wanted = |dll: &str| dll.starts_with("Title");
        assert!(absent_title_dlls(&["Title.dll", "Host.dll"], &["TITLE.DLL"], &wanted).is_empty());
        assert!(absent_title_dlls(&[], &[], &wanted).is_empty());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::{Arc, Mutex};

    #[test]
    fn tile_fill_stop_is_on_unless_zero() {
        assert!(super::tile_fill_stop(None));
        assert!(super::tile_fill_stop(Some("1")));
        assert!(!super::tile_fill_stop(Some("0")));
        assert!(!super::tile_fill_stop(Some(" 0 ")));
    }

    #[test]
    fn switches_are_ours_and_sorted() {
        let vars = [("VICTORY_RELAY", "1"), ("PATH", "x"), ("victory_osd", "0"), ("VICTORY_AMBIENT", "0.6")]
            .map(|(k, v)| (k.into(), v.into()));
        assert_eq!(super::switches(vars.into_iter()), "VICTORY_AMBIENT=0.6 VICTORY_RELAY=1 victory_osd=0");
        assert_eq!(super::switches(std::iter::empty()), "none");
        assert!(!super::identity().is_empty());
    }

    #[test]
    fn loader_lock_is_reentrant_and_exclusive() {
        let lock = Arc::new(super::LoaderLock::default());
        assert_eq!(lock.hold(|| lock.hold(|| 7)), 7);
        let order = Arc::new(Mutex::new(Vec::new()));
        let other = lock.hold(|| {
            let (theirs, their_order) = (lock.clone(), order.clone());
            let other = std::thread::spawn(move || {
                theirs.hold(|| their_order.lock().unwrap().push(2));
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            order.lock().unwrap().push(1);
            other
        });
        other.join().unwrap();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    /// Without DLSS the title's own FidelityFX upscales: never on Series X
    /// (frame generation alone), and on Series S only from 1280x720.
    #[test]
    fn the_titles_own_upscaler_gets_only_sizes_it_takes() {
        use super::upscaler_mode;
        use victory_hle::streamline::Mode;
        for mode in [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance] {
            // Nothing needs the path: it is not patched in.
            for (dlss, series_s) in [(false, false), (true, false), (false, true), (true, true)] {
                assert_eq!(upscaler_mode(false, dlss, series_s, mode), (None, None));
            }
            // DLSS takes the upscalings: the scale asked, but no full-size scene.
            for series_s in [false, true] {
                let (with, why) = upscaler_mode(true, true, series_s, mode);
                assert_eq!(with, Some(if mode == Mode::Dlaa { Mode::Quality } else { mode }));
                assert_eq!(why.is_some(), mode == Mode::Dlaa);
            }
            // Series X without DLSS: left out, and said why.
            let (x, why) = upscaler_mode(true, false, false, mode);
            assert_eq!(x, None);
            assert!(why.is_some_and(|w| w.contains("Series X")), "{why:?}");
            // Series S without DLSS: the title's own scene.
            let (s, why) = upscaler_mode(true, false, true, mode);
            assert_eq!(s.map(|m| m.render_size([1920, 1080])), Some([1280, 720]));
            assert_eq!(why.is_some(), mode != Mode::Quality, "{mode:?}");
            // Only DLAA asks for a larger scene than that.
            assert_eq!(why.is_some_and(|w| w.contains("no larger scene")), mode == Mode::Dlaa, "{mode:?}");
        }
    }

    /// Streamline is started with the mode that runs, wherever one does.
    #[test]
    fn streamline_is_started_with_the_mode_that_runs() {
        use super::{launch_mode, upscaler_mode};
        use victory_hle::streamline::Mode;
        for mode in [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance] {
            for (dlss, series_s) in [(true, false), (true, true), (false, true)] {
                assert_eq!(Some(launch_mode(dlss, series_s, mode)), upscaler_mode(true, dlss, series_s, mode).0);
            }
            // Frame generation alone on Series X: the path is left out.
            assert_eq!(launch_mode(false, false, mode), mode);
        }
    }

    /// The scale is claimed only for a patched renderer.
    #[test]
    fn the_status_says_whether_the_renderer_was_patched() {
        use super::scene_status;
        use victory_hle::streamline::Mode;
        for series_s in [false, true] {
            assert!(scene_status(true, series_s, Some(Mode::Quality)).contains("scene at the quality scale"));
            assert!(scene_status(true, series_s, None).contains("not patched"));
            assert_eq!(scene_status(false, series_s, None), "");
        }
        assert!(scene_status(true, false, None).contains("idle"));
        assert!(!scene_status(true, true, None).contains("idle"));
    }

    #[test]
    fn cpu_feature_check_matches_host() {
        let skip = std::env::var(super::SKIP_CPU_CHECK_ENV).ok();
        #[cfg(target_arch = "x86_64")]
        let expected_ok =
            std::arch::is_x86_feature_detected!("avx2") || skip.as_deref() == Some("1");
        #[cfg(not(target_arch = "x86_64"))]
        let expected_ok = true;
        assert_eq!(super::check_cpu_features().is_ok(), expected_ok);
    }
}

#[cfg(test)]
mod cpu_check_tests {
    use super::{SKIP_CPU_CHECK_ENV, check_cpu_features_with};

    #[test]
    fn avx2_present_passes() {
        assert!(check_cpu_features_with(true, None).is_ok());
        assert!(check_cpu_features_with(true, Some("0")).is_ok());
        assert!(check_cpu_features_with(true, Some("1")).is_ok());
    }

    #[test]
    fn avx2_missing_fails_with_clear_error() {
        for skip in [None, Some(""), Some("0"), Some("true")] {
            let err = check_cpu_features_with(false, skip).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("AVX2"), "unexpected error: {msg}");
            assert!(msg.contains("Xbox Series"), "unexpected error: {msg}");
            assert!(msg.contains(SKIP_CPU_CHECK_ENV), "unexpected error: {msg}");
        }
    }

    #[test]
    fn skip_env_var_bypasses_missing_avx2() {
        assert!(check_cpu_features_with(false, Some("1")).is_ok());
    }
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: Unimplemented, _: bool, _: bool, _: Console) -> Result<()> {
    anyhow::bail!("running titles requires Windows")
}

//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

/// This program's path, lowercased: the driver keeps what it makes by it.
fn program() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// What a warm's marks (`warm-done.txt` or `warm-bad.txt`) are keyed by:
/// `base` (`known::made_for` for content-addressed done marks;
/// `known::fingerprint` for translator-keyed quarantine), this program's path
/// and the card, as 16 hex digits.
fn mark_fingerprint(base: &str, program: &str, card: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(base.as_bytes());
    h.update(b"\0");
    h.update(program.as_bytes());
    h.update(b"\0");
    h.update(card.as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// What the pipelines made here are quarantined against (`known::fingerprint`'s
/// translator and driver, this program's path and the card), as 16 hex digits,
/// and the card's name.
fn fingerprint() -> (String, String) {
    let card = known::card_name();
    (mark_fingerprint(&known::fingerprint(), &program(), &card), card)
}

/// The names `warm-done.txt` (`text`) marks done under `marks`: lines
/// `<marks> <name>`. Lines of builds that marked by the title's key under a
/// fingerprint holding the translator are under other fingerprints.
fn done_names<'a>(text: &'a str, marks: &str) -> HashSet<&'a str> {
    text.lines().filter_map(|line| line.split_once(' ').filter(|(of, _)| *of == marks).map(|(_, name)| name)).collect()
}

/// The pipelines of `candidates` (numbers in the file) to make: those whose
/// name (`names`, parallel to `candidates`) is not in `done` (unless
/// `again`), each name once, and those with no name (made as before: one
/// that has no host pipeline is not marked, so a warm with other switches
/// still makes it). Also how many were done already and how many shared a
/// name with an earlier one.
fn to_make(candidates: &[usize], names: &[Option<String>], done: &HashSet<&str>, again: bool) -> (Vec<usize>, usize, usize) {
    let (mut seen, mut all, mut reused, mut twins) = (HashSet::new(), Vec::new(), 0, 0);
    for (&n, name) in candidates.iter().zip(names) {
        match name {
            Some(name) if !again && done.contains(name.as_str()) => reused += 1,
            Some(name) if !seen.insert(name.as_str()) => twins += 1,
            _ => all.push(n),
        }
    }
    (all, reused, twins)
}

pub fn run(jobs: Option<usize>, limit: Option<usize>, again: bool, used: bool, these: Option<String>) -> Result<()> {
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    // A library filled before its static samplers were marked (or with
    // another order) is let go here, once, not in a play launch.
    #[cfg(windows)]
    if known::let_go_unfit_library(&dir) {
        println!("host pipeline library let go once: it did not fit the static sampler list (made again from the driver's cache)");
    }
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    // The quarantine (`warm-bad.txt`) follows the translator and its settings, as before.
    let (fingerprint, card) = fingerprint();
    // The done marks are by name (`known::names`): what is in a pipeline, so
    // a change of the translator or of its settings makes again only the
    // pipelines whose translated code or root signature it changed. Old
    // marks (by title key) are under other fingerprints and count for nothing.
    let marks = mark_fingerprint(&known::made_for(&dir), &program(), &card);
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let (keys, offsets): (Vec<String>, Vec<u64>) = known::keys_and_offsets(&dir).into_iter().unzip();
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let done = done_names(&listed, &marks);
    let bad = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad = recorded_keys(&bad, &fingerprint);
    let early = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<&str> = early.lines().collect();
    // Those earlier runs drew with first, the others in no order (by key).
    let mut candidates: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            !bad.contains(key) && (!used || early.contains(key))
        })
        .collect();
    candidates.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = jobs.unwrap_or(cores * 2 / 3).max(1);
    let naming = Instant::now();
    let names = known::names(&dir, &candidates, jobs);
    let unnamed = names.iter().filter(|n| n.is_none()).count();
    let (mut all, reused, twins) = to_make(&candidates, &names, &done, again);
    all.truncate(limit.unwrap_or(usize::MAX));
    let names: std::collections::HashMap<usize, String> =
        candidates.iter().copied().zip(names).filter_map(|(n, name)| Some((n, name?))).collect();
    println!(
        "{} pipelines known, {} to warm, named in {:.1} s ({unnamed} have no host pipeline here); \
         {reused} made before by what is in them ({marks}, on {card}), {twins} the same as another, {} bad; {} to make, {jobs} processes",
        keys.len(),
        candidates.len(),
        naming.elapsed().as_secs_f64(),
        bad.len(),
        all.len()
    );
    let chunks: Vec<&[usize]> = all.chunks(AT_ONCE).collect();
    let next = AtomicUsize::new(0);
    let failure = Mutex::new(None);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&done_file)?);
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(dir.join("slow-pipelines.txt"))?);
    let bad_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&bad_file)?);
    std::thread::scope(|s| {
        for _ in 0..jobs.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if lock(&failure).is_some() {
                        return;
                    }
                    let mut rest = chunk;
                    while !rest.is_empty() {
                        let result = child(rest, &keys, &offsets, |n, ms, there| {
                            if ms >= SLOW_MS {
                                let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                            }
                            let mut state = lock(&state);
                            state.0.push(ms);
                            state.1 += usize::from(!there);
                            let count = state.0.len();
                            if count % 1000 == 0 {
                                println!("{count} of {}, {:.0} s", all.len(), began.elapsed().as_secs_f64());
                            }
                            drop(state);
                            if there && let Some(name) = names.get(&n) {
                                let _ = writeln!(lock(&done_out), "{marks} {name}");
                            }
                        });
                        let (made, ended) = match result {
                            Ok(done) => done,
                            Err(e) => {
                                lock(&failure).get_or_insert(e);
                                return;
                            }
                        };
                        rest = &rest[made..];
                        match (ended, rest.split_first()) {
                            (Some(why), Some((&n, after))) => {
                                // The one it was at.
                                println!("pipeline {n} {}: {why}", keys[n]);
                                let _ = writeln!(lock(&bad_out), "{fingerprint} {} {why}", keys[n]);
                                lock(&state).2 += 1;
                                rest = after;
                            }
                            _ => break,
                        }
                    }
                }
            });
        }
    });
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times.get((times.len() as f64 * q) as usize).copied().unwrap_or(0.0);
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    match failure.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// `victory early-seed`: the early list of the cache in `dir` (else the
/// configured one) as a seed file (`VICTORY_EARLY_SEED`, PIPE-SPEED-1):
/// hashes only, with the slow list's times.
pub fn seed(out: &Path, dir: Option<PathBuf>) -> Result<()> {
    let dir = match dir {
        Some(dir) => dir,
        None => folder()?,
    };
    let early_file = dir.join("early-pipelines.txt");
    let early = std::fs::read_to_string(&early_file).with_context(|| format!("reading {}", early_file.display()))?;
    let slow = std::fs::read_to_string(dir.join("slow-pipelines.txt")).unwrap_or_default();
    let (entries, missing) = known::seed_from(&dir, &early, &slow);
    let bytes = known::encode_seed(&entries);
    std::fs::write(out, &bytes).with_context(|| format!("writing {}", out.display()))?;
    println!(
        "{} pipelines in the seed ({} slow, {} compute, {} not in the book: key only), {} bytes: {}",
        entries.len(),
        entries.iter().filter(|e| e.slow_ms > 0).count(),
        entries.iter().filter(|e| !e.graphics).count(),
        missing,
        bytes.len(),
        out.display()
    );
    Ok(())
}

/// Collects keys recorded with the current translator settings and driver.
/// Workers retry failures from an older fingerprint or an unversioned log.
fn recorded_keys<'a>(records: &'a str, fingerprint: &str) -> HashSet<&'a str> {
    records
        .lines()
        .filter_map(|line| {
            let (of, rest) = line.split_once(' ')?;
            if of != fingerprint {
                return None;
            }
            rest.split_ascii_whitespace().next()
        })
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Progress {
    made: usize,
    active: bool,
}

impl Progress {
    fn record(&mut self, these: &[usize], line: &str) -> Result<Option<(usize, f64, bool)>> {
        let mut words = line.split_ascii_whitespace();
        let kind = match words.next() {
            Some(kind @ ("at" | "made")) => kind,
            _ => return Ok(None),
        };
        let n: usize = words.next().context("missing warm worker index")?.parse()?;
        anyhow::ensure!(
            these.get(self.made) == Some(&n),
            "unexpected warm worker index {n}"
        );
        if kind == "at" {
            anyhow::ensure!(
                !self.active && words.next().is_none(),
                "invalid warm worker start for {n}"
            );
            self.active = true;
            return Ok(None);
        }
        let ms: f64 = words
            .next()
            .context("missing warm worker duration")?
            .parse()?;
        let there = match words.next() {
            Some("0") => false,
            Some("1") => true,
            _ => anyhow::bail!("invalid warm worker result for {n}"),
        };
        anyhow::ensure!(
            self.active && ms.is_finite() && ms >= 0.0 && words.next().is_none(),
            "invalid warm worker completion for {n}"
        );
        self.active = false;
        self.made += 1;
        Ok(Some((n, ms, there)))
    }

    fn finish(self, count: usize, failure: Option<String>) -> Result<(usize, Option<String>)> {
        if let Some(reason) = failure {
            if self.active {
                // A failed worker identified exactly which pipeline it was making.
                return Ok((self.made, Some(reason)));
            }
            anyhow::bail!(
                "warm worker ended between pipelines after {} of {count}: {reason}",
                self.made
            );
        }
        anyhow::ensure!(
            self.made == count,
            "warm worker exited successfully after reporting {} of {count} pipelines",
            self.made
        );
        Ok((self.made, None))
    }
}

/// Has a process make `these`; how many it made, and how it ended if not well.
///
/// Each pipeline goes to the worker as `number:offset:key` (Vice-Tay #215),
/// so that it reads only those recipes from the book; with
/// `VICTORY_WARM_OFFSETS=0` as its number alone, and the worker reads the
/// whole book, as before.
fn child(
    these: &[usize],
    keys: &[String],
    offsets: &[u64],
    mut each: impl FnMut(usize, f64, bool),
) -> Result<(usize, Option<String>)> {
    let by_offset = std::env::var_os("VICTORY_WARM_OFFSETS").is_none_or(|v| v != "0");
    let list: Vec<String> = these
        .iter()
        .map(|&n| if by_offset { format!("{n}:{}:{}", offsets[n], keys[n]) } else { n.to_string() })
        .collect();
    let spawned = std::env::current_exe().and_then(|exe| {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x40;
        Command::new(exe)
            .args(["warm", "--these", &list.join(",")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(IDLE_PRIORITY_CLASS)
            .spawn()
    });
    let mut process = spawned.context("starting the pipeline warm worker")?;
    let Some(out) = process.stdout.take() else {
        let _ = process.kill();
        let _ = process.wait();
        anyhow::bail!("warm worker has no output pipe");
    };
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut progress = Progress::default();
    let read = std::thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        let read = (|| -> Result<()> {
            for line in BufReader::new(out).lines() {
                let line = line.context("reading warm worker output")?;
                *lock(&heard) = Instant::now();
                if let Some((n, ms, there)) = progress.record(these, &line)? {
                    each(n, ms, there);
                }
            }
            Ok(())
        })();
        if read.is_err() {
            let _ = lock(&process).kill();
        }
        over.store(true, Ordering::Relaxed);
        read
    });
    let status = lock(&process)
        .wait()
        .context("waiting for the pipeline warm worker")?;
    read?;
    if status.success() {
        return progress.finish(these.len(), None);
    }
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else {
        status.to_string()
    };
    progress.finish(these.len(), Some(why))
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    // `number:offset:key` each (see `child`), or numbers alone.
    let selected = these.contains(':');
    let recipes = if selected {
        these
            .split(',')
            .map(|request| {
                let (index, details) = request.split_once(':').context("missing recipe offset in --these")?;
                let (offset, key) = details.split_once(':').context("missing recipe key in --these")?;
                Ok(known::WarmRecipe { index: index.parse().context("--these")?, offset: offset.parse().context("--these")?, key })
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let these: Vec<usize> = if selected {
        Vec::new()
    } else {
        these.split(',').map(|n| n.parse().context("--these")).collect::<Result<_>>()?
    };
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    let mut out = std::io::stdout();
    let tell = |n: usize, came: Option<(f64, bool)>| {
        let mut out = std::io::stdout();
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    };
    if selected {
        known::make_selected(dir, &recipes, tell).context("reading the selected pipeline recipes")?;
    } else {
        known::make(dir, &these, tell);
    }
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_results_follow_the_translator_and_driver() {
        let records = "current crashed exit code: 101\n\
                       current finished\n\
                       previous slow timed out\n\
                       legacy-key exit code: 101\n\
                       current\n";
        assert_eq!(recorded_keys(records, "current"), HashSet::from(["crashed", "finished"]));
        assert_eq!(recorded_keys(records, "previous"), HashSet::from(["slow"]));
        assert!(recorded_keys(records, "new").is_empty());
    }

    #[test]
    fn only_a_failed_worker_with_a_current_pipeline_marks_it_bad() {
        let chunk = [9, 2, 7];
        let mut p = Progress::default();
        p.record(&chunk, "at 9").unwrap();
        assert_eq!(
            p.record(&chunk, "made 9 3.00 0").unwrap(),
            Some((9, 3.0, false))
        );
        assert!(p.finish(3, Some("exit 101".into())).is_err());

        let mut p = Progress::default();
        p.record(&chunk, "at 9").unwrap();
        p.record(&chunk, "made 9 1.00 1").unwrap();
        p.record(&chunk, "at 2").unwrap();
        assert_eq!(
            p.finish(3, Some("exit 101".into())).unwrap(),
            (1, Some("exit 101".into()))
        );
    }

    #[test]
    fn incomplete_or_out_of_order_results_leave_the_rest_retryable() {
        let chunk = [7, 3];
        assert!(Progress::default().finish(2, None).is_err());
        assert!(
            Progress::default()
                .finish(2, Some("exit 1".into()))
                .is_err()
        );
        let mut p = Progress::default();
        assert!(p.record(&chunk, "made 7 0.1 1").is_err());
        assert!(p.record(&chunk, "at 3").is_err());
        assert!(p.record(&chunk, "diagnostic output").unwrap().is_none());
        p.record(&chunk, "at 7").unwrap();
        assert!(p.record(&chunk, "made 3 0.0 0").is_err());
        assert!(p.record(&chunk, "made 7 0.0 ?").is_err());
        assert!(p.finish(2, None).is_err());
        let mut p = Progress::default();
        for n in chunk {
            p.record(&chunk, &format!("at {n}")).unwrap();
            p.record(&chunk, &format!("made {n} 0.00 0")).unwrap();
        }
        assert_eq!(p.finish(2, None).unwrap(), (2, None));
    }

    /// Done marks are read by name under this warm's fingerprint only: those of
    /// builds that marked title keys under a fingerprint holding the
    /// translator, and those of another driver, program or card, do not count.
    #[test]
    fn done_marks_are_read_by_name_under_their_fingerprint() {
        let name_a = "a".repeat(32);
        let name_b = "b".repeat(32);
        let text = format!("1111111111111111 {name_a}\n2222222222222222 {name_b}\n\nfffffffffffffff {name_b}\n");
        assert_eq!(done_names(&text, "1111111111111111"), HashSet::from([name_a.as_str()]));
        assert!(done_names(&text, "3333333333333333").is_empty());
    }

    fn name(c: char) -> Option<String> {
        Some(c.to_string().repeat(32))
    }

    /// A pipeline whose name (what is in it) was made before is not made again;
    /// one whose translated code changed has another name and is made; the
    /// same name twice is made once; one with no name is made, as before.
    #[test]
    fn only_pipelines_whose_contents_changed_are_made_again() {
        let made_before = name('a').unwrap();
        let done = HashSet::from([made_before.as_str()]);
        // 10: unchanged; 11: its code changed (a new name); 12: the same as 11;
        // 13: no host pipeline here; 14: unchanged as 10.
        let candidates = [10, 11, 12, 13, 14];
        let names = [name('a'), name('c'), name('c'), None, name('a')];
        let (all, reused, twins) = to_make(&candidates, &names, &done, false);
        assert_eq!((all, reused, twins), (vec![11, 13], 2, 1));
        // `--again`: every name once, done or not.
        let (all, reused, twins) = to_make(&candidates, &names, &done, true);
        assert_eq!((all, reused, twins), (vec![10, 11, 13], 0, 2));
        // Nothing marked (another driver, program or card): all made, each name once.
        let (all, ..) = to_make(&candidates, &names, &HashSet::new(), false);
        assert_eq!(all, vec![10, 11, 13]);
    }

    /// The marks' fingerprint holds no translator: `known::made_for` hashes the
    /// driver and the samplers' order only, and the mark adds the program and
    /// the card. Two settings of the translator give one fingerprint, so their
    /// pipelines with the same contents share their marks.
    #[test]
    fn marks_by_name_follow_program_card_and_driver_only() {
        let a = mark_fingerprint("driver+samplers", "p", "card");
        assert_eq!(a, mark_fingerprint("driver+samplers", "p", "card"));
        assert_ne!(a, mark_fingerprint("driver2+samplers", "p", "card"));
        assert_ne!(a, mark_fingerprint("driver+samplers", "p2", "card"));
        assert_ne!(a, mark_fingerprint("driver+samplers", "p", "card2"));
    }
}

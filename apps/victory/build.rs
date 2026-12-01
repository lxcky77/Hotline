//! The commit and branch a build was made from, for its log
//! (`VICTORY_BUILD_COMMIT`, `VICTORY_BUILD_BRANCH`). Empty when git or the
//! repository is missing. After flamingo 7b960f6a6.

use std::process::Command;

include!("../../crates/victory-gpu/build_label.rs");

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// victory.exe exports `D3D12SDKVersion` and `D3D12SDKPath`
/// (src/d3d12_runtime.rs): Windows reads them from the program to load
/// Microsoft's newer Direct3D 12 runtime from `D3D12\` beside it. A program
/// exports nothing by itself, so the linker is told to. Windows reads the
/// version when `d3d12.dll` is loaded; imported the usual way that is before
/// `main`, which sets it, so its load waits for the first call
/// (`/DELAYLOAD`). After trustno1-coder/VIctory-NVIDIA 0f0ada190 and
/// gurvancampion/VIctory-NVIDIA 7ef182e7d.
fn d3d12_exports() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    } else {
        // A GNU linker takes the names from a module definition file (no
        // delay-loading there: d3d12.dll reads the first value, 4, which
        // keeps Windows' own runtime).
        let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
        let def = std::path::Path::new(&out).join("victory-exports.def");
        std::fs::write(&def, "EXPORTS\nD3D12SDKVersion DATA\nD3D12SDKPath DATA\n").expect("the .def is written into OUT_DIR");
        println!("cargo:rustc-link-arg-bins={}", def.display());
    }
}

fn main() {
    d3d12_exports();
    // shortcut: says nothing of uncommitted changes, since the script reruns
    // only when HEAD or a branch moves.
    // `VICTORY_BUILD_LABEL` replaces the commit and the branch name (a public
    // build sets it: the exe then holds neither); unset, both as before.
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_LABEL");
    let label = std::env::var("VICTORY_BUILD_LABEL").ok();
    let commit = pick_label(label.as_deref(), &git(&["rev-parse", "--short=9", "HEAD"]).unwrap_or_default());
    let branch = pick_label(label.as_deref(), &git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default());
    println!("cargo:rustc-env=VICTORY_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=VICTORY_BUILD_BRANCH={branch}");
    // A worktree keeps HEAD in its own git directory and the branches in the
    // shared one.
    let dirs = git(&["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"]).unwrap_or_default();
    for dir in dirs.lines() {
        for name in ["HEAD", "refs/heads", "packed-refs"] {
            let path = std::path::Path::new(dir).join(name);
            // A path that is not there would rerun the script on every build.
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

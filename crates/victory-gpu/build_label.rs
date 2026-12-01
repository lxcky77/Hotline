// Shared by the build scripts (`include!`) and, for the test, by the menu's
// frame module: which text a build names itself with.

/// `VICTORY_BUILD_LABEL` (when set and not empty at build time) replaces what
/// git says (the branch for the log, the commit for the menu's build number):
/// a public build sets it so that no branch name is in the exe. Unset: `git`.
#[allow(dead_code)]
pub(crate) fn pick_label(label: Option<&str>, git: &str) -> String {
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) => l.to_owned(),
        None => git.to_owned(),
    }
}

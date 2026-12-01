//! Declaring a launch variable: [`launch_var!`](crate::launch_var).
//!
//! A `VICTORY_*` variable that is read once at launch (not a live switch:
//! those are `victory-gpu`'s `crate::perf::Live` and `crate::switches::Custom`)
//! is declared where it is read, with its default and one line on what it
//! does:
//!
//! ```
//! victory_core::launch_var!("VICTORY_EXAMPLE", "0", "What it does, in one line");
//! ```
//!
//! The declaration runs nothing and changes nothing the code reads (the
//! code still reads its variable as before). `victory-gpu`'s build script
//! reads declarations out of the sources (`victory-gpu/src/switches/scan.rs`)
//! into the switch index, the control port's `list_registry` and
//! `docs/switches.md`; a test there fails when a `VICTORY_*` name is read
//! with no declaration and is not on `docs/switches-unregistered.txt`.

/// Checks a declaration while the crate compiles: the name is a whole
/// `VICTORY_*` name (capitals, digits, `_`). Nothing is kept.
pub const fn declared(var: &str, _default: &str, _what: &str) {
    let b = var.as_bytes();
    let prefix = b"VICTORY_";
    assert!(b.len() > prefix.len(), "a launch variable is VICTORY_ and a name");
    let mut i = 0;
    while i < b.len() {
        if i < prefix.len() {
            assert!(b[i] == prefix[i], "a launch variable starts with VICTORY_");
        } else {
            assert!(b[i].is_ascii_uppercase() || b[i].is_ascii_digit() || b[i] == b'_', "a launch variable is capitals, digits and _");
        }
        i += 1;
    }
}

/// Declares a launch variable where it is read: `launch_var!("VICTORY_X",
/// "default", "what it does")`. The default is the value in effect with the
/// variable unset, as text (empty: none, see the help). See
/// [`switches`](crate::switches).
#[macro_export]
macro_rules! launch_var {
    ($var:literal, $default:literal, $what:literal $(,)?) => {
        const _: () = $crate::switches::declared($var, $default, $what);
    };
}

#[cfg(test)]
mod tests {
    crate::launch_var!("VICTORY_EXAMPLE_ONLY", "", "A declaration compiles to nothing");

    #[test]
    fn a_declaration_is_checked_at_compile_time() {
        // (A bad name fails the build: `const _: () = declared("PATH", ..)`.)
        super::declared("VICTORY_X1_Y", "1", "ok");
    }
}

//! The seed of the tests that draw random cases, read here and nowhere else.
//!
//! A test that draws from it says so in its name, which is how the gate finds it (scripts/check.sh `named_tests`):
//! - `seeded_…`: the gate runs it with more seeds, and the nightly with new ones.
//! - `pinned_…`: the gate keeps it at its own seeds, as a new one can show a rare old fault, which would stop an
//!   unrelated landing; a seed given by hand varies it.
//!
//! [`seed`] refuses every other test at its first run: without the name, no run would ever give it another seed.
//!
//! A test that demands something of what it drew (so many cases of a kind) draws more while it lacks them, up to some
//! times its planned count, and fails if they are still missing: else a new seed fails it by chance alone.

#![forbid(unsafe_code)]

const VARIABLE: &str = "NRESE_FUZZ_SEED";

/// `NRESE_FUZZ_SEED`, if it is set. Panics unless the calling test's name starts with `seeded_` or `pinned_`; asked
/// in the test's own thread, as another thread doesn't know its test.
pub fn seed() -> Option<u64> {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a thread without a name");
    let name = test.rsplit("::").next().unwrap_or(test);
    assert!(
        name.starts_with("seeded_") || name.starts_with("pinned_"),
        "{test} draws from {VARIABLE}: name the test seeded_… (or pinned_…, crates/nrese-seed), \
         and ask in its own thread"
    );
    given().map(|seed| {
        seed.trim()
            .parse()
            .unwrap_or_else(|_| panic!("{VARIABLE} is no number: {seed:?}"))
    })
}

/// A test's own `base` seed, varied by the given one; without it, the same cases on every run.
pub fn varied(base: u64) -> u64 {
    base ^ seed().unwrap_or(0).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Whether a seed is given: a test draws its full number of cases then. Any test may ask.
pub fn is_given() -> bool {
    given().is_some()
}

fn given() -> Option<String> {
    std::env::var(VARIABLE).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Spec: a test named for it gets the seed that is given; without one, its own base unchanged.
    #[test]
    fn seeded_a_named_test_draws_from_the_seed() {
        let given = std::env::var(VARIABLE).ok().map(|s| s.parse().unwrap());
        assert_eq!(seed(), given);
        assert_eq!(varied(7) == 7, given.unwrap_or(0) == 0);
    }

    /// Spec: a test that doesn't say so is refused, whether a seed is given or not.
    #[test]
    #[should_panic(expected = "a_test_without_the_name_is_refused draws from NRESE_FUZZ_SEED")]
    fn a_test_without_the_name_is_refused() {
        varied(7);
    }

    /// Spec: no other source reads the variable, which would be a random test the gate doesn't know.
    #[test]
    fn checkout_no_other_source_reads_the_variable() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let (mut open, mut sources, mut readers) = (vec![crates.to_path_buf()], 0, Vec::new());
        while let Some(directory) = open.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    open.push(path);
                } else if path.extension().is_some_and(|end| end == "rs") {
                    sources += 1;
                    let text = std::fs::read_to_string(&path).unwrap();
                    if text.contains(&format!("\"{VARIABLE}\"")) {
                        readers.push(path);
                    }
                }
            }
        }
        assert!(sources > 100, "only {sources} sources under {crates:?}");
        assert_eq!(readers, [crates.join("nrese-seed/src/lib.rs")]);
    }
}

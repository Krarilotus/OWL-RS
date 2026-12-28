//! The seed of the tests that draw random cases, read here and nowhere else.
//!
//! A test that draws from the seed says so in its name: `seeded_…`. The gate runs the tests of that name over many
//! seeds (scripts/check.sh), so one without the name would never see another seed: [`seed`] refuses it at its first run.

const VARIABLE: &str = "NRESE_FUZZ_SEED";

/// `NRESE_FUZZ_SEED`, if it is set. Panics unless the calling test's name starts with `seeded_`; asked in the test's own
/// thread, as another thread doesn't know its test.
pub fn seed() -> Option<u64> {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a thread without a name");
    assert!(
        test.rsplit("::")
            .next()
            .is_some_and(|name| name.starts_with("seeded_")),
        "{test} draws from {VARIABLE}: name the test seeded_…, and ask in its own thread"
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

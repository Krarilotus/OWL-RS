//! Instructions of a question alone, as callgrind counts them (count.sh starts it so that it collects in `measured` only).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const DUMP: u64 = 0;
const START: u64 = 4;
const STOP: u64 = 5;

pub struct Counter {
    /// Callgrind's output file; its dumps are this name with a number.
    out: PathBuf,
    dumps: AtomicUsize,
}

impl Counter {
    pub fn new(out: String) -> Self {
        Self {
            out: out.into(),
            dumps: AtomicUsize::new(0),
        }
    }

    /// Instructions of one round of `work`, after as many rounds that aren't counted.
    pub fn count(&self, rounds: u64, work: &(dyn Fn() + Sync)) -> Result<u64, String> {
        request(START);
        measured(rounds, work);
        let before = self.dump();
        measured(rounds, work);
        let counted = self.dump();
        request(STOP);
        match (before, counted?) {
            (Ok(_), counted) if counted > 0 => Ok(counted / rounds),
            _ => Err("count: callgrind collected nothing".to_owned()),
        }
    }

    /// What was collected since the last dump.
    fn dump(&self) -> Result<u64, String> {
        request(DUMP);
        let at = self.dumps.fetch_add(1, Ordering::Relaxed) + 1;
        let file = PathBuf::from(format!("{}.{at}", self.out.display()));
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("count: {}: {e}", file.display()))?;
        std::fs::remove_file(&file).map_err(|e| format!("count: {}: {e}", file.display()))?;
        let total = text.lines().rev().find_map(|line| {
            line.strip_prefix("totals: ")
                .or(line.strip_prefix("summary: "))
        });
        total
            .and_then(|n| n.trim().parse().ok())
            .ok_or_else(|| format!("count: no total in {}", file.display()))
    }
}

#[inline(never)]
fn measured(rounds: u64, work: &(dyn Fn() + Sync)) {
    for _ in 0..rounds {
        work();
    }
    // Read after the calls: no other function is the same, and the last call is no jump.
    std::hint::black_box(0x6d65_6173_7572_6564u64);
}

/// A request to callgrind; nothing without it.
#[cfg(target_arch = "x86_64")]
fn request(what: u64) {
    let request = [0x4354_0000 + what, 0, 0, 0, 0, 0];
    // SAFETY: valgrind's client request: rotations of rdi by 128 bits in all and an exchange of rbx with itself, which change
    // nothing; valgrind reads the six words behind rax and answers in rdx.
    unsafe {
        std::arch::asm!("rol rdi, 3", "rol rdi, 13", "rol rdi, 61", "rol rdi, 51", "xchg rbx, rbx",
            inout("rdx") 0u64 => _, in("rax") request.as_ptr());
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn request(_: u64) {}

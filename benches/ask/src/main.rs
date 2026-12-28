//! Answers the questions of a file, a line for each (README.md):
//!
//!     ask QUESTIONS.jsonl [--threads N] > ANSWERS.jsonl
//!
//! `--counts FILE` is count.sh's: callgrind's output file, on one thread.

mod answer;
mod callgrind;
mod engine;
mod question;
mod service;
mod store;

use std::collections::{BTreeMap, HashMap};
use std::io::{BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use answer::Level;
use callgrind::Counter;
use question::Question;
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Data that several questions name alike: loaded by the first that comes to it, freed with the last.
type Shared = Arc<OnceLock<Result<Box<dyn Level>, String>>>;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (mut file, mut threads, mut counter) = (None, 4, None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--threads" => threads = args.next().ok_or("--threads N")?.parse::<usize>()?.max(1),
            "--counts" => counter = Some(Counter::new(args.next().ok_or("--counts FILE")?)),
            _ => file = Some(PathBuf::from(arg)),
        }
    }
    let file = file.ok_or("ask QUESTIONS.jsonl [--threads N]")?;
    if counter.is_some() {
        threads = 1;
    }
    let mut loaded: HashMap<_, Shared> = HashMap::new();
    let mut questions = Vec::new();
    for (at, line) in std::fs::read_to_string(&file)?.lines().enumerate() {
        let (id, asked) = question::read(at + 1, line);
        let asked = asked.map(|q| {
            let alike = (q.data.clone(), q.then.clone(), q.level, q.mode);
            (loaded.entry(alike).or_default().clone(), q)
        });
        questions.push((id, asked));
    }
    drop(loaded);
    let beside = file.parent().unwrap_or(Path::new(""));

    let waiting = Mutex::new(questions.into_iter().enumerate());
    let next = || waiting.lock().unwrap().next();
    let (send, received) = mpsc::channel();
    let mut out = BufWriter::new(std::io::stdout().lock());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let (send, next, counter) = (send.clone(), &next, counter.as_ref());
            scope.spawn(move || {
                // Each question on one thread, so that its answer doesn't depend on how many there are.
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(1)
                    .build()
                    .expect("a pool of one thread");
                while let Some((at, (id, asked))) = next() {
                    let answered = asked.and_then(|(data, q)| {
                        let asked = AssertUnwindSafe(|| {
                            pool.install(|| answer(beside, &data, &q, counter))
                        });
                        catch_unwind(asked)
                            .unwrap_or_else(|panic| Err(format!("panicked: {}", said(&*panic))))
                    });
                    let mut line = answered.unwrap_or_else(|error| json!({ "error": error }));
                    line["id"] = id.into();
                    let _ = send.send((at, line));
                }
            });
        }
        drop(send);
        // In the questions' order, each as soon as those before it are out.
        let (mut ready, mut at) = (BTreeMap::new(), 0);
        for (place, line) in received {
            ready.insert(place, line);
            while let Some(line) = ready.remove(&at) {
                writeln!(out, "{line}")?;
                at += 1;
            }
        }
        out.flush()
    })?;
    Ok(())
}

fn answer(
    beside: &Path,
    data: &Shared,
    q: &Question,
    counter: Option<&Counter>,
) -> Result<Value, String> {
    let file = q.data.as_ref().map(|file| beside.join(file));
    let load = || -> Result<Box<dyn Level>, engine::Failed> {
        // Updates have no endpoints: every question that names the data alike gets it, whatever its own.
        service::expect(beside, &question::Endpoints::new());
        let data: Box<dyn Level> = match q.level {
            question::Level::Engine => Box::new(engine::Data::load(file.as_deref(), &q.then)?),
            question::Level::Store => Box::new(store::Store::load(file.as_deref(), q)?),
        };
        service::mistake()?;
        Ok(data)
    };
    let data = data.get_or_init(|| load().map_err(|e| format!("data: {e}")));
    service::expect(beside, &q.endpoints);
    answer::answer(&**data.as_ref().map_err(String::clone)?, q, counter)
}

fn said(panic: &(dyn std::any::Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("no message")
}

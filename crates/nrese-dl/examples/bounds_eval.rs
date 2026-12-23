//! The bounds on an ontology with data: whether U1 holds every answer of L (OWL 2 RL) and,
//! given a reference reasoner's realisation, every certain class assertion (package 3.2's
//! gates).
//!
//! ```text
//! cargo run --release -p nrese-dl --example bounds_eval -- FILE... \
//!     [--real REALISATION --tax TAXONOMY] [--n3 FILE] [--axioms]
//! ```
//!
//! - `FILE`: RDF documents (`.nt`, `.ttl`, `.rdf`/`.owl`), read as one ontology.
//! - `--real`, `--tax`: the reference runner's realisation (`a individual class` per
//!   direct type) and taxonomy (benches/reasoning/dl/README.md); the certain class
//!   assertions are their closure, and every one must be in U1.
//! - `--n3 FILE`: write U1 as Notation3.
//! - `--axioms`: print the axioms as read, and the reader's diagnostics.
//!
//! The closures are the tests' (`support::upper`: equality by representatives).

#[path = "../tests/bounds/support.rs"]
#[allow(dead_code)]
mod support;

use std::collections::{HashMap, HashSet};

use nrese_dl::bounds::Bounds;
use nrese_rdf_io::RdfFormat;
use support::{Table, Triple};

fn format_of(path: &str) -> RdfFormat {
    match path.rsplit('.').next() {
        Some("nt") => RdfFormat::NTriples,
        Some("ttl") => RdfFormat::Turtle,
        _ => RdfFormat::RdfXml,
    }
}

/// The certain class assertions of a realisation and taxonomy: per individual, its
/// direct types, their equivalents and all their ancestors.
fn certain(table: &mut Table, real: &str, tax: &str) -> HashSet<Triple> {
    let rdf_type = table.named("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let mut members: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
    for line in tax.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts[..] {
            ["=", rep, member] => members.entry(rep).or_default().push(member),
            ["<", sub, sup] => parents.entry(sub).or_default().push(sup),
            _ => {}
        }
    }
    let mut out = HashSet::new();
    for line in real.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        let ["a", individual, direct] = parts[..] else {
            continue;
        };
        let a = table.named(individual);
        let mut stack = vec![direct];
        let mut seen = HashSet::new();
        while let Some(rep) = stack.pop() {
            if !seen.insert(rep) {
                continue;
            }
            for &m in members.get(rep).map_or(&[][..], Vec::as_slice) {
                out.insert([a, rdf_type, table.named(m)]);
            }
            out.insert([a, rdf_type, table.named(rep)]);
            stack.extend(parents.get(rep).map_or(&[][..], Vec::as_slice));
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let mut skip = false;
    let files: Vec<&String> = args
        .iter()
        .filter(|a| {
            let keep = !skip && !a.starts_with("--");
            skip = matches!(a.as_str(), "--real" | "--tax" | "--n3");
            keep
        })
        .collect();
    let mut table = Table::default();
    let mut input = Vec::new();
    for file in &files {
        let bytes = std::fs::read(file).expect("the file reads");
        input.extend(table.parse(format_of(file), &bytes));
    }
    input.sort_unstable();
    input.dedup();
    eprintln!("parsed {} triples", input.len());
    let (ontology, normalised) = support::read(&mut table, &input);
    let program = support::compile(&mut table, &ontology, &normalised);
    eprintln!(
        "{} axioms, {} clauses, incomplete: {:?}",
        ontology.axioms.len(),
        normalised.clauses.len(),
        program.incomplete
    );
    if args.iter().any(|a| a == "--axioms") {
        for axiom in &ontology.axioms {
            eprintln!("  {}", ontology.functional(axiom, &|t| table.text(t)));
        }
        eprintln!("diagnostics: {:?}", ontology.diagnostics);
    }
    if let Some(path) = flag("--n3") {
        let own = table.own_iris(&program);
        let text = program.to_n3(&|t| {
            own.get(&t)
                .map_or_else(|| table.text(t), |iri| format!("<{iri}>"))
        });
        let text = text.unwrap_or_else(|e| format!("# {e}\n"));
        std::fs::write(path, text).expect("the N3 file writes");
    }
    let lower = support::lower(&mut table, &input);
    let upper = support::upper(&mut table, &program, &input);
    let bounds = Bounds::new(
        &program,
        &table,
        lower.facts.iter().copied(),
        upper.facts.iter().copied(),
    );
    println!(
        "clashes {}, consistency proved: {}",
        bounds.clashes().len(),
        bounds.consistent()
    );
    println!("L violations: {:?}", lower.violations);
    let name = |table: &Table, id: u64| table.text(id);
    let missing = bounds.lower_not_in_upper();
    println!("L not in U1: {}", missing.len());
    for m in missing.iter().take(10) {
        println!("  {}", m.map(|x| name(&table, x)).join(" "));
    }
    if let (Some(real), Some(tax)) = (flag("--real"), flag("--tax")) {
        let real = std::fs::read_to_string(real).expect("the realisation reads");
        let tax = std::fs::read_to_string(tax).expect("the taxonomy reads");
        let certain = certain(&mut table, &real, &tax);
        let upper: HashSet<Triple> = upper.facts.iter().copied().collect();
        let lower: HashSet<Triple> = lower.facts.iter().copied().collect();
        let not_in_upper: Vec<&Triple> = certain.iter().filter(|c| !upper.contains(*c)).collect();
        let in_lower = certain.iter().filter(|c| lower.contains(*c)).count();
        println!(
            "reference: {} certain class assertions, {} in L, {} not in U1",
            certain.len(),
            in_lower,
            not_in_upper.len()
        );
        for c in not_in_upper.iter().take(10) {
            println!("  missing {}", c.map(|x| name(&table, x)).join(" "));
        }
    }
}

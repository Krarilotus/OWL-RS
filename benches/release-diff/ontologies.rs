//! The random ontologies of the release comparison (README.md) as N-Triples, `# SEED` before each: the cases
//! the DL oracle check draws (`nrese-store`, `dl_oracle_tests.rs`), by the same generator and sizes. job.sh
//! lays this file into `nrese-owl`'s examples, whose crate has the generator.

use std::collections::HashMap;

use nrese_owl::fuzz::{Name, Profile, Rng, Signature, Sizes, templates};
use nrese_owl::{Make, Term, Vocabulary};

#[derive(Default)]
struct Table(Vec<String>, HashMap<String, Term>);

impl Table {
    fn id(&mut self, text: String) -> Term {
        *self.1.entry(text).or_insert_with_key(|text| {
            self.0.push(text.clone());
            self.0.len() as Term - 1
        })
    }
}

impl Make for Table {
    fn blank(&mut self) -> Term {
        self.id(format!("_:w{}", self.0.len()))
    }
    fn literal(&mut self, lexical: &str, datatype: &str) -> Term {
        self.id(format!("\"{lexical}\"^^<{datatype}>"))
    }
}

fn main() {
    // The check's default run, then the first case of each seed of its sweep.
    let sweep = (700_001..=700_200u64).map(|s| (s, s.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
    for (name, seed) in (0..100).map(|s| (s, s)).chain(sweep) {
        let mut table = Table::default();
        for (_, iri) in Vocabulary::iris() {
            table.id(format!("<{iri}>"));
        }
        let sizes = Sizes { object_properties: 3, simple: 2, individuals: 4, ..Sizes::default() };
        let sig = Signature::new(sizes, &mut |name| match name {
            Name::Iri(iri) => table.id(format!("<{iri}>")),
            Name::Integer(i) => table.literal(&i.to_string(), "http://www.w3.org/2001/XMLSchema#integer"),
        });
        let mut rng = Rng::new(seed);
        let depth = 2 + u32::from(rng.one_in(3));
        let profile = Profile { axioms: 6, depth, abox: false, ..Profile::sroiq() };
        let case = templates::case(&mut rng, &sig, profile);
        let vocabulary = Vocabulary::new(&|iri| table.1.get(&format!("<{iri}>")).copied());
        println!("# {name}");
        for triple in nrese_owl::write(&case.ontology, &vocabulary, &mut table) {
            println!("{} .", triple.map(|t| table.0[t as usize].as_str()).join(" "));
        }
    }
}

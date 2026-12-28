//! OWL 2 for NRESE (docs/design/owl2-dl.md): the structural model of an ontology read
//! from RDF triples ([`read`]) or from the functional-style syntax ([`read_functional`]),
//! with a diagnostic for whatever isn't well-formed OWL 2 DL, and the ways back: to
//! triples ([`write()`]) and to the functional-style syntax ([`Ontology::functional`]).
//!
//! It works over the term ids of whatever holds the triples (the store's `TermId`s) and
//! reads strings only of the literals it needs ([`Terms`]); nothing here depends on the
//! store or an engine.

mod automata;
pub mod bytes;
pub mod clauses;
mod complements;
mod definitions;
pub mod diagnostics;
pub mod functional;
pub mod fuzz;
pub mod mapping;
mod membership;
pub mod model;
pub mod normalise;
pub mod ofn;
pub mod plain;
pub mod poll;
pub mod profile;
pub mod proof;
mod properties;
pub mod ql;
pub mod rules;
pub mod scope;
#[cfg(test)]
pub(crate) mod test_table;
pub mod typing;
mod universal;
mod unsupported;
pub mod vocab;
mod walk;
pub mod write;

pub use clauses::{
    BodyAtom, Clause, Concept, Facts, Filler, FoldedNormalised, FreshOf, HeadAtom, Normalised,
    NormalisedData, SafeRule, Var,
};
pub use diagnostics::{Diagnostic, Strict, Treatment, Treatments};
pub use functional::{FunctionalKeys, iri_text, literal_text};
pub use mapping::{
    AssertionEvidence, BLANK_NODE, BUILTIN_ANNOTATIONS, BuiltinProperties, DECLARATION_KINDS,
    Folded, FoldedAssertions, FoldedRead, Ontology, OntologyData, QlTerms, ReadView, Source,
    Statement, TermKind, Terms, UNREADABLE, is_shacl_property, may_name_annotation, read,
    read_beside, read_folded, read_with_disjoint_reading, read_within, shacl_properties,
};
pub use membership::{membership, membership_within};
pub use model::{
    Axiom, Characteristic, ClassExpr, DataRange, DataTerms, DisjointReading, EntityKind, ExprId,
    Interner, Literal, ObjProp, RangeId, Term,
};
pub use normalise::{Options, normalise, normalise_with, normalise_within};
pub use ofn::{Document, FunctionalReader, Intern, read_functional};
pub use plain::{Stated, all_plain};
pub use poll::Poll;
pub use profile::Profiles;
pub use proof::{Inference, Justifications, Proof, ProofError, ProofGraph};
pub use rules::Rule;
pub use unsupported::Unsupported;
pub use vocab::Vocabulary;
pub use write::{Make, write};

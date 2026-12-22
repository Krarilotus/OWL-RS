//! The datatype theory (docs/design/owl2-dl.md, "The datatype theory"; package 3.5): a
//! component with its own interface, called by the hypertableau.
//!
//! - [`Ranges`]: the ontology's data ranges as sets of values over `nrese-xsd`'s value
//!   spaces (the OWL 2 datatype map), patterns and language ranges included, exact or
//!   bounded both ways where a range can't be decided (datatypes outside the map, patterns
//!   of binary data, more patterns than `MAX_PATTERNS`), and saying so;
//! - [`DatatypeTheory`]: `add_range` with polarity, `add_not_equal`, and
//!   `check_until(component) -> Sat | Clash(DepSetId) | Stopped`, solved per connected
//!   component of data variables, clashes carrying dependency sets. The tableau merges equal
//!   values and finds the components.

mod ranges;
#[cfg(test)]
mod tests;
mod theory;

pub use crate::tableau::depset::{DepSetId, DepSets};
pub use ranges::{Eval, Ranges};
pub use theory::{DataVar, DatatypeTheory, Verdict};

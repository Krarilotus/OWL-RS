//! The tree of an expression of XML Schema, of which the automata are made.

use super::chars::CharSet;
use super::syntax::{Build, Look, PatternError, Refused};

/// A parsed expression of XML Schema.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ast {
    /// One character of a set.
    Class(CharSet),
    /// Each in turn (none: the empty string).
    Concat(Vec<Ast>),
    /// Any one of them.
    Alt(Vec<Ast>),
    /// Between `min` and `max` (`None`: unbounded) times.
    Repeat(Box<Ast>, u32, Option<u32>),
}

impl Ast {
    /// Moves its operands to `out`.
    fn take_operands(&mut self, out: &mut Vec<Ast>) {
        match self {
            Ast::Class(_) => {}
            Ast::Concat(parts) | Ast::Alt(parts) => out.append(parts),
            Ast::Repeat(inner, ..) => {
                out.push(std::mem::replace(&mut **inner, Ast::Concat(Vec::new())));
            }
        }
    }
}

/// Its parts are freed from a list.
impl Drop for Ast {
    fn drop(&mut self) {
        let mut parts = Vec::new();
        self.take_operands(&mut parts);
        while let Some(mut part) = parts.pop() {
            part.take_operands(&mut parts);
        }
    }
}

/// Makes the tree of an expression of XML Schema, which has no groups to number and no anchors.
pub(super) struct Tree;

impl Build for Tree {
    type Node = Ast;
    type Error = PatternError;

    fn refused(&mut self, refused: Refused, at: usize) -> PatternError {
        let message = match refused {
            Refused::Open(most) => format!("more than {most} are open"),
            Refused::Construct(name) => format!("{name} isn't supported"),
        };
        PatternError { at, message }
    }

    fn work(&mut self, _: usize) -> Result<(), PatternError> {
        Ok(())
    }

    fn class(&mut self, set: CharSet) -> Result<Ast, PatternError> {
        Ok(Ast::Class(set))
    }

    fn concat(&mut self, parts: Vec<Ast>) -> Result<Ast, PatternError> {
        Ok(Ast::Concat(parts))
    }

    fn alternation(&mut self, branches: Vec<Ast>) -> Result<Ast, PatternError> {
        Ok(Ast::Alt(branches))
    }

    fn repeat(
        &mut self,
        node: Ast,
        min: u32,
        max: Option<u32>,
        _: bool,
    ) -> Result<Ast, PatternError> {
        Ok(Ast::Repeat(Box::new(node), min, max))
    }

    fn group(&mut self, node: Ast, _: u32, _: Option<String>) -> Result<Ast, PatternError> {
        Ok(node)
    }

    fn look(&mut self, _: Look) -> Result<Ast, PatternError> {
        Err(self.refused(Refused::Construct("an anchor"), 0))
    }
}

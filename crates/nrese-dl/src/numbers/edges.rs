//! Indexed reads of compressed blocks, shared by construction and validation.

use hashbrown::{HashMap, HashSet};

use super::candidate::Block;
use super::problem::Dir;

#[derive(Default)]
pub(super) struct Edges(HashMap<Dir, Role>);

#[derive(Default)]
pub(super) struct Role {
    pub(super) from: HashMap<usize, Neighbours>,
    pub(super) linked: HashSet<(usize, usize)>,
    pub(super) nonfunctional: bool,
}

#[derive(Default)]
pub(super) struct Neighbours {
    pub(super) degree: u64,
    /// Input order, including zero-degree blocks, for the validator's filler checks.
    pub(super) targets: Vec<(usize, u64)>,
}

impl Edges {
    pub(super) fn add(&mut self, b: Block) {
        for (inverted, from, to, degree) in [
            (false, b.from, b.to, b.out_degree),
            (true, b.to, b.from, b.in_degree),
        ] {
            let role = self.0.entry((b.property, inverted)).or_default();
            let neighbours = role.from.entry(from).or_default();
            neighbours.degree += degree;
            neighbours.targets.push((to, degree));
            role.nonfunctional |= neighbours.degree > 1;
            if degree > 0 {
                role.linked.insert((from, to));
            }
        }
    }

    pub(super) fn role(&self, dir: Dir) -> Option<&Role> {
        self.0.get(&dir)
    }

    pub(super) fn neighbours(&self, dir: Dir, from: usize) -> Option<&Neighbours> {
        self.role(dir)?.from.get(&from)
    }
}

//! Which two tables of a row are joined next, without a list of all their pairs.

/// The pairs of a row of tables in the order of their ranks, those of one rank by their places.
/// Each table keeps its best pair with one before it. A join changes one table, so only its pairs
/// are ranked anew, and a table whose best pair it took looks again when its turn comes.
pub(super) struct Partners<R> {
    rows: Vec<Row<R>>,
}

struct Row<R> {
    /// The rank of the table's best pair, and the place of the table before it.
    best: Option<(R, usize)>,
    state: State,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Best,
    /// A join took that pair: none of the table's ranks before it.
    AtBest,
    /// Better ones were refused since the last join.
    Refused,
}

impl<R: Ord + Copy> Partners<R> {
    /// The pairs of `tables` tables, `rank` telling the rank of two by their places.
    pub(super) fn new(tables: usize, rank: impl Fn(usize, usize) -> R) -> Self {
        let rows = (0..tables).map(|b| Row::read(b, &rank)).collect();
        Self { rows }
    }

    /// The best pair not refused since the last join, and its rank.
    pub(super) fn next(&mut self, rank: impl Fn(usize, usize) -> R) -> Option<(R, usize, usize)> {
        loop {
            let rows = self.rows.iter().enumerate();
            let best = rows.filter_map(|(b, row)| row.best.map(|(rank, a)| (rank, a, b)));
            let (found, a, b) = best.min()?;
            if self.rows[b].state != State::AtBest {
                return Some((found, a, b));
            }
            self.rows[b] = Row::read(b, &rank);
        }
    }

    /// Passes over the pair of the table at `b` that [`Self::next`] gave.
    pub(super) fn refused(&mut self, b: usize, rank: impl Fn(usize, usize) -> R) {
        let row = &mut self.rows[b];
        let pairs = (0..b).map(|a| (rank(a, b), a));
        row.best = pairs.filter(|pair| Some(*pair) > row.best).min();
        row.state = State::Refused;
    }

    /// Takes in that the table at `b` was joined to the one at `a`, before it. `rank` tells the
    /// ranks from now on.
    pub(super) fn joined(&mut self, a: usize, b: usize, rank: impl Fn(usize, usize) -> R) {
        self.rows.remove(b);
        for (at, row) in self.rows.iter_mut().enumerate() {
            if at == a || row.state == State::Refused {
                *row = Row::read(at, &rank);
                continue;
            }
            if let Some((_, partner)) = &mut row.best {
                if *partner == a || *partner == b {
                    row.state = State::AtBest;
                }
                *partner -= usize::from(*partner > b);
            }
            if at > a {
                let pair = Some((rank(a, at), a));
                if pair <= row.best {
                    (row.best, row.state) = (pair, State::Best);
                }
            }
        }
    }
}

impl<R: Ord> Row<R> {
    fn read(b: usize, rank: impl Fn(usize, usize) -> R) -> Self {
        Self {
            best: (0..b).map(|a| (rank(a, b), a)).min(),
            state: State::Best,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Partners;

    /// Spec: the pairs come as a sorted list of them all gives them, made anew after each join.
    #[test]
    fn the_pairs_come_in_the_order_of_a_sorted_list() {
        let mut state = 7u64;
        let mut draw = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        let rank = |tables: &[u64], a: usize, b: usize| {
            (tables[a] * tables[b] % 11, tables[a].max(tables[b]))
        };
        for case in 0..400 {
            let mut tables: Vec<u64> = (0..2 + draw(9)).map(|_| draw(8)).collect();
            let mut partners = Partners::new(tables.len(), |a, b| rank(&tables, a, b));
            while tables.len() > 1 {
                let mut pairs: Vec<_> = (1..tables.len())
                    .flat_map(|b| (0..b).map(move |a| (a, b)))
                    .map(|(a, b)| (rank(&tables, a, b), a, b))
                    .collect();
                pairs.sort_unstable();
                let mut taken = None;
                for pair in pairs {
                    assert_eq!(
                        partners.next(|a, b| rank(&tables, a, b)),
                        Some(pair),
                        "case {case}"
                    );
                    if draw(3) == 0 {
                        taken = Some(pair);
                        break;
                    }
                    partners.refused(pair.2, |a, b| rank(&tables, a, b));
                }
                if let Some((_, a, b)) = taken {
                    tables.remove(b);
                    tables[a] = draw(8);
                    partners.joined(a, b, |a, b| rank(&tables, a, b));
                } else {
                    assert_eq!(
                        partners.next(|a, b| rank(&tables, a, b)),
                        None,
                        "case {case}"
                    );
                    partners = Partners::new(tables.len(), |a, b| rank(&tables, a, b));
                }
            }
        }
    }
}

//! Storage held with its charge ([`Held`]), and growth charged before it allocates
//! ([`Meter`], [`push`]), for builders whose output is a plain value (an ontology, its
//! clauses, a compiled program) rather than a [`crate::ChargedVec`].

use std::ops::Deref;

use crate::BudgetExceeded;
use crate::budget::{Budget, Reservation};

/// What a builder charges its growth to: a reservation, or a holder of one.
pub trait Meter {
    /// Reserves `bytes` more, or fails without reserving them.
    fn charge(&mut self, bytes: usize) -> Result<(), BudgetExceeded>;
    /// Returns up to `bytes` of what it holds.
    fn release(&mut self, bytes: usize);
}

impl<B: Deref<Target = Budget>> Meter for Reservation<B> {
    fn charge(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        Reservation::charge(self, bytes)
    }

    fn release(&mut self, bytes: usize) {
        Reservation::release(self, bytes);
    }
}

/// Counts nothing: a builder outside any budget.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unmetered;

impl Meter for Unmetered {
    fn charge(&mut self, _: usize) -> Result<(), BudgetExceeded> {
        Ok(())
    }

    fn release(&mut self, _: usize) {}
}

/// `item` pushed onto `items`, a growth of its buffer charged first: the new capacity
/// beside the old (a reallocation holds both while it moves the items), then the old
/// released once it is freed. A refusal leaves `items` as it was.
pub fn push<T, M: Meter + ?Sized>(
    meter: &mut M,
    items: &mut Vec<T>,
    item: T,
) -> Result<(), BudgetExceeded> {
    if items.len() == items.capacity() {
        let size = size_of::<T>();
        let old = items.capacity();
        let new = old.saturating_mul(2).max(4);
        meter.charge(new.saturating_mul(size))?;
        items.reserve_exact(new - items.len());
        meter.release(old * size);
    }
    items.push(item);
    Ok(())
}

/// A value held with the charge that covers it. The value is declared first, so it is
/// freed before the charge is released, and it changes only through [`Held::grow`], which
/// charges first: nothing it holds goes uncharged, from its allocation to its free.
#[derive(Debug)]
pub struct Held<T, M: Meter> {
    value: T,
    meter: M,
}

impl<T, M: Meter> Held<T, M> {
    /// `bytes` charged to `meter`, then the value made: refused, nothing is made.
    pub fn charged(
        mut meter: M,
        bytes: usize,
        make: impl FnOnce() -> T,
    ) -> Result<Self, BudgetExceeded> {
        meter.charge(bytes)?;
        Ok(Self {
            value: make(),
            meter,
        })
    }

    /// The value `make` builds, charging its growth to the meter as it goes. Whatever
    /// fails is freed inside `make`, before the meter releases its charge.
    pub fn build<E>(mut meter: M, make: impl FnOnce(&mut M) -> Result<T, E>) -> Result<Self, E> {
        let value = make(&mut meter)?;
        Ok(Self { value, meter })
    }

    /// `bytes` more charged, then `change` applied: refused, the value is as it was.
    pub fn grow(
        &mut self,
        bytes: usize,
        change: impl FnOnce(&mut T),
    ) -> Result<(), BudgetExceeded> {
        self.meter.charge(bytes)?;
        change(&mut self.value);
        Ok(())
    }

    /// The value changed by `change`, which charges its growth to the meter first.
    pub fn grow_with<R>(&mut self, change: impl FnOnce(&mut T, &mut M) -> R) -> R {
        change(&mut self.value, &mut self.meter)
    }

    /// Returns `bytes` the value no longer needs (a charge made ahead, trimmed to what was
    /// built).
    pub fn release(&mut self, bytes: usize) {
        self.meter.release(bytes);
    }

    pub fn meter(&self) -> &M {
        &self.meter
    }
}

impl<T, M: Meter> Deref for Held<T, M> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A held value's charge is released only after the value is dropped, and a refused
    /// growth leaves value and charge as they were.
    #[test]
    fn a_held_value_is_charged_before_it_is_made_and_until_it_is_freed() {
        let budget = Arc::new(Budget::new(1 << 10));
        let mut held =
            Held::charged(Reservation::new(Arc::clone(&budget)), 100, || vec![1u8]).expect("fits");
        assert_eq!(budget.used(), 100);
        assert!(held.grow(2 << 10, |v| v.push(2)).is_err());
        assert_eq!((held.len(), budget.used()), (1, 100));
        held.grow(28, |v| v.push(2)).expect("fits");
        assert_eq!((held.len(), budget.used()), (2, 128));
        drop(held);
        assert_eq!(budget.used(), 0);
        assert!(
            Held::charged(
                Reservation::new(Arc::clone(&budget)),
                2 << 10,
                Vec::<u8>::new
            )
            .is_err()
        );
        assert_eq!(budget.used(), 0);
    }

    /// Seen from inside the value, apart from the order the test drops things in: the
    /// charge is there while the value is made, while it grows and while it is freed.
    #[test]
    fn a_held_value_sees_its_charge_while_it_is_made_grown_and_freed() {
        struct Seen<'a> {
            budget: &'a Budget,
            at_drop: &'a std::cell::Cell<usize>,
        }
        impl Drop for Seen<'_> {
            fn drop(&mut self) {
                self.at_drop.set(self.budget.used());
            }
        }
        let budget = Arc::new(Budget::new(1 << 10));
        let at_drop = std::cell::Cell::new(usize::MAX);
        let mut at_make = 0;
        let mut held = Held::charged(Reservation::new(Arc::clone(&budget)), 100, || {
            at_make = budget.used();
            Seen {
                budget: &budget,
                at_drop: &at_drop,
            }
        })
        .expect("fits");
        let mut at_grow = 0;
        held.grow(28, |_| at_grow = budget.used()).expect("fits");
        drop(held);
        assert_eq!(
            (at_make, at_grow, at_drop.get(), budget.used()),
            (100, 128, 128, 0)
        );
    }

    /// Every growth of a pushed vector is charged before it allocates, the old capacity
    /// beside the new; at rest the charge is the capacity's bytes, and a refusal pushes
    /// nothing.
    #[test]
    fn a_pushed_vector_holds_its_capacity_charged() {
        let budget = Arc::new(Budget::new(4 << 10));
        let mut meter = Reservation::new(Arc::clone(&budget));
        let mut items: Vec<u64> = Vec::new();
        for i in 0..100 {
            push(&mut meter, &mut items, i).expect("fits");
            assert_eq!(meter.bytes(), items.capacity() * 8, "after {i}");
        }
        assert!(
            budget.peak() >= (64 + 128) * 8,
            "old and new held while moving"
        );
        drop((items, meter));
        assert_eq!(budget.used(), 0);

        // Room for four items: the fifth push needs eight beside them, and is refused.
        let tight = Arc::new(Budget::new(32));
        let mut meter = Reservation::new(Arc::clone(&tight));
        let mut items: Vec<u64> = Vec::new();
        for i in 0..4 {
            push(&mut meter, &mut items, i).expect("fits");
        }
        assert!(push(&mut meter, &mut items, 4).is_err());
        assert_eq!((items.len(), items.capacity(), tight.used()), (4, 4, 32));
    }
}

//! The one k-way merge over sorted permutation runs. Scans and compaction both use it, so
//! the visibility rule lives in exactly one place.
//!
//! Each input is a key range of one [`PermutationRun`]. The merge yields every distinct key
//! once, together with the sum of its signs across the inputs (+1 insert, -1 tombstone).
//! Because of the exact-delta invariant (see [`run`](super::run)), the sum over any
//! contiguous range of runs is -1, 0 or +1, and summation is order-independent, so a key's
//! occurrences can be taken in any order.
//!
//! One step ([`SignedMerge::step`]) serves the plain reads and the counted ones: its work is
//! counted on an [`Account`] a portion at a time, each portion before it is done.
//! Over at most [`LINEAR_UP_TO`] inputs a step compares all their keys for the
//! least, O(k) for k inputs. Over more, their heads are kept in a binary heap with the least
//! key on top, so each occurrence a step takes costs O(log k) comparisons. A last live input
//! is read without comparing.

use std::cell::Cell;
use std::collections::BinaryHeap;
use std::collections::binary_heap::PeekMut;

use super::keys::BLOCK;
use super::run::PermutationRun;
use crate::quad::Key;
use crate::visit::{Account, Free, Stopped};

struct Cursor<'a> {
    run: &'a PermutationRun,
    pos: usize,
    end: usize,
    /// The key at `pos`, decoded once.
    key: Key,
    /// Keys decoded ahead, starting at index `buffered`; filled on long ranges only, so
    /// point probes decode just the keys they read.
    buffer: Vec<Key>,
    buffered: usize,
}

/// A live cursor's key and its index in the merge's list, ordered so that the heap's top
/// holds the least key; in a cell, as [`change_top`] works in place. Each comparison is
/// counted where it is made, in a build with the work counters.
#[derive(PartialEq, Eq)]
struct Head(Cell<(Key, usize)>);

impl Ord for Head {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        worked(1);
        other.0.get().cmp(&self.0.get())
    }
}

impl Head {
    fn of((cursor, input): (usize, &Cursor<'_>)) -> Self {
        Self(Cell::new((input.key, cursor)))
    }
}

/// The key of `heads`' top changed to `key`, and the heap repaired from there. Our own, always built
/// into the step: the library's repair, which `peek_mut` ends with, is one copy for all callers, and
/// as a call it cost a read over ten runs 11 instructions a match.
///
/// The library forbids that an item changes its order within its heap: so the order is right again
/// before this returns, and nothing else may change a [`Head`]'s cell. It relies on an item's
/// children standing at `2i + 1` and `2i + 2`, which `as_slice` doesn't promise ("arbitrary order"):
/// the compiler's fixed version and a test over many inputs (`count_tests`) hold it.
#[inline(always)]
fn change_top(heads: &BinaryHeap<Head>, key: Key) {
    let heads = heads.as_slice();
    let top = Head(Cell::new((key, heads[0].0.get().1)));
    let (mut at, mut child) = (0, 1);
    while child < heads.len() {
        child += usize::from(child + 1 < heads.len() && heads[child] <= heads[child + 1]);
        if top >= heads[child] {
            break;
        }
        heads[at].0.set(heads[child].0.get());
        (at, child) = (child, 2 * child + 1);
    }
    heads[at].0.set(top.0.get());
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The most a merge over `runs` runs holds at once. That is its list of cursors and its
/// heap of their heads, each grown by doubling from a capacity of 4, so at most an old and
/// a new array of each at once. Each cursor's buffer of decoded keys counts too: a buffer's
/// first block is at most [`BLOCK`] keys, and the next grows it to twice that. Over at most
/// [`LINEAR_UP_TO`] inputs the heap holds nothing.
pub(crate) fn scan_bytes(runs: usize) -> usize {
    let capacity = runs.next_power_of_two().max(4);
    let buffer = 3 * BLOCK * std::mem::size_of::<Key>();
    3 * capacity * (std::mem::size_of::<Cursor<'_>>() + std::mem::size_of::<Head>()) + runs * buffer
}

/// [`scan_bytes`] where it is representable: a compaction's planning bound, which a run
/// count past any store's still must not wrap.
pub(crate) fn scan_bytes_checked(runs: usize) -> Option<u64> {
    let capacity = runs.checked_next_power_of_two()?.max(4) as u64;
    let buffer = (3 * BLOCK * std::mem::size_of::<Key>()) as u64;
    let each = (std::mem::size_of::<Cursor<'_>>() + std::mem::size_of::<Head>()) as u64;
    capacity
        .checked_mul(3 * each)?
        .checked_add((runs as u64).checked_mul(buffer)?)
}

/// A range at least this long left in the current block is decoded block-wise.
const BUFFER_FROM: usize = 16;

/// The most inputs a merge selects among by comparing all their keys; over more, it keeps a
/// heap. Measured on the merge alone, 2 to 40 inputs, long merges and short ones of 4 entries
/// an input (instructions:u, `p2-reas3-sweep1` and `sweep2`): from 4 inputs on, the heap does
/// less on distinct keys and on one long input among short ones; up to 3 the linear selection
/// does about as much or less. On keys every input holds, it does less at every count (at 4
/// inputs, 174 instructions an entry against the heap's 259).
pub(super) const LINEAR_UP_TO: usize = 3;

/// What building the heap compares at most: a push of each of `LINEAR_UP_TO + 1` heads.
const HEAP_BUILD: u64 = (LINEAR_UP_TO as u64 + 1) * levels(LINEAR_UP_TO);

// A linear step's selection, and the heap's build with its input, are each one portion.
const _: () = assert!(2 * (LINEAR_UP_TO as u64) <= crate::visit::PORTION);
const _: () = assert!(HEAP_BUILD < crate::visit::PORTION);

/// `n` units of a merge's work, counted where they are done in a build with the work
/// counters ([`crate::witness`]); nothing elsewhere.
#[inline(always)]
fn worked(n: usize) {
    #[cfg(any(test, all(feature = "witness", debug_assertions)))]
    crate::witness::add(crate::witness::Site::MergeWork, n as u64);
    let _ = n;
}

/// The levels of a binary heap of `len` entries: what a push onto it compares at most. A
/// pop or a change of its top compares at most twice that.
#[inline]
const fn levels(len: usize) -> u64 {
    (usize::BITS - len.leading_zeros()) as u64
}

/// What [`SignedMerge::add`] counts for an input added to `heads` others: reading its first
/// key, and pushing its head onto theirs, or building the heap at the input after the
/// [`LINEAR_UP_TO`]th.
const fn add_cost(heads: usize) -> u64 {
    let push = if heads < LINEAR_UP_TO {
        0
    } else if heads == LINEAR_UP_TO {
        HEAP_BUILD
    } else {
        levels(heads)
    };
    1 + push
}

impl<'a> Cursor<'a> {
    /// At the start of `run`'s range `pos..end`, its first key read.
    #[inline]
    fn at((run, pos, end): (&'a PermutationRun, usize, usize)) -> Self {
        worked(1);
        let (key, buffer, buffered) = (run.keys.get(pos), Vec::new(), pos + 1);
        Self {
            run,
            pos,
            end,
            key,
            buffer,
            buffered,
        }
    }

    /// The units [`Self::advance`] does, and what a step does with the key it was at. Moving
    /// and reading the sign is 1, and handing the key on is 1. Then 1 more for reading the
    /// next key, or the keys of its block it decodes (at most [`BLOCK`]).
    #[inline]
    fn advance_cost(&self) -> u64 {
        let next = self.pos + 1;
        if next == self.end || next - self.buffered < self.buffer.len() {
            return 2;
        }
        let block_end = self.end.min((next / BLOCK + 1) * BLOCK);
        match block_end - next {
            decoded if decoded >= BUFFER_FROM => 2 + decoded as u64,
            _ => 3,
        }
    }

    /// Moves to the next entry; false at the end.
    #[inline]
    fn advance(&mut self) -> bool {
        worked(1);
        self.pos += 1;
        if self.pos == self.end {
            return false;
        }
        let offset = self.pos - self.buffered;
        if offset < self.buffer.len() {
            self.key = self.buffer[offset];
            return true;
        }
        let block_end = self.end.min((self.pos / BLOCK + 1) * BLOCK);
        if block_end - self.pos >= BUFFER_FROM {
            worked(block_end - self.pos);
            self.buffer.clear();
            self.run
                .keys
                .decode_range(self.pos, block_end, &mut self.buffer);
            self.buffered = self.pos;
            self.key = self.buffer[0];
        } else {
            worked(1);
            self.key = self.run.keys.get(self.pos);
        }
        true
    }

    #[inline]
    fn sign(&self) -> i64 {
        if self.run.is_tombstone(self.pos) {
            -1
        } else {
            1
        }
    }
}

pub(crate) struct SignedMerge<'a> {
    /// The live cursors, an exhausted one removed, until the merge has a heap. Then every
    /// cursor made, each at a fixed index; an exhausted one is in neither `heads` nor
    /// `single`, and its buffer is freed.
    cursors: Vec<Cursor<'a>>,
    /// Whether the merge has a heap: from its input after the [`LINEAR_UP_TO`]th on.
    heaped: bool,
    /// The live cursors' heads while two or more are live; empty otherwise or without a heap.
    heads: BinaryHeap<Head>,
    /// The live cursor while just one is, after a heap: read without comparing.
    single: Option<usize>,
    /// The entries the live cursors have left: summed as they are made, less one for each
    /// occurrence a step takes, so [`Self::remaining`] reads no cursor.
    left: usize,
    /// A step its account stopped. Every later step answers [`Stopped`] and does nothing,
    /// whatever its account, until a refill makes this merge a new one (design attack D6).
    stopped: bool,
}

impl<'a> SignedMerge<'a> {
    /// `parts` are `(run, start, end)` index ranges; empty ranges are dropped up front. Built at
    /// once, counting nothing, its heap (over more than [`LINEAR_UP_TO`]) from all heads together;
    /// a counted read adds its ranges instead ([`Self::add`]).
    pub(crate) fn new(parts: impl IntoIterator<Item = (&'a PermutationRun, usize, usize)>) -> Self {
        let cursors: Vec<_> = parts
            .into_iter()
            .filter(|&(_, pos, end)| pos < end)
            .map(Cursor::at)
            .collect();
        let heaped = cursors.len() > LINEAR_UP_TO;
        let heads = if heaped {
            cursors.iter().enumerate().map(Head::of).collect()
        } else {
            BinaryHeap::new()
        };
        let left = cursors.iter().map(|cursor| cursor.end - cursor.pos).sum();
        let (single, stopped) = (None, false);
        Self {
            cursors,
            heaped,
            heads,
            single,
            left,
            stopped,
        }
    }

    /// The merge of `parts` in place of what this one had left, its cursors' and heads'
    /// memory reused (a probe cursor's per-probe merge: [`super::cursor`]).
    pub(crate) fn refill(
        &mut self,
        parts: impl IntoIterator<Item = (&'a PermutationRun, usize, usize)>,
    ) {
        self.cursors.clear();
        self.heads.clear();
        (self.heaped, self.single, self.left, self.stopped) = (false, None, 0, false);
        for part in parts {
            let added = self.add(part, &mut Free);
            debug_assert!(added, "nothing is counted");
        }
    }

    /// Adds the range `start..end` of `run`; an empty one adds nothing. Its first key's read,
    /// and the push of its head onto the others', are counted on `account` before they are
    /// done. False once the account has stopped, and then the merge is stopped too.
    pub(crate) fn add(
        &mut self,
        (run, pos, end): (&'a PermutationRun, usize, usize),
        account: &mut impl Account,
    ) -> bool {
        if pos >= end {
            return true;
        }
        debug_assert!(
            self.single.is_none(),
            "a merge's inputs come before its steps"
        );
        let cursor = self.cursors.len();
        let heads = if self.heaped {
            self.heads.len()
        } else {
            cursor
        };
        if self.stopped || !account.take(add_cost(heads)) {
            self.stopped = true;
            return false;
        }
        self.cursors.push(Cursor::at((run, pos, end)));
        self.left += end - pos;
        if self.heaped {
            self.heads.push(Head::of((cursor, &self.cursors[cursor])));
        } else if cursor == LINEAR_UP_TO {
            for head in self.cursors.iter().enumerate().map(Head::of) {
                self.heads.push(head);
            }
            self.heaped = true;
        }
        true
    }

    /// The entries left: an upper bound on the keys still to come. O(1).
    pub(crate) fn remaining(&self) -> usize {
        self.left
    }

    /// The next distinct key and the sum of its signs, or `None` at the end. Its work is
    /// counted on `account` a portion at a time, each before it is done, and each done before
    /// the next is taken, so no work counted before a yes is done after it.
    /// For each occurrence a heap step takes, a portion is the cursor's advance with what it
    /// reads ([`Cursor::advance_cost`]) together with the heap's repair and the test of whether
    /// the next head holds the same key. The end is counted too. [`Stopped`] once the account
    /// has stopped, and the partial sum is dropped. After that every step answers [`Stopped`]
    /// and does nothing.
    #[inline]
    pub(crate) fn step(
        &mut self,
        account: &mut impl Account,
    ) -> Result<Option<(Key, i64)>, Stopped> {
        if self.stopped {
            return Err(Stopped);
        }
        if !self.heaped {
            return self.select(account);
        }
        if self.heads.len() == 1 {
            // The last other head went in the step before. Popping a heap's last head
            // compares nothing.
            self.single = self.heads.pop().map(|head| head.0.get().1);
        }
        if let Some(i) = self.single {
            let key = self.cursors[i].key;
            let (sign, live) = self.take_from(i, 0, account)?;
            if !live {
                self.single = None;
            }
            return Ok(Some((key, sign)));
        }
        let Some(key) = self.heads.peek().map(|head| head.0.get().0) else {
            // Counted too, so a stopped account's read answers Stopped, not the end.
            return match account.take(1) {
                true => Ok(None),
                false => self.stop(),
            };
        };
        let mut sign = 0;
        while let Some(i) = self.heads.peek().map(|head| head.0.get().1) {
            let repair = 2 * levels(self.heads.len()) + 1;
            let (taken, live) = self.take_from(i, repair, account)?;
            sign += taken;
            // The top's change, or its pop, repairs the heap as it ends.
            if live {
                change_top(&self.heads, self.cursors[i].key);
            } else {
                let _ = PeekMut::pop(self.heads.peek_mut().expect("peeked"));
            }
            worked(1);
            if self.heads.peek().is_none_or(|head| head.0.get().0 != key) {
                break;
            }
        }
        Ok(Some((key, sign)))
    }

    /// [`Self::step`] without a heap, over at most [`LINEAR_UP_TO`] live inputs: the least of
    /// their keys, then each input at it taken, an exhausted one removed. Comparing and testing
    /// each input is one portion, done before each advance is counted.
    #[inline]
    fn select(&mut self, account: &mut impl Account) -> Result<Option<(Key, i64)>, Stopped> {
        let n = self.cursors.len();
        if n == 1 {
            let key = self.cursors[0].key;
            let (sign, live) = self.take_from(0, 0, account)?;
            if !live {
                self.cursors.clear();
            }
            return Ok(Some((key, sign)));
        }
        // The end is counted too.
        if !account.take((2 * n).max(1) as u64) {
            return self.stop();
        }
        worked(2 * n);
        let Some(&key) = self.cursors.iter().map(|cursor| &cursor.key).min() else {
            return Ok(None);
        };
        let mut at = [false; LINEAR_UP_TO];
        for (i, cursor) in self.cursors.iter().enumerate() {
            at[i] = cursor.key == key;
        }
        let mut sign = 0;
        // From the last, so a removed cursor's place is taken by one already handled.
        for i in (0..n).rev().filter(|&i| at[i]) {
            let (taken, live) = self.take_from(i, 0, account)?;
            sign += taken;
            if !live {
                self.cursors.swap_remove(i);
            }
        }
        Ok(Some((key, sign)))
    }

    /// Cursor `i`'s sign, its advance counted first as one portion with `more` units done
    /// with it (a heap's repair), then whether it has another key. An exhausted cursor's
    /// buffer is freed. [`Stopped`] where the account refuses. Always inlined: as a call it
    /// cost a plain load 0.56 % of its instructions (`p2-reas3-abl6`).
    #[inline(always)]
    fn take_from(
        &mut self,
        i: usize,
        more: u64,
        account: &mut impl Account,
    ) -> Result<(i64, bool), Stopped> {
        let cursor = &mut self.cursors[i];
        if !account.take_cost(|| cursor.advance_cost() + more) {
            return self.stop();
        }
        let sign = cursor.sign();
        self.left -= 1;
        let live = cursor.advance();
        if !live {
            cursor.buffer = Vec::new();
        }
        Ok((sign, live))
    }

    fn stop<T>(&mut self) -> Result<T, Stopped> {
        self.stopped = true;
        Err(Stopped)
    }
}

impl Iterator for SignedMerge<'_> {
    /// A distinct key and the sum of its signs.
    type Item = (Key, i64);

    /// [`SignedMerge::step`], counting nothing. A merge that a counted read stopped reads as
    /// ended here: the plain reads never stop one, and the counted reader keeps getting
    /// [`Stopped`] from its own steps.
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.step(&mut Free).unwrap_or(None)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.remaining()))
    }
}

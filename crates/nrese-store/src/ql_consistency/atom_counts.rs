//! Retained atom counts share their immutable search paths across publications.

use std::cmp::Ordering;
use std::collections::{BTreeMap, btree_map};
use std::sync::Arc;

use nrese_exec::{Budget, Reservation};

use super::kept::{Heap, reserve};
use super::kernel::Atom;
use crate::StoreResult;

type Link = Option<Arc<Node>>;

struct Entry {
    atom: Atom,
    _kept: Reservation,
}

struct Node {
    entry: Arc<Entry>,
    count: usize,
    left: Link,
    right: Link,
    height: u32,
    _kept: Reservation,
}

type Charge<'a> = dyn FnMut(usize) -> StoreResult<Reservation> + 'a;

fn height(link: &Link) -> u32 {
    link.as_ref().map_or(0, |node| node.height)
}

fn entry(atom: Atom, charge: &mut Charge<'_>) -> StoreResult<Arc<Entry>> {
    let kept = charge(size_of::<Entry>() + 2 * size_of::<usize>() + atom.heap())?;
    #[cfg(test)]
    NEW_ENTRIES.with(|count| count.set(count.get() + 1));
    Ok(Arc::new(Entry { atom, _kept: kept }))
}

fn node(
    entry: Arc<Entry>,
    count: usize,
    left: Link,
    right: Link,
    charge: &mut Charge<'_>,
) -> StoreResult<Arc<Node>> {
    let kept = charge(size_of::<Node>() + 2 * size_of::<usize>())?;
    #[cfg(test)]
    NEW_NODES.with(|count| count.set(count.get() + 1));
    Ok(Arc::new(Node {
        entry,
        count,
        height: 1 + height(&left).max(height(&right)),
        left,
        right,
        _kept: kept,
    }))
}

fn with_children(
    parent: &Node,
    left: Link,
    right: Link,
    charge: &mut Charge<'_>,
) -> StoreResult<Arc<Node>> {
    node(Arc::clone(&parent.entry), parent.count, left, right, charge)
}

fn balance(
    parent: &Node,
    left: Link,
    right: Link,
    charge: &mut Charge<'_>,
) -> StoreResult<Arc<Node>> {
    if height(&left) > height(&right) + 1 {
        let child = left.as_ref().expect("the taller side is present");
        if height(&child.left) >= height(&child.right) {
            let inner = with_children(parent, child.right.clone(), right, charge)?;
            return with_children(child, child.left.clone(), Some(inner), charge);
        }
        let pivot = child.right.as_ref().expect("the inner side is taller");
        let outer = with_children(child, child.left.clone(), pivot.left.clone(), charge)?;
        let inner = with_children(parent, pivot.right.clone(), right, charge)?;
        return with_children(pivot, Some(outer), Some(inner), charge);
    }
    if height(&right) > height(&left) + 1 {
        let child = right.as_ref().expect("the taller side is present");
        if height(&child.right) >= height(&child.left) {
            let inner = with_children(parent, left, child.left.clone(), charge)?;
            return with_children(child, Some(inner), child.right.clone(), charge);
        }
        let pivot = child.left.as_ref().expect("the inner side is taller");
        let inner = with_children(parent, left, pivot.left.clone(), charge)?;
        let outer = with_children(child, pivot.right.clone(), child.right.clone(), charge)?;
        return with_children(pivot, Some(inner), Some(outer), charge);
    }
    with_children(parent, left, right, charge)
}

fn remove_first<'a>(root: &'a Node, charge: &mut Charge<'_>) -> StoreResult<(&'a Node, Link)> {
    let Some(left) = root.left.as_deref() else {
        return Ok((root, root.right.clone()));
    };
    let (first, left) = remove_first(left, charge)?;
    Ok((
        first,
        Some(balance(root, left, root.right.clone(), charge)?),
    ))
}

fn set(root: &Link, atom: Atom, count: usize, charge: &mut Charge<'_>) -> StoreResult<Link> {
    let Some(root) = root.as_deref() else {
        return Ok(Some(node(entry(atom, charge)?, count, None, None, charge)?));
    };
    match atom.cmp(&root.entry.atom) {
        Ordering::Less => {
            let left = set(&root.left, atom, count, charge)?;
            Ok(Some(balance(root, left, root.right.clone(), charge)?))
        }
        Ordering::Greater => {
            let right = set(&root.right, atom, count, charge)?;
            Ok(Some(balance(root, root.left.clone(), right, charge)?))
        }
        Ordering::Equal if count > 0 => Ok(Some(node(
            Arc::clone(&root.entry),
            count,
            root.left.clone(),
            root.right.clone(),
            charge,
        )?)),
        Ordering::Equal => match (&root.left, &root.right) {
            (None, _) => Ok(root.right.clone()),
            (_, None) => Ok(root.left.clone()),
            (Some(_), Some(right)) => {
                let (first, right) = remove_first(right, charge)?;
                Ok(Some(balance(first, root.left.clone(), right, charge)?))
            }
        },
    }
}

fn from_sorted(
    atoms: &mut impl Iterator<Item = (Atom, usize)>,
    len: usize,
    charge: &mut Charge<'_>,
) -> StoreResult<Link> {
    if len == 0 {
        return Ok(None);
    }
    let left = from_sorted(atoms, len / 2, charge)?;
    let (atom, count) = atoms.next().expect("the sorted map supplied its length");
    let right = from_sorted(atoms, len - len / 2 - 1, charge)?;
    Ok(Some(node(
        entry(atom, charge)?,
        count,
        left,
        right,
        charge,
    )?))
}

#[derive(Clone)]
pub(super) struct AtomCounts(Storage);

#[derive(Clone)]
enum Storage {
    Collecting(BTreeMap<Atom, usize>),
    Retained(Link),
}

impl Default for AtomCounts {
    fn default() -> Self {
        Self(Storage::Collecting(BTreeMap::new()))
    }
}

impl AtomCounts {
    pub(super) fn record(&mut self, atom: Atom) {
        let Storage::Collecting(atoms) = &mut self.0 else {
            unreachable!("only a fresh source collects atoms");
        };
        *atoms.entry(atom).or_default() += 1;
    }

    pub(super) fn retain(&mut self, charge: &mut Charge<'_>) -> StoreResult<()> {
        if let Storage::Collecting(atoms) = &mut self.0 {
            let atoms = std::mem::take(atoms);
            let len = atoms.len();
            self.0 = Storage::Retained(from_sorted(&mut atoms.into_iter(), len, charge)?);
        }
        Ok(())
    }

    pub(super) fn change(
        &mut self,
        atom: Atom,
        insert: bool,
        budget: &Arc<Budget>,
    ) -> StoreResult<Option<bool>> {
        let Storage::Retained(root) = &mut self.0 else {
            unreachable!("only a retained source accepts atom deltas");
        };
        let mut current = root.as_deref();
        let mut old = 0;
        while let Some(node) = current {
            current = match atom.cmp(&node.entry.atom) {
                Ordering::Less => node.left.as_deref(),
                Ordering::Greater => node.right.as_deref(),
                Ordering::Equal => {
                    old = node.count;
                    break;
                }
            };
        }
        let count = if insert {
            old + 1
        } else if let Some(count) = old.checked_sub(1) {
            count
        } else {
            return Ok(None);
        };
        *root = set(root, atom, count, &mut |bytes| reserve(budget, bytes))?;
        Ok(Some(old == 0 || count == 0))
    }

    pub(super) fn is_empty(&self) -> bool {
        match &self.0 {
            Storage::Collecting(atoms) => atoms.is_empty(),
            Storage::Retained(root) => root.is_none(),
        }
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &Atom> {
        self.iter().map(|(atom, _)| atom)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Atom, usize)> {
        match &self.0 {
            Storage::Collecting(atoms) => Entries::Collecting(atoms.iter()),
            Storage::Retained(root) => Entries::Retained(TreeIter::from(root, None)),
        }
    }

    pub(super) fn value_group<'a>(
        &'a self,
        value: &'a nrese_xsd::owl::Value,
    ) -> impl Iterator<Item = &'a Atom> {
        let Storage::Retained(root) = &self.0 else {
            unreachable!("guarded value groups come from retained sources");
        };
        let first = Atom::Data(String::new(), value.clone());
        TreeIter::from(root, Some(&first))
            .map(|(atom, _)| atom)
            .take_while(move |atom| matches!(atom, Atom::Data(_, actual) if actual == value))
    }
}

enum Entries<'a> {
    Collecting(btree_map::Iter<'a, Atom, usize>),
    Retained(TreeIter<'a>),
}

impl<'a> Iterator for Entries<'a> {
    type Item = (&'a Atom, usize);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Collecting(atoms) => atoms.next().map(|(atom, &count)| (atom, count)),
            Self::Retained(atoms) => atoms.next(),
        }
    }
}

struct TreeIter<'a>(Vec<&'a Node>);

impl<'a> TreeIter<'a> {
    fn from(root: &'a Link, first: Option<&Atom>) -> Self {
        let mut iter = Self(Vec::new());
        iter.push_left(root, first);
        iter
    }

    fn push_left(&mut self, root: &'a Link, first: Option<&Atom>) {
        let mut current = root.as_deref();
        while let Some(node) = current {
            if first.is_none_or(|first| node.entry.atom >= *first) {
                self.0.push(node);
                current = node.left.as_deref();
            } else {
                current = node.right.as_deref();
            }
        }
    }
}

impl<'a> Iterator for TreeIter<'a> {
    type Item = (&'a Atom, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.0.pop()?;
        self.push_left(&node.right, None);
        Some((&node.entry.atom, node.count))
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static NEW_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static NEW_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

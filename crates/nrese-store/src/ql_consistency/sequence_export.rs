//! Export the original QL prototype sequences for the store's differential test.
//! Include this file from the prototype's main.rs and dispatch its
//! `export-product-sequences` command to `export_product_sequences(&mut out)`.
//! Pass the output file to the store test through `QL_SEQUENCE_INPUT`.

use super::{admit, generate, incr, nquads};
use std::io::Write;

pub(super) fn export_product_sequences(out: &mut impl Write) -> std::io::Result<()> {
    let normal = (0..5000).map(|i| (generate::sequence(generate::case_seed(1, 3, i)), false));
    let shortcuts = (0..100).map(|i| {
        (
            generate::shortcut_sequence(generate::case_seed(1, 4, i)),
            true,
        )
    });
    for (sequence, shortcut) in normal.chain(shortcuts) {
        writeln!(out, "sequence\t{}\t{}", sequence.seed, u8::from(shortcut))?;
        let mut input = sequence.start;
        let mut previous = std::collections::BTreeSet::new();
        let mut emit = |input: &admit::Input| -> std::io::Result<()> {
            let (quads, _, missing) = admit::closure(input);
            let quads = quads.into_iter().collect::<std::collections::BTreeSet<_>>();
            let removed = previous.difference(&quads).cloned().collect::<Vec<_>>();
            let added = quads.difference(&previous).cloned().collect::<Vec<_>>();
            writeln!(out, "batch\t{}", missing.join("\t"))?;
            for line in nquads(&removed).lines() {
                writeln!(out, "-\t{line}")?;
            }
            for line in nquads(&added).lines() {
                writeln!(out, "+\t{line}")?;
            }
            previous = quads;
            Ok(())
        };
        emit(&input)?;
        for (_, ops) in sequence.batches {
            for op in ops {
                match op {
                    incr::Op::Add(quad) => {
                        if !input.quads.contains(&quad) {
                            input.quads.push(quad);
                        }
                    }
                    incr::Op::Del(quad) => input.quads.retain(|q| *q != quad),
                    incr::Op::Res(target, result) => {
                        if let Some(result) = result {
                            input.res.insert(target, result);
                        } else {
                            input.res.remove(&target);
                        }
                    }
                }
            }
            emit(&input)?;
        }
    }
    Ok(())
}

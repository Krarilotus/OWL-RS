//! Spec: reading a form of `rdf:JSON` holds what it asked for and no more, and little beside the
//! form: a counting allocator watches the reader. A test binary of its own: the allocator is
//! process-wide.

use std::alloc::System;

use nrese_dl::datatypes::json_lexical_space;
use nrese_exec::heap::{Counting, live};

#[global_allocator]
static HEAP: Counting<System> = Counting(System);

/// One object of about `bytes`, each member with a name of its own; every tenth name holds an
/// escape.
fn names(bytes: usize) -> String {
    let mut form = String::from("{");
    for n in 0.. {
        let escaped = if n % 10 == 0 { r"\u006e" } else { "n" };
        form.push_str(&format!("\"{escaped}{n:07}\":0"));
        if form.len() >= bytes {
            break;
        }
        form.push(',');
    }
    form + "}"
}

/// Objects open at once, one name each.
fn open(bytes: usize) -> String {
    let count = bytes / 6;
    format!("{}1{}", "{\"a\":".repeat(count), "}".repeat(count))
}

#[test]
fn a_reader_holds_what_it_asked_for() {
    // What the read may hold for each byte of the form, right after a list has doubled.
    for (what, form, most) in [
        ("names", names(1 << 20), 5),
        // More than a few names: the first table is made, and asked for.
        ("a usual object", names(300), 5),
        ("open objects", open(1 << 20), 9),
    ] {
        let before = live();
        // Held at the last question, and what was wanted then: the next one finds no more.
        let (mut held, mut wanted, mut top) = (0, 0, 0);
        let read = json_lexical_space(&form, &mut |_, bytes| {
            let now = live() - before;
            assert!(
                now <= held + wanted + 256,
                "{what}: {now} held after {held} and {wanted} asked for"
            );
            top = top.max(now + bytes);
            (held, wanted) = (now, bytes);
            Ok(())
        });
        assert_eq!(read, Ok(true));
        assert_eq!(live(), before, "{what}: all given back");
        assert!(
            top <= most * form.len(),
            "{what}: {top} for {} bytes",
            form.len()
        );
    }
}

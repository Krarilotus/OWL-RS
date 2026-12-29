pub(super) mod case;
mod draw;
mod gaps;
mod matrix;
pub(super) mod observe;
mod random;
mod shrink;
mod stops;
mod witnesses;

// Spec: the SHACL change differential checks each hand-pinned matrix row.
#[test]
fn pinned_matrix() {
    matrix::run();
}

// Spec: under drawn data, inferred and shapes changes, each change report holds exactly
// the introduced keys and the later validation's failures, in two orders of the fresh names.
#[test]
fn seeded_random_changes() {
    random::run();
}

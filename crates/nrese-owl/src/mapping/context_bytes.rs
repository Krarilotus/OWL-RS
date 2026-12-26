use super::{AnnotationProperties, ReadingContext};
use crate::bytes::{hash_capacity, tree_capacity};
use crate::{EntityKind, ExprId, RangeId, Term};

impl ReadingContext {
    /// The completed context's heap footprint from its container capacities.
    pub fn allocated_bytes(&self) -> usize {
        let Self {
            annotation_properties: AnnotationProperties(markers, annotation_names),
            ontology_headers,
            rdfs_datatypes,
            declared,
            used_with_literals,
            used_with_nodes,
            class_memo,
            range_memo,
            inverses,
            uses,
            structural,
            reserved,
            logical,
            shacl,
            reified_mains,
        } = self;
        markers.capacity() * size_of::<[Option<Term>; 2]>()
            + hash_capacity::<Term>(annotation_names.capacity())
            + hash_capacity::<Term>(ontology_headers.capacity())
            + hash_capacity::<Term>(rdfs_datatypes.capacity())
            + tree_capacity::<(Term, Vec<EntityKind>)>(declared.len())
            + declared
                .values()
                .map(|kinds| kinds.capacity() * size_of::<EntityKind>())
                .sum::<usize>()
            + hash_capacity::<Term>(used_with_literals.capacity())
            + hash_capacity::<Term>(used_with_nodes.capacity())
            + hash_capacity::<(Term, Option<ExprId>)>(class_memo.capacity())
            + hash_capacity::<(Term, Option<RangeId>)>(range_memo.capacity())
            + hash_capacity::<Term>(inverses.capacity())
            + hash_capacity::<(Term, u32)>(uses.capacity())
            + hash_capacity::<[Term; 3]>(structural.capacity())
            + hash_capacity::<(Term, [bool; 2])>(reserved.capacity())
            + hash_capacity::<Term>(logical.capacity())
            + tree_capacity::<Term>(shacl.len())
            + hash_capacity::<([Term; 3], bool)>(reified_mains.capacity())
    }
}

use super::*;
use crate::ql_consistency::witness::Evidence;

pub(in crate::ql_consistency) struct Selected<'a> {
    pub(in crate::ql_consistency) ontology: &'a Ontology,
    pub(in crate::ql_consistency) data: Vec<SelectedData>,
}

pub(in crate::ql_consistency) fn read<'a>(
    ontology: &'a Ontology,
    name: &dyn Fn(Term) -> String,
    stop: &dyn Fn() -> bool,
    evidence: &dyn Evidence,
    admit: Admit<'_>,
) -> crate::StoreResult<(Reading, Selected<'a>)> {
    let mut reader = read_axioms(ontology, name, stop, admit)?;
    let data_checks = DataChecks::new(&reader.reading.premises, stop, admit)?;
    data_checks.read(&mut reader.reading, reader.data, name, stop, evidence)?;
    reader.reading.data_checks = Some(data_checks);
    reader.reading.unstable.extend(reader.readings);
    reader.reading.unstable.extend(reader.disputed);
    Ok((
        reader.reading,
        Selected {
            ontology,
            data: reader.selected_data,
        },
    ))
}

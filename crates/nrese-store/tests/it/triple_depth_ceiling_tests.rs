//! The ceiling of triple-term nesting ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]): a term that deep
//! goes through every walker that takes a term level by level, and every reader that takes
//! one, on threads of 2 MiB of stack (a spawned thread's default, and the server's
//! request threads') and of 1 MiB (a Windows process's main thread, which the server's
//! commands run on). A walker that overflows there aborts the process, so the test fails; the
//! ceiling is then lower than claimed.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::rdfc::Rdfc10;
use nrese_rdf::{
    BlankNode, Dataset, GraphName, MAX_TRIPLE_TERM_DEPTH, NamedNode, NamedOrBlankNode, Quad, Term,
    Triple, Variable,
};
use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};
use nrese_sparql_results::{
    QueryResultsFormat, QueryResultsParser, QueryResultsSerializer, ReaderQueryResultsParserOutput,
    SliceQueryResultsParserOutput, write_term,
};

/// The stacks each walk runs on: 1 MiB and 2 MiB, the smaller first: on Linux a thread may get
/// the larger stack of one that has ended.
const STACKS: [usize; 2] = [1 << 20, 2 << 20];

/// A term `depth` levels deep, built without recursion: each level wraps the one below as its
/// object; the innermost subject is a blank node, so canonical forms reach every level.
fn deep(depth: usize) -> Term {
    let p = NamedNode::new_unchecked("http://example.com/p");
    let mut term: Term = NamedNode::new_unchecked("http://example.com/o").into();
    for level in 0..depth {
        let subject: NamedOrBlankNode = if level == 0 {
            BlankNode::new_unchecked("b").into()
        } else {
            NamedNode::new_unchecked("http://example.com/s").into()
        };
        term = Triple::new(subject, p.clone(), term).into();
    }
    term
}

fn quad(object: Term) -> Quad {
    Quad::new(
        NamedNode::new_unchecked("http://example.com/r"),
        NamedNode::new_unchecked("http://example.com/q"),
        object,
        GraphName::DefaultGraph,
    )
}

/// Runs `walk` on a thread of each of [`STACKS`].
fn on_a_small_stack(walk: impl FnOnce() + Send + Clone + 'static) {
    for stack in STACKS {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(walk.clone())
            .expect("a thread")
            .join()
            .unwrap_or_else(|_| panic!("the walk on {stack} bytes of stack ends"));
    }
}

/// A term `depth` levels deep written as N-Triples 1.2 text.
fn deep_text(depth: usize) -> String {
    let mut text = "<<( <http://example.com/s> <http://example.com/p> ".repeat(depth);
    text += "<http://example.com/o>";
    text += &" )>>".repeat(depth);
    text
}

#[test]
fn a_term_at_the_ceiling_is_read_from_every_format_that_reads_one() {
    on_a_small_stack(|| {
        let object = deep_text(MAX_TRIPLE_TERM_DEPTH);
        let statement = format!("<http://example.com/r> <http://example.com/q> {object} .\n");
        for (format, document) in [
            (RdfFormat::NTriples, statement.clone()),
            (RdfFormat::NQuads, statement.clone()),
            (RdfFormat::Turtle, statement.clone()),
            (
                RdfFormat::TriG,
                format!("<http://example.com/g> {{ {statement} }}\n"),
            ),
            // N3 is not here: its reader takes no triple terms.
        ] {
            let quads: Vec<Quad> = RdfParser::from_format(format)
                .for_slice(document.as_bytes())
                .collect::<Result<_, _>>()
                .unwrap_or_else(|error| panic!("{format:?}: {error}"));
            assert_eq!(quads.len(), 1, "{format:?}");
            assert_eq!(
                quads[0].object.to_string().matches("<<(").count(),
                MAX_TRIPLE_TERM_DEPTH,
                "{format:?}"
            );
        }
    });
}

#[test]
fn a_term_at_the_ceiling_is_cloned_compared_hashed_printed_and_dropped() {
    on_a_small_stack(|| {
        let term = deep(MAX_TRIPLE_TERM_DEPTH);
        let copy = term.clone();
        assert!(term == copy);
        assert_eq!(term.cmp(&copy), std::cmp::Ordering::Equal);
        let hash = |t: &Term| {
            let mut hasher = DefaultHasher::new();
            t.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash(&term), hash(&copy));
        let shallower = deep(MAX_TRIPLE_TERM_DEPTH - 1);
        assert!(term != shallower);
        assert!(format!("{term:?}").len() > MAX_TRIPLE_TERM_DEPTH);
        assert_eq!(
            term.to_string().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
        drop((term, copy, shallower));
    });
}

#[test]
fn a_term_at_the_ceiling_is_stored_found_and_decoded() {
    on_a_small_stack(|| {
        let term = deep(MAX_TRIPLE_TERM_DEPTH);
        let engine = Engine::new(EngineConfig::default()).expect("engine");
        let mut tx = engine.transaction();
        tx.insert(quad(term.clone()).as_ref());
        tx.commit().expect("commit");
        let snapshot = engine.snapshot();
        let id = snapshot.lookup(term.as_ref()).expect("the term is stored");
        assert_eq!(snapshot.decode(id), Some(term));
    });
}

#[test]
fn a_term_at_the_ceiling_is_written_as_n_quads_turtle_and_json() {
    on_a_small_stack(|| {
        let quad = quad(deep(MAX_TRIPLE_TERM_DEPTH));
        for format in [RdfFormat::NQuads, RdfFormat::Turtle] {
            let mut writer = RdfSerializer::from_format(format).for_writer(Vec::new());
            writer.serialize_quad(&quad).expect("written");
            let text = String::from_utf8(writer.finish().expect("finished")).expect("text");
            assert_eq!(
                text.matches("<<(").count(),
                MAX_TRIPLE_TERM_DEPTH,
                "{format:?}"
            );
        }
        let mut json = Vec::new();
        write_term(QueryResultsFormat::Json, quad.object.as_ref(), &mut json);
        let json = String::from_utf8(json).expect("text");
        assert_eq!(
            json.matches("\"type\":\"triple\"").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
    });
}

/// Query results in `format` with one solution, whose one value is a term `depth` deep.
fn results_with_a_deep_value(format: QueryResultsFormat, depth: usize) -> Vec<u8> {
    let mut writer = QueryResultsSerializer::from_format(format)
        .serialize_solutions_to_writer(Vec::new(), vec![Variable::new_unchecked("x")])
        .expect("a head");
    writer
        .serialize_row(&[Some(deep(depth).as_ref())])
        .expect("a row");
    writer.finish().expect("finished")
}

/// The values of the solutions of `document`, or the refusal, read from memory and from a
/// reader.
fn values_read(format: QueryResultsFormat, document: &[u8]) -> [Result<Vec<Term>, String>; 2] {
    let slice = || -> Result<Vec<Term>, String> {
        let parser = QueryResultsParser::from_format(format);
        match parser.for_slice(document).map_err(|e| e.to_string())? {
            SliceQueryResultsParserOutput::Solutions(rows) => rows
                .map(|row| row.map(|row| row.get("x").expect("x").clone()))
                .map(|value| value.map_err(|e| e.to_string()))
                .collect(),
            SliceQueryResultsParserOutput::Boolean(_) => panic!("{format}: solutions"),
        }
    };
    let reader = || -> Result<Vec<Term>, String> {
        let parser = QueryResultsParser::from_format(format);
        match parser.for_reader(document).map_err(|e| e.to_string())? {
            ReaderQueryResultsParserOutput::Solutions(rows) => rows
                .map(|row| row.map(|row| row.get("x").expect("x").clone()))
                .map(|value| value.map_err(|e| e.to_string()))
                .collect(),
            ReaderQueryResultsParserOutput::Boolean(_) => panic!("{format}: solutions"),
        }
    };
    [slice(), reader()]
}

/// Spec ([`MAX_TRIPLE_TERM_DEPTH`]): a term the store may hold is read back from the results
/// its queries are answered in, as another server's `SERVICE` call reads them; a term one
/// level deeper is refused with an error, not read.
fn results_are_read_up_to_the_ceiling(format: QueryResultsFormat) {
    on_a_small_stack(move || {
        let at = results_with_a_deep_value(format, MAX_TRIPLE_TERM_DEPTH);
        for (read, from) in values_read(format, &at)
            .into_iter()
            .zip(["memory", "a reader"])
        {
            let read = read.unwrap_or_else(|refusal| {
                panic!("{format} from {from}: a term at the ceiling is refused: {refusal}")
            });
            assert!(
                read == [deep(MAX_TRIPLE_TERM_DEPTH)],
                "{format} from {from}: the term written"
            );
        }
        let past = results_with_a_deep_value(format, MAX_TRIPLE_TERM_DEPTH + 1);
        for (read, from) in values_read(format, &past)
            .into_iter()
            .zip(["memory", "a reader"])
        {
            assert!(
                read.is_err(),
                "{format} from {from}: a term past the ceiling is refused"
            );
        }
    });
}

/// A results reader takes the same stack at any depth: a term at the ceiling is read on
/// 256 KiB, too little for one that takes some of it for each level.
#[test]
fn a_term_in_results_is_read_on_a_quarter_mebibyte_of_stack() {
    for format in [
        QueryResultsFormat::Json,
        QueryResultsFormat::Xml,
        QueryResultsFormat::Tsv,
    ] {
        let document = results_with_a_deep_value(format, MAX_TRIPLE_TERM_DEPTH);
        let read = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || values_read(format, &document))
            .expect("a thread")
            .join()
            .expect("the reading ends");
        for values in read {
            assert!(
                values == Ok(vec![deep(MAX_TRIPLE_TERM_DEPTH)]),
                "{format}: the term written"
            );
        }
    }
}

#[test]
fn json_results_are_read_up_to_the_ceiling_and_no_deeper() {
    results_are_read_up_to_the_ceiling(QueryResultsFormat::Json);
}

#[test]
fn xml_results_are_read_up_to_the_ceiling_and_no_deeper() {
    results_are_read_up_to_the_ceiling(QueryResultsFormat::Xml);
}

#[test]
fn tsv_results_are_read_up_to_the_ceiling_and_no_deeper() {
    results_are_read_up_to_the_ceiling(QueryResultsFormat::Tsv);
}

#[test]
fn a_term_at_the_ceiling_is_canonicalised() {
    on_a_small_stack(|| {
        let quad = quad(deep(MAX_TRIPLE_TERM_DEPTH));
        let canonical = Rdfc10::new()
            .canonicalize([quad.as_ref()])
            .expect("canonical");
        assert_eq!(
            canonical.to_nquads().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
        let mut dataset = Dataset::new();
        dataset.insert(&quad);
        dataset.canonicalize();
        assert_eq!(dataset.len(), 1);
        let object = dataset.iter().next().expect("the quad").object.into_owned();
        assert_eq!(
            object.to_string().matches("<<(").count(),
            MAX_TRIPLE_TERM_DEPTH
        );
    });
}

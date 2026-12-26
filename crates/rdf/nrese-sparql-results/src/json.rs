//! SPARQL Query Results JSON: written compactly (the bytes `sparesults` writes), read with
//! `nrese-json`'s pull parser one solution at a time.
//!
//! Reading takes the members of the top object in any order. The usual one (`head`, then
//! `results`) streams; `results` before `head` is legal JSON too. From memory that streams
//! as well: the head is read first ([`slice_head`]). From a reader the bindings are
//! collected as written until the variables are known, and each laid out over them only
//! when it is handed out, so they never take every row at every variable.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::Arc;

use nrese_json::{JsonEvent, ReaderJsonParser, SliceJsonParser, escape};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{
    BlankNode, Datatype, Literal, MAX_TRIPLE_TERM_DEPTH, NamedNode, NamedOrBlankNodeRef, Term,
    TermRef, Variable,
};

use crate::error::{QueryResultsParseError, QueryResultsSyntaxError};
use crate::triple::{OpenTriple, Part};

// ---------------------------------------------------------------------------------------
// Writing

fn string(out: &mut Vec<u8>, text: &str) {
    escape(text, |piece| out.extend_from_slice(piece.as_bytes()));
}

pub(crate) fn write_boolean(out: &mut Vec<u8>, value: bool, version: Option<&str>) {
    out.extend_from_slice(b"{\"head\":{");
    if let Some(version) = version {
        out.extend_from_slice(b"\"version\":");
        string(out, version);
    }
    out.extend_from_slice(if value {
        b"},\"boolean\":true}"
    } else {
        b"},\"boolean\":false}"
    });
}

pub(crate) fn write_head(out: &mut Vec<u8>, variables: &[Variable], version: Option<&str>) {
    out.extend_from_slice(b"{\"head\":{\"vars\":[");
    for (i, variable) in variables.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        string(out, variable.as_str());
    }
    out.push(b']');
    if let Some(version) = version {
        out.extend_from_slice(b",\"version\":");
        string(out, version);
    }
    out.extend_from_slice(b"},\"results\":{\"bindings\":[");
}

pub(crate) fn write_row(
    out: &mut Vec<u8>,
    variables: &[Variable],
    row: &[Option<TermRef<'_>>],
    first: bool,
) {
    if !first {
        out.push(b',');
    }
    out.push(b'{');
    let mut separator = false;
    for (variable, value) in variables.iter().zip(row) {
        let Some(value) = value else { continue };
        if std::mem::replace(&mut separator, true) {
            out.push(b',');
        }
        string(out, variable.as_str());
        out.push(b':');
        write_term(out, *value);
    }
    out.push(b'}');
}

pub(crate) fn write_end(out: &mut Vec<u8>) {
    out.extend_from_slice(b"]}}");
}

pub(crate) fn write_term(out: &mut Vec<u8>, term: TermRef<'_>) {
    match term {
        TermRef::NamedNode(iri) => {
            out.extend_from_slice(b"{\"type\":\"uri\",\"value\":");
            string(out, iri.as_str());
        }
        TermRef::BlankNode(b) => {
            out.extend_from_slice(b"{\"type\":\"bnode\",\"value\":");
            string(out, b.as_str());
        }
        TermRef::Literal(literal) => {
            out.extend_from_slice(b"{\"type\":\"literal\",\"value\":");
            string(out, literal.value());
            if let Some(language) = literal.language() {
                out.extend_from_slice(b",\"xml:lang\":");
                string(out, language);
                if let Some(direction) = literal.direction() {
                    out.extend_from_slice(b",\"its:dir\":");
                    string(out, direction.as_str());
                }
            } else if literal.datatype() != xsd::STRING {
                out.extend_from_slice(b",\"datatype\":");
                string(out, literal.datatype().as_str());
            }
        }
        TermRef::Triple(triple) => {
            out.extend_from_slice(b"{\"type\":\"triple\",\"value\":{\"subject\":");
            write_term(out, NamedOrBlankNodeRef::from(&triple.subject).into());
            out.extend_from_slice(b",\"predicate\":");
            write_term(out, (&triple.predicate).into());
            out.extend_from_slice(b",\"object\":");
            write_term(out, (&triple.object).into());
            out.push(b'}');
        }
    }
    out.push(b'}');
}

// ---------------------------------------------------------------------------------------
// Reading

/// The events of a document, from memory or a reader.
pub(crate) trait Events {
    fn next(&mut self) -> Result<JsonEvent<'_>, QueryResultsParseError>;
}

impl Events for SliceJsonParser<'_> {
    fn next(&mut self) -> Result<JsonEvent<'_>, QueryResultsParseError> {
        Ok(self.next_event()?)
    }
}

impl<R: Read> Events for ReaderJsonParser<R> {
    fn next(&mut self) -> Result<JsonEvent<'_>, QueryResultsParseError> {
        Ok(self.next_event()?)
    }
}

fn syntax(message: impl Into<String>) -> QueryResultsParseError {
    QueryResultsSyntaxError::msg(message).into()
}

/// What the start of a document says.
pub(crate) enum Start {
    Boolean(bool),
    Solutions,
}

/// Solutions read from a JSON document.
pub(crate) struct JsonSolutions<E: Events> {
    events: E,
    variables: Arc<[Variable]>,
    /// Bindings collected before the head (`results` before `head`, from a reader), as
    /// written: handed out first, each laid out over the variables then.
    buffered: VecDeque<Vec<(String, Term)>>,
    /// Inside the bindings array.
    streaming: bool,
    done: bool,
}

/// How deep the arrays and objects of a results document nest around a term at the ceiling
/// ([`MAX_TRIPLE_TERM_DEPTH`]): five around and with a plain term (the document, `results`,
/// `bindings`, a solution, the term), and two more for each triple term (its `value`, and the
/// object in that).
pub(crate) const MAX_JSON_DEPTH: usize = 5 + 2 * MAX_TRIPLE_TERM_DEPTH;

impl<E: Events> JsonSolutions<E> {
    /// Reads up to the first binding (or the whole document, for a boolean or when the
    /// bindings come before a head not known yet). `head`: the document's variables, if
    /// already read ([`slice_head`]).
    pub(crate) fn start(
        mut events: E,
        head: Option<Vec<Variable>>,
    ) -> Result<(Start, Self), QueryResultsParseError> {
        if !matches!(events.next()?, JsonEvent::StartObject) {
            return Err(syntax("SPARQL JSON results must be an object"));
        }
        let mut variables: Option<Vec<Variable>> = head;
        let mut boolean = None;
        let mut early: Vec<Vec<(String, Term)>> = Vec::new();
        let mut saw_results = false;
        loop {
            let key = match events.next()? {
                JsonEvent::ObjectKey(key) => key.into_owned(),
                JsonEvent::EndObject => break,
                _ => return Err(syntax("expected a member of the results object")),
            };
            match key.as_str() {
                "head" => variables = Some(read_head(&mut events)?),
                "boolean" => match events.next()? {
                    JsonEvent::Boolean(value) => boolean = Some(value),
                    _ => return Err(syntax("'boolean' must be true or false")),
                },
                "results" => {
                    saw_results = true;
                    if !matches!(events.next()?, JsonEvent::StartObject) {
                        return Err(syntax("'results' must be an object"));
                    }
                    loop {
                        let key = match events.next()? {
                            JsonEvent::ObjectKey(key) => key.into_owned(),
                            JsonEvent::EndObject => break,
                            _ => return Err(syntax("expected a member of 'results'")),
                        };
                        if key != "bindings" {
                            skip_value(&mut events)?;
                            continue;
                        }
                        if !matches!(events.next()?, JsonEvent::StartArray) {
                            return Err(syntax("'bindings' must be an array"));
                        }
                        if let Some(variables) = &variables {
                            // The usual order: stream from here.
                            let variables: Arc<[Variable]> = variables.clone().into();
                            return Ok((
                                Start::Solutions,
                                Self {
                                    events,
                                    variables,
                                    buffered: VecDeque::new(),
                                    streaming: true,
                                    done: false,
                                },
                            ));
                        }
                        loop {
                            match events.next()? {
                                JsonEvent::StartObject => early.push(read_binding(&mut events)?),
                                JsonEvent::EndArray => break,
                                _ => return Err(syntax("a binding must be an object")),
                            }
                        }
                    }
                }
                _ => skip_value(&mut events)?,
            }
        }
        if !matches!(events.next()?, JsonEvent::Eof) {
            return Err(syntax("text after the results object"));
        }
        let (start, variables): (Start, Arc<[Variable]>) = match (boolean, variables) {
            (Some(value), _) if !saw_results => (Start::Boolean(value), Arc::from(Vec::new())),
            (_, Some(variables)) => (Start::Solutions, variables.into()),
            (None, None) => return Err(syntax("neither 'boolean' nor 'head' and 'results'")),
            (Some(_), None) => return Err(syntax("'results' without 'head'")),
        };
        Ok((
            start,
            Self {
                events,
                variables,
                buffered: early.into(),
                streaming: false,
                done: true,
            },
        ))
    }

    pub(crate) fn variables(&self) -> &Arc<[Variable]> {
        &self.variables
    }

    /// The next solution's values, or `None` after the last.
    pub(crate) fn next_row(&mut self) -> Result<Option<Vec<Option<Term>>>, QueryResultsParseError> {
        if let Some(binding) = self.buffered.pop_front() {
            return place(&self.variables, binding).map(Some);
        }
        if self.done || !self.streaming {
            return Ok(None);
        }
        match self.events.next()? {
            JsonEvent::StartObject => read_row(&mut self.events, &self.variables).map(Some),
            JsonEvent::EndArray => {
                self.done = true;
                // The rest of `results`, and of the document.
                let mut depth = 2;
                loop {
                    match self.events.next()? {
                        JsonEvent::StartObject | JsonEvent::StartArray => depth += 1,
                        JsonEvent::EndObject | JsonEvent::EndArray => depth -= 1,
                        JsonEvent::Eof if depth == 0 => return Ok(None),
                        JsonEvent::Eof => return Err(syntax("the document ends inside 'results'")),
                        _ => {}
                    }
                }
            }
            _ => Err(syntax("a binding must be an object")),
        }
    }
}

/// The variables of a document in memory, wherever its `head` is among the top object's
/// members, so that bindings before it stream too; `None` if it has no head, or isn't an
/// object (then [`JsonSolutions::start`] says what is wrong). Reads no binding into memory.
pub(crate) fn slice_head(bytes: &[u8]) -> Result<Option<Vec<Variable>>, QueryResultsParseError> {
    let mut events = SliceJsonParser::from_bytes(bytes)?.with_max_depth(MAX_JSON_DEPTH);
    if !matches!(events.next()?, JsonEvent::StartObject) {
        return Ok(None);
    }
    loop {
        let key = match events.next()? {
            JsonEvent::ObjectKey(key) => key.into_owned(),
            _ => return Ok(None),
        };
        if key == "head" {
            return read_head(&mut events).map(Some);
        }
        skip_value(&mut events)?;
    }
}

/// `head`: `{"vars": [...], "link": [...]}`.
fn read_head(events: &mut impl Events) -> Result<Vec<Variable>, QueryResultsParseError> {
    if !matches!(events.next()?, JsonEvent::StartObject) {
        return Err(syntax("'head' must be an object"));
    }
    let mut variables = Vec::new();
    loop {
        let key = match events.next()? {
            JsonEvent::ObjectKey(key) => key.into_owned(),
            JsonEvent::EndObject => return Ok(variables),
            _ => return Err(syntax("expected a member of 'head'")),
        };
        if key != "vars" {
            skip_value(events)?;
            continue;
        }
        if !matches!(events.next()?, JsonEvent::StartArray) {
            return Err(syntax("'vars' must be an array"));
        }
        loop {
            match events.next()? {
                JsonEvent::String(name) => {
                    let variable = Variable::new(name.as_ref())
                        .map_err(|e| syntax(format!("an invalid variable: {e}")))?;
                    if variables.contains(&variable) {
                        return Err(syntax(format!("the variable {variable} twice in 'vars'")));
                    }
                    variables.push(variable);
                }
                JsonEvent::EndArray => break,
                _ => return Err(syntax("a variable must be a string")),
            }
        }
    }
}

/// A binding object after its `{`: variable names and terms.
fn read_binding(events: &mut impl Events) -> Result<Vec<(String, Term)>, QueryResultsParseError> {
    let mut binding = Vec::new();
    loop {
        let name = match events.next()? {
            JsonEvent::ObjectKey(name) => name.into_owned(),
            JsonEvent::EndObject => return Ok(binding),
            _ => return Err(syntax("expected a variable of the binding")),
        };
        if !matches!(events.next()?, JsonEvent::StartObject) {
            return Err(syntax(format!("the value of {name} must be an object")));
        }
        binding.push((name, read_term(events)?));
    }
}

/// A binding object after its `{`, its values put in the order of `variables` as they
/// come (no name is copied).
fn read_row(
    events: &mut impl Events,
    variables: &[Variable],
) -> Result<Vec<Option<Term>>, QueryResultsParseError> {
    let mut row = vec![None; variables.len()];
    // Values usually come in the variables' order: try the next one first.
    let mut next = 0;
    loop {
        let i = match events.next()? {
            JsonEvent::ObjectKey(name) => match variables.get(next) {
                Some(v) if v.as_str() == name => next,
                _ => variables
                    .iter()
                    .position(|v| v.as_str() == name)
                    .ok_or_else(|| syntax(format!("the variable {name} isn't in 'head'")))?,
            },
            JsonEvent::EndObject => return Ok(row),
            _ => return Err(syntax("expected a variable of the binding")),
        };
        next = i + 1;
        if !matches!(events.next()?, JsonEvent::StartObject) {
            return Err(syntax(format!(
                "the value of {} must be an object",
                variables[i]
            )));
        }
        let term = read_term(events)?;
        if row[i].replace(term).is_some() {
            return Err(syntax(format!(
                "the variable {} twice in a binding",
                variables[i]
            )));
        }
    }
}

/// The values of a binding in the order of `variables`.
fn place(
    variables: &[Variable],
    binding: Vec<(String, Term)>,
) -> Result<Vec<Option<Term>>, QueryResultsParseError> {
    let mut row = vec![None; variables.len()];
    for (name, term) in binding {
        let i = variables
            .iter()
            .position(|v| v.as_str() == name)
            .ok_or_else(|| syntax(format!("the variable {name} isn't in 'head'")))?;
        if row[i].replace(term).is_some() {
            return Err(syntax(format!("the variable {name} twice in a binding")));
        }
    }
    Ok(row)
}

/// The `type` of a term object.
enum TermType {
    Uri,
    Bnode,
    Literal,
    Triple,
    Unknown(String),
}

/// The value of a term object.
enum Value {
    Text(String),
    Triple(Term),
}

/// The members of a term object, as far as they are read.
#[derive(Default)]
struct Members {
    kind: Option<TermType>,
    value: Option<Value>,
    datatype: Option<String>,
    language: Option<String>,
    direction: Option<String>,
}

/// `text` to keep: a copy, as one with escapes was decoded into more room than it fills.
fn kept(text: Cow<'_, str>) -> String {
    text.as_ref().to_owned()
}

/// How far a term object was read.
enum Object {
    /// To its `}`.
    Term(Term),
    /// Into the triple that is its value, after that one's `{`.
    Triple(Members),
}

impl From<Term> for Object {
    fn from(term: Term) -> Self {
        Self::Term(term)
    }
}

/// A term object after its `{`.
fn read_term(events: &mut impl Events) -> Result<Term, QueryResultsParseError> {
    read_object(events, Members::default(), read_triple)
}

/// The rest of a term object whose value is a triple, after that one's `{`; `around` are the
/// object's members before it.
fn read_triple(
    events: &mut impl Events,
    mut around: Members,
) -> Result<Term, QueryResultsParseError> {
    let mut triple = OpenTriple::default();
    // The triples around this one, each with the members around it.
    let mut open: Vec<(OpenTriple, Members)> = Vec::new();
    loop {
        // The next part, or the rest of the object whose value ended.
        let (members, ended) = match events.next()? {
            JsonEvent::ObjectKey(key) => {
                triple.next = match key.as_ref() {
                    "subject" => Part::Subject,
                    "predicate" => Part::Predicate,
                    "object" => Part::Object,
                    other => {
                        return Err(syntax(format!("an unknown member '{other}' of a triple")));
                    }
                };
                if !matches!(events.next()?, JsonEvent::StartObject) {
                    return Err(syntax("a member of a triple must be a term"));
                }
                (Members::default(), false)
            }
            JsonEvent::EndObject => {
                let term = std::mem::take(&mut triple).close().map_err(syntax)?;
                around.value = Some(Value::Triple(term));
                (std::mem::take(&mut around), true)
            }
            _ => return Err(syntax("expected a member of a triple")),
        };
        match read_object(events, members, |_, members| Ok(Object::Triple(members)))? {
            Object::Term(term) => {
                if ended {
                    let Some(outer) = open.pop() else {
                        return Ok(term);
                    };
                    (triple, around) = outer;
                }
                triple.put(term);
            }
            Object::Triple(members) => {
                // An object that has a second value: that one counts.
                if !ended {
                    if open.len() + 1 >= MAX_TRIPLE_TERM_DEPTH {
                        return Err(syntax("triple terms nested too deeply"));
                    }
                    open.push((std::mem::take(&mut triple), around));
                }
                around = members;
            }
        }
    }
}

/// Reads on in a term object with these `members` so far: to its `}`, or to `triple` once a
/// triple's `{` is read as its value. In place, so that a plain term's members never go through
/// memory between two functions.
#[inline(always)]
fn read_object<E: Events, T: From<Term>>(
    events: &mut E,
    members: Members,
    triple: impl FnOnce(&mut E, Members) -> Result<T, QueryResultsParseError>,
) -> Result<T, QueryResultsParseError> {
    /// The members of a term object.
    enum Member {
        Type,
        Value,
        Datatype,
        Language,
        Direction,
        Other,
    }
    let Members {
        mut kind,
        mut value,
        mut datatype,
        mut language,
        mut direction,
    } = members;
    loop {
        let member = match events.next()? {
            JsonEvent::ObjectKey(key) => match key.as_ref() {
                "type" => Member::Type,
                "value" => Member::Value,
                "datatype" => Member::Datatype,
                "xml:lang" => Member::Language,
                "its:dir" => Member::Direction,
                _ => Member::Other,
            },
            JsonEvent::EndObject => break,
            _ => return Err(syntax("expected a member of a term")),
        };
        if let Member::Value = member {
            value = Some(match events.next()? {
                JsonEvent::String(text) => Value::Text(kept(text)),
                JsonEvent::StartObject => {
                    let members = Members {
                        kind,
                        value,
                        datatype,
                        language,
                        direction,
                    };
                    return triple(events, members);
                }
                _ => return Err(syntax("a term's value must be a string or a triple")),
            });
            continue;
        }
        let JsonEvent::String(text) = events.next()? else {
            return Err(syntax("the members of a term must be strings"));
        };
        match member {
            Member::Type => {
                kind = Some(match text.as_ref() {
                    "uri" => TermType::Uri,
                    "bnode" => TermType::Bnode,
                    "literal" | "typed-literal" => TermType::Literal,
                    "triple" => TermType::Triple,
                    _ => TermType::Unknown(text.into_owned()),
                });
            }
            Member::Datatype => datatype = Some(kept(text)),
            Member::Language => language = Some(kept(text)),
            Member::Direction => direction = Some(text.into_owned()),
            Member::Value | Member::Other => {}
        }
    }
    let kind = kind.ok_or_else(|| syntax("a term without 'type'"))?;
    let value = value.ok_or_else(|| syntax("a term without 'value'"))?;
    let text = |value: Value| match value {
        Value::Text(text) => Ok(text),
        Value::Triple(_) => Err(syntax(
            "an IRI, blank node or literal with a triple as value",
        )),
    };
    let term: Term = match kind {
        TermType::Uri => NamedNode::new(text(value)?)
            .map_err(|e| syntax(format!("an invalid IRI: {e}")))?
            .into(),
        TermType::Bnode => BlankNode::new(text(value)?)
            .map_err(|e| syntax(format!("an invalid blank node: {e}")))?
            .into(),
        TermType::Literal => {
            let value = text(value)?;
            match (language, datatype, direction) {
                (Some(language), _, None) => Literal::new_language_tagged_literal(value, language)
                    .map_err(|e| syntax(e.to_string()))?
                    .into(),
                (Some(language), _, Some(direction)) => {
                    let direction = direction
                        .parse()
                        .map_err(|e: nrese_rdf::TermParseError| syntax(e.to_string()))?;
                    Literal::new_directional_language_tagged_literal(value, language, direction)
                        .map_err(|e| syntax(e.to_string()))?
                        .into()
                }
                (None, Some(datatype), _) => {
                    let datatype = NamedNode::new(datatype)
                        .map_err(|e| syntax(format!("an invalid datatype: {e}")))?;
                    let datatype = Datatype::new(datatype)
                        .map_err(|_| syntax("a language-string datatype without 'xml:lang'"))?;
                    Literal::new_typed_literal(value, datatype).into()
                }
                (None, None, _) => Literal::new_simple_literal(value).into(),
            }
        }
        TermType::Triple => match value {
            Value::Triple(term) => term,
            Value::Text(_) => return Err(syntax("a triple term's value must be an object")),
        },
        TermType::Unknown(other) => {
            return Err(syntax(format!("an unknown term type '{other}'")));
        }
    };
    Ok(term.into())
}

/// Skips the next value (whatever its nesting).
fn skip_value(events: &mut impl Events) -> Result<(), QueryResultsParseError> {
    let mut depth = 0_usize;
    loop {
        match events.next()? {
            JsonEvent::StartObject | JsonEvent::StartArray => depth += 1,
            JsonEvent::EndObject | JsonEvent::EndArray => depth -= 1,
            JsonEvent::ObjectKey(_) => continue,
            JsonEvent::Eof => return Err(syntax("the document ends inside a value")),
            _ => {}
        }
        if depth == 0 {
            return Ok(());
        }
    }
}

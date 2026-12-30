//! Graph patterns (SPARQL 1.1 §18.2.2): groups and how their elements fold into the
//! algebra, triples with property paths, collections, the SPARQL 1.2 reification syntax,
//! and inline data.

use std::collections::HashSet;
use std::mem::take;

use nrese_rdf::vocab::rdf;
use nrese_rdf::{NamedNode, Variable};

use super::{ParseResult, Parser, VariableHashes};
use crate::algebra::{Expression, GraphPattern, PropertyPathExpression};
use crate::term::{GroundTerm, GroundTriple, NamedNodePattern, TermPattern, TriplePattern};

/// A triple pattern or a path between two terms, in the order the text gives them.
#[derive(Debug)]
pub(super) enum TripleOrPath {
    Triple(TriplePattern),
    Path {
        subject: TermPattern,
        path: PropertyPathExpression,
        object: TermPattern,
    },
}

impl TripleOrPath {
    fn ends_at(&self, term: &TermPattern) -> bool {
        match self {
            Self::Triple(t) => t.subject == *term || t.object == *term,
            Self::Path {
                subject, object, ..
            } => subject == term || object == term,
        }
    }
}

/// An object and the reifiers its annotations name.
#[derive(Clone)]
pub(super) struct ReifiedTerm {
    term: TermPattern,
    reifiers: Vec<TermPattern>,
}

/// The predicate position: a variable, or a path (an IRI is a path of one step).
#[derive(Clone)]
pub(super) enum Verb {
    Variable(Variable),
    Path(PropertyPathExpression),
}

/// A term and the patterns its syntax adds (a collection's list, a blank node's
/// properties).
pub(super) struct Focused<T> {
    focus: T,
    patterns: Vec<TripleOrPath>,
}

/// A term that adds none.
impl<T> From<T> for Focused<T> {
    fn from(focus: T) -> Self {
        let patterns = Vec::new();
        Self { focus, patterns }
    }
}

type PropertyList = Vec<(Verb, Vec<Focused<ReifiedTerm>>)>;

/// An element of a group after its triples (SPARQL 1.1 §18.2.2.6).
enum Element {
    Optional(GraphPattern, Option<Expression>),
    Lateral(GraphPattern),
    Minus(GraphPattern),
    Bind(Expression, Variable),
    Filter(Expression),
    Other(GraphPattern),
}

/// The checks a group's BINDs and LATERALs make that the group so far binds none of their
/// variables. The first [`WALKED`] read the group's variables in scope where they are. The
/// next gathers their hashes, and from then on each part is added as it enters scope, so
/// that a check reads the group only for a variable whose hash is there: a part is gathered
/// at most once, however many checks follow.
#[derive(Default)]
struct InScope {
    checks: usize,
    /// Out of the group's frame, which nested groups repeat.
    hashes: Option<Box<VariableHashes>>,
}

/// The checks of a group that read its variables where they are.
const WALKED: usize = 3;

impl InScope {
    /// Whether a variable in scope in `g`, the group so far, is one of `candidates`
    /// (`is_candidate` says whether a variable is).
    fn binds<'v>(
        &mut self,
        parser: &Parser<'_>,
        g: &GraphPattern,
        is_candidate: impl Fn(&Variable) -> bool,
        candidates: impl IntoIterator<Item = &'v Variable>,
    ) -> ParseResult<bool> {
        self.checks += 1;
        if self.checks > WALKED && !self.hashed(parser, g, candidates)? {
            return Ok(false);
        }
        let mut bound = false;
        let found = &mut bound;
        // `move`: the walk holds the test itself, not a reference to it, one read less a variable.
        g.on_in_scope_variable(move |v| *found |= is_candidate(v));
        Ok(bound)
    }

    /// Whether the hash of one of `candidates` is among those in scope in `g`, gathered at
    /// the first such check. Out of line: a group checked at most [`WALKED`] times never
    /// reaches it.
    #[inline(never)]
    fn hashed<'v>(
        &mut self,
        parser: &Parser<'_>,
        g: &GraphPattern,
        candidates: impl IntoIterator<Item = &'v Variable>,
    ) -> ParseResult<bool> {
        let hashes = match &mut self.hashes {
            Some(hashes) => hashes,
            None => {
                let mut hashes = Box::<VariableHashes>::default();
                hashes.gather(parser, g)?;
                self.hashes.insert(hashes)
            }
        };
        Ok(candidates.into_iter().any(|v| hashes.has(parser, v)))
    }

    /// `parts` in scope from now on: their variables added once they are gathered.
    fn enters(&mut self, parser: &Parser<'_>, parts: &[GraphPattern]) -> ParseResult<()> {
        match &mut self.hashes {
            Some(hashes) => parts.iter().try_for_each(|p| hashes.gather(parser, p)),
            None => Ok(()),
        }
    }

    /// `variable` in scope from now on.
    fn add(&mut self, parser: &Parser<'_>, variable: &Variable) -> ParseResult<()> {
        if let Some(hashes) = &mut self.hashes {
            hashes.add(parser, variable)?;
        }
        Ok(())
    }
}

impl<'a> Parser<'a> {
    // --- Groups -----------------------------------------------------------------------

    /// `{ … }`: a group, or a subquery.
    pub(super) fn group_graph_pattern(&mut self) -> ParseResult<GraphPattern> {
        self.enter()?;
        self.expect("{")?;
        self.close_blank_node_scope();
        let pattern = if self.looking_at_keyword("SELECT") {
            self.sub_select()?
        } else {
            self.group_graph_pattern_sub()?
        };
        self.close_blank_node_scope();
        self.expect("}")?;
        self.leave();
        Ok(pattern)
    }

    /// A group's content (ADR-0012). Its parts are one n-ary join, however many, and BINDs
    /// in a row one `Extend`. Each OPTIONAL, LATERAL and MINUS, and a BIND after another
    /// element, wraps everything before it: a level of the algebra, counted as a nesting
    /// level (as [`Self::additive_expression`] counts its operands), so that a long chain of
    /// them is refused before the variables before each are checked.
    fn group_graph_pattern_sub(&mut self) -> ParseResult<GraphPattern> {
        let mut levels = 0;
        let mut group = Group::default();
        let result = match self.group_parts(&mut levels, &mut group) {
            Ok(None) => Ok(group.end()),
            // The rest of the group is read after the first loop has returned, not inside
            // it, so a group nested in it is one call deeper, not two.
            Ok(Some(first)) => self.group_parts_scoped(&mut levels, group, first),
            Err(error) => Err(error),
        };
        for _ in 0..levels {
            self.leave();
        }
        result
    }

    /// A group's elements, up to its end or up to its first BIND or LATERAL, which it returns:
    /// the rest of the group is then read by [`Self::group_parts_scoped`], so a group without
    /// either carries none of their scope checks.
    fn group_parts(
        &mut self,
        levels: &mut usize,
        group: &mut Group,
    ) -> ParseResult<Option<Element>> {
        let Group {
            parts,
            g,
            filters,
            open,
        } = group;
        if self.at_triples_start() {
            block(parts, open, self.triples_block()?);
        }
        while !matches!(self.peek(), Some(b'}') | None) {
            let element = self.graph_pattern_not_triples()?;
            if !matches!(element, Element::Filter(_)) {
                *open = false;
            }
            match element {
                Element::Optional(p, expression) => {
                    self.wrap(levels, parts, g)?;
                    *g = GraphPattern::LeftJoin {
                        left: Box::new(take(g)),
                        right: Box::new(p),
                        expression,
                    };
                }
                Element::Minus(p) => {
                    self.wrap(levels, parts, g)?;
                    *g = GraphPattern::Minus {
                        left: Box::new(take(g)),
                        right: Box::new(p),
                    };
                }
                Element::Filter(expr) => filters.push(expr),
                Element::Other(p) => parts.push(p),
                first @ (Element::Bind(..) | Element::Lateral(_)) => return Ok(Some(first)),
            }
            self.eat(".");
            if self.at_triples_start() {
                // A block after a FILTER continues the one before it; after anything else
                // it is a basic graph pattern of its own.
                block(parts, open, self.triples_block()?);
            }
        }
        Ok(None)
    }

    /// An OPTIONAL's or MINUS's wrapping of everything before it in the group: the parts
    /// joined into the group so far, a nesting level counted.
    #[inline(always)]
    fn wrap(
        &mut self,
        levels: &mut usize,
        parts: &mut Vec<GraphPattern>,
        g: &mut GraphPattern,
    ) -> ParseResult<()> {
        parts.insert(0, take(g));
        *g = GraphPattern::join_all(take(parts));
        self.enter()?;
        *levels += 1;
        Ok(())
    }

    /// The rest of a group from its first BIND or LATERAL (`first`) on, with the state of the
    /// checks of their scope ([`InScope`]). Before the first check that state holds nothing, so
    /// it starts here. Kept out of line, so that a group without BIND or LATERAL doesn't carry
    /// it.
    #[inline(never)]
    fn group_parts_scoped(
        &mut self,
        levels: &mut usize,
        group: Group,
        first: Element,
    ) -> ParseResult<GraphPattern> {
        let Group {
            mut parts,
            mut g,
            mut filters,
            mut open,
        } = group;
        let mut in_scope = InScope::default();
        let mut next = Some(first);
        loop {
            let element = match next.take() {
                Some(element) => element,
                None => {
                    if matches!(self.peek(), Some(b'}') | None) {
                        break;
                    }
                    self.graph_pattern_not_triples()?
                }
            };
            if !matches!(element, Element::Filter(_)) {
                open = false;
            }
            if !matches!(element, Element::Filter(_) | Element::Other(_)) {
                in_scope.enters(self, &parts)?;
                parts.insert(0, take(&mut g));
                g = GraphPattern::join_all(take(&mut parts));
                // A BIND right after another is one more binding of its `Extend`.
                let continued = matches!(element, Element::Bind(..))
                    && matches!(g, GraphPattern::Extend { .. });
                if !continued {
                    self.enter()?;
                    *levels += 1;
                }
            }
            match element {
                Element::Optional(p, expression) => {
                    in_scope.enters(self, std::slice::from_ref(&p))?;
                    g = GraphPattern::LeftJoin {
                        left: Box::new(g),
                        right: Box::new(p),
                        expression,
                    };
                }
                Element::Lateral(p) => {
                    let mut defined = HashSet::new();
                    defined_variables(&p, &mut defined);
                    if in_scope.binds(self, &g, |v| defined.contains(v), defined.iter().copied())? {
                        return Err(self.error(
                            "the right side of LATERAL assigns a variable already bound on its left",
                        ));
                    }
                    in_scope.enters(self, std::slice::from_ref(&p))?;
                    g = GraphPattern::Lateral {
                        left: Box::new(g),
                        right: Box::new(p),
                    };
                }
                Element::Minus(p) => {
                    g = GraphPattern::Minus {
                        left: Box::new(g),
                        right: Box::new(p),
                    };
                }
                Element::Bind(expression, variable) => {
                    if in_scope.binds(self, &g, |v| *v == variable, [&variable])? {
                        return Err(self.error(format!(
                            "BIND assigns {variable}, which the group already binds"
                        )));
                    }
                    in_scope.add(self, &variable)?;
                    g = take(&mut g).extend(variable, expression);
                }
                Element::Filter(expr) => filters.push(expr),
                Element::Other(p) => parts.push(p),
            }
            self.eat(".");
            if self.at_triples_start() {
                block(&mut parts, &mut open, self.triples_block()?);
            }
        }
        Ok(Group {
            parts,
            g,
            filters,
            open,
        }
        .end())
    }

    fn graph_pattern_not_triples(&mut self) -> ParseResult<Element> {
        if self.peek() == Some(b'{') {
            // The arms of a UNION: one n-ary node however many there are (ADR-0012).
            let mut arms = vec![self.group_graph_pattern()?];
            while self.keyword("UNION") {
                arms.push(self.group_graph_pattern()?);
            }
            return Ok(Element::Other(GraphPattern::union_all(arms)));
        }
        let word = self.peek_word();
        let element = match word.to_ascii_uppercase().as_str() {
            "OPTIONAL" => {
                self.keyword("OPTIONAL");
                match self.group_graph_pattern()? {
                    GraphPattern::Filter { expr, inner } => Element::Optional(*inner, Some(expr)),
                    p => Element::Optional(p, None),
                }
            }
            "LATERAL" if self.options.lateral => {
                self.keyword("LATERAL");
                Element::Lateral(self.group_graph_pattern()?)
            }
            "MINUS" => {
                self.keyword("MINUS");
                Element::Minus(self.group_graph_pattern()?)
            }
            "GRAPH" => {
                self.keyword("GRAPH");
                let name = self.var_or_iri()?;
                Element::Other(GraphPattern::Graph {
                    name,
                    inner: Box::new(self.group_graph_pattern()?),
                })
            }
            "SERVICE" => {
                self.keyword("SERVICE");
                let silent = self.keyword("SILENT");
                let name = self.var_or_iri()?;
                Element::Other(GraphPattern::Service {
                    name,
                    inner: Box::new(self.group_graph_pattern()?),
                    silent,
                })
            }
            "FILTER" => {
                self.keyword("FILTER");
                Element::Filter(self.constraint()?)
            }
            "BIND" => {
                self.keyword("BIND");
                self.expect("(")?;
                let expression = self.expression()?;
                self.expect_keyword("AS")?;
                let variable = self.variable()?;
                self.expect(")")?;
                Element::Bind(expression, variable)
            }
            "VALUES" => {
                self.keyword("VALUES");
                Element::Other(self.data_block()?)
            }
            _ => {
                return Err(self.expected(
                    "a triple pattern, '{', OPTIONAL, MINUS, GRAPH, SERVICE, FILTER, BIND, VALUES or '}'",
                ));
            }
        };
        Ok(element)
    }

    pub(super) fn var_or_iri(&mut self) -> ParseResult<NamedNodePattern> {
        if let Some(v) = self.try_variable()? {
            return Ok(v.into());
        }
        Ok(self.iri()?.into())
    }

    // --- Triples ----------------------------------------------------------------------

    /// Whether a triple pattern can start here.
    pub(super) fn at_triples_start(&mut self) -> bool {
        let Some(b) = self.peek() else { return false };
        match b {
            b'?' | b'$' => self.at_variable(),
            b'<' | b'"' | b'\'' | b'[' | b'(' | b':' => true,
            b'_' => self.byte_at(self.pos + 1) == Some(b':'),
            b'0'..=b'9' | b'.' | b'+' | b'-' => self.at_number(),
            _ => {
                self.at_prefixed_name()
                    || self.looking_at_keyword("true")
                    || self.looking_at_keyword("false")
            }
        }
    }

    /// `TriplesBlock`: triples (with paths) separated by `.`.
    fn triples_block(&mut self) -> ParseResult<Vec<TripleOrPath>> {
        let mut out = Vec::new();
        loop {
            self.triples_same_subject(true, &mut out)?;
            if !self.eat(".") || !self.at_triples_start() {
                return Ok(out);
            }
        }
    }

    /// `TriplesTemplate` (no paths): the triples of a template, separated by `.`.
    pub(super) fn triples_template(&mut self) -> ParseResult<Vec<TriplePattern>> {
        let mut out = Vec::new();
        self.template_statements(|_, _, t| {
            out.push(t);
            Ok(())
        })?;
        Ok(out)
    }

    /// `TriplesTemplate`, each triple handed to `each` with the offset of the statement
    /// that holds it (where its subject starts).
    pub(super) fn template_statements(
        &mut self,
        mut each: impl FnMut(&mut Self, usize, TriplePattern) -> ParseResult<()>,
    ) -> ParseResult<()> {
        let mut statement = Vec::new();
        loop {
            let at = self.peek_offset();
            self.triples_same_subject(false, &mut statement)?;
            for t in statement.drain(..) {
                // No paths without `paths`.
                if let TripleOrPath::Triple(t) = t {
                    each(self, at, t)?;
                }
            }
            if !self.eat(".") || !self.at_triples_start() {
                return Ok(());
            }
        }
    }

    /// `TriplesSameSubject(Path)`: a subject and its properties.
    fn triples_same_subject(
        &mut self,
        paths: bool,
        out: &mut Vec<TripleOrPath>,
    ) -> ParseResult<()> {
        let subject = self.graph_node(paths)?;
        // A subject that adds patterns of its own may stand without properties.
        let properties = self.property_list(paths, subject.patterns.is_empty())?;
        if properties.is_empty() {
            out.extend(subject.patterns);
            return Ok(());
        }
        self.add_properties(subject, properties, None, out)
    }

    /// The triples of `subject` and its properties; the last one takes the subject and
    /// each verb's last object its verb, without a copy. A path ends a basic graph pattern
    /// ([`block`]), so what an end adds stands before all of them up to its last path, or
    /// `aside` for the caller to put there: a search keeps its options after an object with a
    /// path in its `[ … ]`. The rest stands directly before the step that holds the end, where a
    /// search reads its lists.
    fn add_properties(
        &mut self,
        subject: Focused<TermPattern>,
        mut properties: PropertyList,
        mut aside: Option<&mut Vec<TripleOrPath>>,
        out: &mut Vec<TripleOrPath>,
    ) -> ParseResult<()> {
        let mut added = subject.patterns;
        let mut lift = |end: &mut Vec<TripleOrPath>| {
            let path = |p: &TripleOrPath| matches!(p, TripleOrPath::Path { .. });
            if let Some(last) = end.iter().rposition(path) {
                let before = aside.as_deref_mut().unwrap_or(&mut *out);
                before.extend(end.drain(..=last));
            }
        };
        lift(&mut added);
        for (_, objects) in &mut properties {
            objects.iter_mut().for_each(|o| lift(&mut o.patterns));
        }
        let mut subject = Some(subject.focus);
        let verbs = properties.len();
        for (i, (verb, objects)) in properties.into_iter().enumerate() {
            let mut verb = Some(verb);
            let count = objects.len();
            for (j, object) in objects.into_iter().enumerate() {
                let last_object = j + 1 == count;
                let s = if last_object && i + 1 == verbs {
                    subject.take()
                } else {
                    self.charge(subject.as_ref().map_or(0, term_bytes))?;
                    subject.clone()
                };
                let v = if last_object {
                    verb.take()
                } else {
                    self.charge(verb.as_ref().map_or(0, verb_bytes))?;
                    verb.clone()
                };
                if let (Some(s), Some(v)) = (s, v) {
                    let none = added.is_empty() && object.patterns.is_empty();
                    // One triple that holds both ends.
                    let one = matches!(&v, Verb::Path(PropertyPathExpression::NamedNode(_)))
                        && object.focus.reifiers.is_empty();
                    if none || one {
                        if !none {
                            out.append(&mut added);
                            out.extend(object.patterns);
                        }
                        self.add_triple_or_path(s, v, object.focus, out)?;
                        continue;
                    }
                    let at = out.len();
                    let some = |term: &TermPattern, patterns: Vec<_>| {
                        (!patterns.is_empty()).then(|| (term.clone(), patterns))
                    };
                    let ends = [
                        some(&object.focus.term, object.patterns),
                        some(&s, take(&mut added)),
                    ];
                    self.add_triple_or_path(s, v, object.focus, out)?;
                    // Always found: a triple or path holds both ends, a sequence's first step
                    // its subject and its last its object, an inverse them swapped.
                    let step = |term: &TermPattern| {
                        at + (out[at..].iter().position(|step| step.ends_at(term))).unwrap_or(0)
                    };
                    let mut added: Vec<(usize, Vec<TripleOrPath>)> = (ends.into_iter().flatten())
                        .map(|(term, patterns)| (step(&term), patterns))
                        .collect();
                    // The later step first, on one step the object's: the earlier ones' place holds.
                    added.sort_by_key(|(step, _)| std::cmp::Reverse(*step));
                    for (step, patterns) in added {
                        out.splice(step..step, patterns);
                    }
                }
            }
        }
        Ok(())
    }

    /// `PropertyList(Path)(NotEmpty)`: verbs and their objects, separated by `;`.
    fn property_list(&mut self, paths: bool, required: bool) -> ParseResult<PropertyList> {
        let mut list = PropertyList::new();
        if !required && !self.at_verb(paths) {
            return Ok(list);
        }
        loop {
            let verb = self.verb(paths)?;
            let mut objects = Vec::new();
            loop {
                objects.push(self.object(paths)?);
                if !self.eat(",") {
                    break;
                }
            }
            list.push((verb, objects));
            let mut separated = false;
            while self.eat(";") {
                separated = true;
            }
            if !separated || !self.at_verb(paths) {
                return Ok(list);
            }
        }
    }

    fn at_keyword_a(&mut self) -> bool {
        self.peek() == Some(b'a') && !self.byte_at(self.pos + 1).is_some_and(super::is_word_byte)
    }

    fn at_verb(&mut self, paths: bool) -> bool {
        match self.peek() {
            Some(b'?' | b'$') => self.at_variable(),
            Some(b'^' | b'!' | b'(') => paths,
            _ => self.at_keyword_a() || self.at_iri(),
        }
    }

    fn verb(&mut self, paths: bool) -> ParseResult<Verb> {
        if let Some(v) = self.try_variable()? {
            return Ok(Verb::Variable(v));
        }
        if paths {
            return Ok(Verb::Path(self.path()?));
        }
        Ok(Verb::Path(self.iri_or_a()?.into()))
    }

    /// An IRI or `a` (`rdf:type`).
    fn iri_or_a(&mut self) -> ParseResult<NamedNode> {
        if self.at_keyword_a() {
            self.pos += 1;
            return Ok(rdf::TYPE.into_owned());
        }
        match self.try_iri()? {
            Some(iri) => Ok(iri),
            None => Err(self.expected("a predicate (an IRI, 'a' or a variable)")),
        }
    }

    /// `Verb` of a triple term or reified triple: a variable, an IRI or `a`.
    fn simple_verb(&mut self) -> ParseResult<NamedNodePattern> {
        if let Some(v) = self.try_variable()? {
            return Ok(v.into());
        }
        Ok(self.iri_or_a()?.into())
    }

    /// `Object(Path)`: a node and its annotations.
    fn object(&mut self, paths: bool) -> ParseResult<Focused<ReifiedTerm>> {
        let node = self.graph_node(paths)?;
        let annotation = self.annotation(paths)?;
        let mut patterns = node.patterns;
        if !annotation.patterns.is_empty() {
            patterns.extend(annotation.patterns);
        }
        Ok(Focused {
            focus: ReifiedTerm {
                term: node.focus,
                reifiers: annotation.focus,
            },
            patterns,
        })
    }

    /// `GraphNode(Path)`.
    fn graph_node(&mut self, paths: bool) -> ParseResult<Focused<TermPattern>> {
        if self.at_reified_triple() {
            return self.reified_triple();
        }
        if self.at_triples_node() {
            return self.triples_node(paths);
        }
        Ok(self.var_or_term()?.into())
    }

    /// `[` with properties or `(` with members (not `[]` or `()`).
    fn at_triples_node(&mut self) -> bool {
        let Some(b) = self.peek() else { return false };
        if b != b'[' && b != b'(' {
            return false;
        }
        let save = self.pos;
        self.pos += 1;
        let empty = self.peek() == Some(if b == b'[' { b']' } else { b')' });
        self.pos = save;
        !empty
    }

    fn triples_node(&mut self, paths: bool) -> ParseResult<Focused<TermPattern>> {
        self.enter()?;
        let node = if self.eat("[") {
            let properties = self.property_list(paths, true)?;
            self.expect("]")?;
            let node = TermPattern::from(self.fresh_blank_node()?);
            let mut patterns = Vec::new();
            self.add_properties(node.clone().into(), properties, None, &mut patterns)?;
            Focused {
                focus: node,
                patterns,
            }
        } else {
            self.expect("(")?;
            let mut members = Vec::new();
            while self.peek() != Some(b')') {
                if self.at_end() {
                    return Err(self.expected("')'"));
                }
                members.push(self.graph_node(paths)?);
            }
            self.expect(")")?;
            // What the members add goes first, so that the list's own triples stay together.
            let (mut patterns, mut added) = (Vec::new(), Vec::new());
            let mut list = TermPattern::from(rdf::NIL.into_owned());
            for member in members.into_iter().rev() {
                let node = TermPattern::from(self.fresh_blank_node()?);
                patterns.push(TripleOrPath::Triple(TriplePattern::new(
                    node.clone(),
                    rdf::FIRST.into_owned(),
                    member.focus,
                )));
                patterns.push(TripleOrPath::Triple(TriplePattern::new(
                    node.clone(),
                    rdf::REST.into_owned(),
                    list,
                )));
                list = node;
                added.extend(member.patterns);
            }
            added.extend(patterns);
            Focused {
                focus: list,
                patterns: added,
            }
        };
        self.leave();
        Ok(node)
    }

    /// `VarOrTerm`: a variable, an IRI, a literal, a blank node, `()` or a triple term.
    fn var_or_term(&mut self) -> ParseResult<TermPattern> {
        match self.try_term_pattern()? {
            Some(term) => Ok(term),
            None => {
                Err(self.expected("a subject or object (a variable, IRI, literal or blank node)"))
            }
        }
    }

    fn try_term_pattern(&mut self) -> ParseResult<Option<TermPattern>> {
        if let Some(v) = self.try_variable()? {
            return Ok(Some(v.into()));
        }
        if self.looking_at("<<(") {
            return Ok(Some(self.triple_term()?.into()));
        }
        if let Some(iri) = self.try_iri()? {
            return Ok(Some(iri.into()));
        }
        if let Some(literal) = self.try_rdf_literal()? {
            return Ok(Some(literal.into()));
        }
        if self.at_number() {
            return Ok(Some(self.numeric_literal(true)?.into()));
        }
        if let Some(literal) = self.try_boolean() {
            return Ok(Some(literal.into()));
        }
        if let Some(node) = self.try_blank_node()? {
            return Ok(Some(node.into()));
        }
        if self.peek() == Some(b'(') {
            let save = self.pos;
            self.pos += 1;
            if self.eat(")") {
                return Ok(Some(rdf::NIL.into_owned().into()));
            }
            self.pos = save;
        }
        Ok(None)
    }

    // --- SPARQL 1.2: triple terms, reified triples, annotations ----------------------

    fn require_sparql_12(&mut self, what: &str) -> ParseResult<()> {
        if self.options.sparql_12 {
            Ok(())
        } else {
            Err(self.error(format!("{what} need SPARQL 1.2")))
        }
    }

    /// `<<` that starts a reified triple (not `<<(`).
    fn at_reified_triple(&mut self) -> bool {
        self.looking_at("<<") && !self.looking_at("<<(")
    }

    /// `<<( s p o )>>`.
    pub(super) fn triple_term(&mut self) -> ParseResult<TriplePattern> {
        self.require_sparql_12("triple terms")?;
        self.enter()?;
        self.expect("<<(")?;
        let subject = self.triple_term_part()?;
        let predicate = self.simple_verb()?;
        let object = self.triple_term_part()?;
        self.expect(")>>")?;
        self.leave();
        Ok(TriplePattern {
            subject,
            predicate,
            object,
        })
    }

    /// A part of a triple term. Patterns may hold any term in either position (a
    /// pattern with a literal or triple term as subject matches nothing); values and
    /// expressions may not (see `triple_term_data` and the expression parser).
    fn triple_term_part(&mut self) -> ParseResult<TermPattern> {
        if self.peek() == Some(b'(') {
            return Err(self.expected("a term of a triple term"));
        }
        self.var_or_term()
    }

    /// `<< s p o ~ r >>`: the reifier, which `rdf:reifies` the triple term.
    fn reified_triple(&mut self) -> ParseResult<Focused<TermPattern>> {
        self.require_sparql_12("reified triples")?;
        self.enter()?;
        self.expect("<<")?;
        let subject = self.reified_triple_part()?;
        let predicate = self.simple_verb()?;
        let object = self.reified_triple_part()?;
        let reifier = if self.looking_at("~") {
            self.reifier()?
        } else {
            self.fresh_blank_node()?.into()
        };
        self.expect(">>")?;
        self.leave();
        let mut patterns = vec![TripleOrPath::Triple(TriplePattern::new(
            reifier.clone(),
            rdf::REIFIES.into_owned(),
            TriplePattern {
                subject: subject.focus,
                predicate,
                object: object.focus,
            },
        ))];
        patterns.extend(subject.patterns);
        patterns.extend(object.patterns);
        Ok(Focused {
            focus: reifier,
            patterns,
        })
    }

    fn reified_triple_part(&mut self) -> ParseResult<Focused<TermPattern>> {
        if self.at_reified_triple() {
            return self.reified_triple();
        }
        if self.peek() == Some(b'(') {
            return Err(self.expected("a term of a reified triple"));
        }
        Ok(self.var_or_term()?.into())
    }

    /// `~` and an optional reifier (a variable, IRI or blank node; a fresh blank node if
    /// none).
    fn reifier(&mut self) -> ParseResult<TermPattern> {
        self.require_sparql_12("reifiers")?;
        self.expect("~")?;
        if let Some(v) = self.try_variable()? {
            return Ok(v.into());
        }
        if let Some(iri) = self.try_iri()? {
            return Ok(iri.into());
        }
        if let Some(node) = self.try_blank_node()? {
            return Ok(node.into());
        }
        Ok(self.fresh_blank_node()?.into())
    }

    /// `Annotation(Path)`: reifiers and `{| … |}` blocks after an object.
    fn annotation(&mut self, paths: bool) -> ParseResult<Focused<Vec<TermPattern>>> {
        let mut out = Focused::from(Vec::new());
        // One reifier may have several blocks: no path in a later one's brackets parts them.
        let mut aside = Vec::new();
        loop {
            let reifier = if self.looking_at("~") {
                self.reifier()?
            } else if self.looking_at("{|") {
                self.require_sparql_12("annotations")?;
                self.fresh_blank_node()?.into()
            } else {
                if !aside.is_empty() {
                    aside.append(&mut out.patterns);
                    out.patterns = aside;
                }
                return Ok(out);
            };
            if self.eat("{|") {
                // A block's objects may carry blocks of their own: a nesting level, as a
                // `[ … ]` is. Blocks side by side are this loop's siblings and add none.
                self.enter()?;
                let properties = self.property_list(paths, true)?;
                self.expect("|}")?;
                self.leave();
                let (subject, before) = (reifier.clone().into(), Some(&mut aside));
                self.add_properties(subject, properties, before, &mut out.patterns)?;
            }
            out.focus.push(reifier);
        }
    }

    // --- From the syntax to triple patterns and paths --------------------------------

    fn add_triple_or_path(
        &mut self,
        subject: TermPattern,
        verb: Verb,
        object: ReifiedTerm,
        out: &mut Vec<TripleOrPath>,
    ) -> ParseResult<()> {
        match verb {
            Verb::Variable(p) => match &self.options.path_variable {
                Some((variable, path)) if *variable == p => {
                    let path = path.clone();
                    self.add_path(subject, path, object, out)
                }
                _ => self.add_triple(subject, p.into(), object, out),
            },
            Verb::Path(path) => self.add_path(subject, path, object, out),
        }
    }

    /// A path in the predicate position: one step is a triple, `^` swaps the ends, `/`
    /// joins steps through a made variable (SPARQL 1.1 §18.2.2.4: a fresh node,
    /// [`crate::internal::path_variable`]); the rest stays a path.
    fn add_path(
        &mut self,
        subject: TermPattern,
        path: PropertyPathExpression,
        object: ReifiedTerm,
        out: &mut Vec<TripleOrPath>,
    ) -> ParseResult<()> {
        match path {
            PropertyPathExpression::NamedNode(p) => self.add_triple(subject, p.into(), object, out),
            PropertyPathExpression::Reverse(p) => self.add_path(
                object.term,
                *p,
                ReifiedTerm {
                    term: subject,
                    reifiers: object.reifiers,
                },
                out,
            ),
            PropertyPathExpression::Sequence(steps) => {
                if !object.reifiers.is_empty() {
                    return Err(self.error("a path of several steps can't be reified"));
                }
                // Step by step, a made variable between two: a loop, however long.
                let last = steps.len().saturating_sub(1);
                let mut from = subject;
                let mut end = Some(object.term);
                for (i, step) in steps.into_iter().enumerate() {
                    let to = match i == last {
                        true => end.take().expect("the last step ends at the object"),
                        false => {
                            let spelling = self.generated_name("b")?;
                            TermPattern::from(crate::internal::path_variable(&spelling))
                        }
                    };
                    self.add_path(
                        from,
                        step,
                        ReifiedTerm {
                            term: to.clone(),
                            reifiers: Vec::new(),
                        },
                        out,
                    )?;
                    from = to;
                }
                Ok(())
            }
            path => {
                if !object.reifiers.is_empty() {
                    return Err(self.error("a property path can't be reified"));
                }
                out.push(TripleOrPath::Path {
                    subject,
                    path,
                    object: object.term,
                });
                Ok(())
            }
        }
    }

    // --- Property paths ---------------------------------------------------------------

    /// `Path`: alternatives of sequences.
    fn path(&mut self) -> ParseResult<PropertyPathExpression> {
        let mut alternatives = vec![self.path_sequence()?];
        while self.eat("|") {
            alternatives.push(self.path_sequence()?);
        }
        Ok(PropertyPathExpression::alternative(alternatives))
    }

    fn path_sequence(&mut self) -> ParseResult<PropertyPathExpression> {
        let mut steps = vec![self.path_elt_or_inverse()?];
        while self.eat("/") {
            steps.push(self.path_elt_or_inverse()?);
        }
        Ok(PropertyPathExpression::sequence(steps))
    }

    fn path_elt_or_inverse(&mut self) -> ParseResult<PropertyPathExpression> {
        if self.eat("^") {
            return Ok(PropertyPathExpression::Reverse(Box::new(self.path_elt()?)));
        }
        self.path_elt()
    }

    fn path_elt(&mut self) -> ParseResult<PropertyPathExpression> {
        let primary = self.path_primary()?;
        Ok(match self.path_mod() {
            Some(b'*') => PropertyPathExpression::ZeroOrMore(Box::new(primary)),
            Some(b'+') => PropertyPathExpression::OneOrMore(Box::new(primary)),
            Some(b'?') => PropertyPathExpression::ZeroOrOne(Box::new(primary)),
            _ => primary,
        })
    }

    fn path_primary(&mut self) -> ParseResult<PropertyPathExpression> {
        if self.eat("!") {
            return self.negated_property_set();
        }
        if self.peek() == Some(b'(') {
            self.enter()?;
            self.pos += 1;
            let path = self.path()?;
            self.expect(")")?;
            self.leave();
            return Ok(path);
        }
        Ok(self.iri_or_a()?.into())
    }

    /// After `!`: one IRI (or `^IRI`), or `( … | … )`. Forward and inverse members
    /// become a negated set each, joined by `|` when both occur.
    fn negated_property_set(&mut self) -> ParseResult<PropertyPathExpression> {
        let mut forward = Vec::new();
        let mut inverse = Vec::new();
        let mut member = |p: &mut Self| -> ParseResult<()> {
            if p.eat("^") {
                inverse.push(p.iri_or_a()?);
            } else {
                forward.push(p.iri_or_a()?);
            }
            Ok(())
        };
        if self.eat("(") {
            if !self.eat(")") {
                loop {
                    member(self)?;
                    if !self.eat("|") {
                        break;
                    }
                }
                self.expect(")")?;
            }
        } else {
            member(self)?;
        }
        let reverse = |set| {
            PropertyPathExpression::Reverse(Box::new(PropertyPathExpression::NegatedPropertySet(
                set,
            )))
        };
        Ok(if inverse.is_empty() {
            PropertyPathExpression::NegatedPropertySet(forward)
        } else if forward.is_empty() {
            reverse(inverse)
        } else {
            PropertyPathExpression::Alternative(vec![
                PropertyPathExpression::NegatedPropertySet(forward),
                reverse(inverse),
            ])
        })
    }

    // --- Inline data ------------------------------------------------------------------

    /// `DataBlock` after `VALUES`.
    pub(super) fn data_block(&mut self) -> ParseResult<GraphPattern> {
        let start = self.peek_offset();
        if let Some(variable) = self.try_variable()? {
            self.expect("{")?;
            let mut bindings = Vec::new();
            while !self.eat("}") {
                bindings.push(vec![self.data_block_value()?]);
            }
            return Ok(GraphPattern::Values {
                variables: vec![variable],
                bindings,
            });
        }
        self.expect("(")?;
        let mut variables = Vec::new();
        let mut seen = VariableHashes::default();
        while !self.eat(")") {
            let variable = self.variable()?;
            if !seen.add(self, &variable)? && variables.contains(&variable) {
                return Err(self.error_at(start, format!("{variable} twice in VALUES")));
            }
            variables.push(variable);
        }
        self.expect("{")?;
        let mut bindings = Vec::new();
        while !self.eat("}") {
            let row_start = self.peek_offset();
            self.expect("(")?;
            let mut row = Vec::with_capacity(variables.len());
            while !self.eat(")") {
                row.push(self.data_block_value()?);
            }
            if row.len() != variables.len() {
                return Err(self.error_at(
                    row_start,
                    format!(
                        "a row of {} values for {} variables in VALUES",
                        row.len(),
                        variables.len()
                    ),
                ));
            }
            bindings.push(row);
        }
        Ok(GraphPattern::Values {
            variables,
            bindings,
        })
    }

    /// A value of `VALUES`, `None` for `UNDEF`.
    fn data_block_value(&mut self) -> ParseResult<Option<GroundTerm>> {
        if self.keyword("UNDEF") {
            return Ok(None);
        }
        Ok(Some(self.ground_term()?))
    }

    fn ground_term(&mut self) -> ParseResult<GroundTerm> {
        if self.looking_at("<<(") {
            return Ok(self.triple_term_data()?.into());
        }
        if let Some(iri) = self.try_iri()? {
            return Ok(iri.into());
        }
        if let Some(literal) = self.try_rdf_literal()? {
            return Ok(literal.into());
        }
        if self.at_number() {
            return Ok(self.numeric_literal(true)?.into());
        }
        if let Some(literal) = self.try_boolean() {
            return Ok(literal.into());
        }
        Err(self.expected("a value (an IRI, a literal or UNDEF)"))
    }

    /// `<<( s p o )>>` of constants.
    fn triple_term_data(&mut self) -> ParseResult<GroundTriple> {
        self.require_sparql_12("triple terms")?;
        self.enter()?;
        self.expect("<<(")?;
        let at = self.peek_offset();
        let subject = match self.ground_term()? {
            GroundTerm::NamedNode(n) => n,
            _ => return Err(self.error_at(at, "the subject of a triple term must be an IRI")),
        };
        let predicate = self.iri_or_a()?;
        let object = self.ground_term()?;
        self.expect(")>>")?;
        self.leave();
        Ok(GroundTriple {
            subject,
            predicate,
            object,
        })
    }

    /// The triple, and for each of its reifiers `reifier rdf:reifies <<( triple )>>`.
    fn add_triple(
        &self,
        subject: TermPattern,
        predicate: NamedNodePattern,
        object: ReifiedTerm,
        out: &mut Vec<TripleOrPath>,
    ) -> ParseResult<()> {
        let triple = TriplePattern {
            subject,
            predicate,
            object: object.term,
        };
        for reifier in object.reifiers {
            self.charge(size_of::<TriplePattern>() + triple_bytes(&triple))?;
            out.push(TripleOrPath::Triple(TriplePattern::new(
                reifier,
                rdf::REIFIES.into_owned(),
                triple.clone(),
            )));
        }
        out.push(TripleOrPath::Triple(triple));
        Ok(())
    }
}

/// What a copy of `term` holds beyond its slot.
pub(super) fn term_bytes(term: &TermPattern) -> usize {
    match term {
        TermPattern::NamedNode(n) => n.heap_bytes(),
        TermPattern::BlankNode(b) => b.heap_bytes(),
        TermPattern::Literal(l) => l.heap_bytes(),
        TermPattern::Variable(v) => v.as_str().len(),
        TermPattern::Triple(t) => size_of::<TriplePattern>() + triple_bytes(t),
    }
}

fn triple_bytes(triple: &TriplePattern) -> usize {
    let predicate = match &triple.predicate {
        NamedNodePattern::NamedNode(n) => n.heap_bytes(),
        NamedNodePattern::Variable(v) => v.as_str().len(),
    };
    term_bytes(&triple.subject) + predicate + term_bytes(&triple.object)
}

/// What a copy of `verb` holds beyond its slot.
fn verb_bytes(verb: &Verb) -> usize {
    fn path(p: &PropertyPathExpression) -> usize {
        use PropertyPathExpression as P;
        match p {
            P::NamedNode(n) => n.heap_bytes(),
            P::Reverse(p) | P::ZeroOrMore(p) | P::OneOrMore(p) | P::ZeroOrOne(p) => {
                size_of::<P>() + path(p)
            }
            P::Sequence(ps) | P::Alternative(ps) => {
                ps.iter().map(|p| size_of::<P>() + path(p)).sum()
            }
            P::NegatedPropertySet(ns) => ns
                .iter()
                .map(|n| size_of::<NamedNode>() + n.heap_bytes())
                .sum(),
        }
    }
    match verb {
        Verb::Variable(v) => v.as_str().len(),
        Verb::Path(p) => path(p),
    }
}

/// A triples block into `parts`: adjacent triples are one basic graph pattern (SPARQL 1.1
/// §18.2.2.5), which goes on from the last part if that is `open`; a path ends it.
fn block(parts: &mut Vec<GraphPattern>, open: &mut bool, patterns: Vec<TripleOrPath>) {
    for pattern in patterns {
        match pattern {
            TripleOrPath::Triple(t) => match parts.last_mut() {
                Some(GraphPattern::Bgp { patterns }) if *open => patterns.push(t),
                _ => {
                    parts.push(GraphPattern::Bgp { patterns: vec![t] });
                    *open = true;
                }
            },
            TripleOrPath::Path {
                subject,
                path,
                object,
            } => {
                parts.push(GraphPattern::Path {
                    subject,
                    path,
                    object,
                });
                *open = false;
            }
        }
    }
}

/// A group as it is read ([`Parser::group_parts`]).
#[derive(Default)]
struct Group {
    /// The parts joined since the last wrapping element.
    parts: Vec<GraphPattern>,
    /// The group up to the last wrapping element.
    g: GraphPattern,
    /// The group's filters, joined by `&&` as a balanced tree (as a chain of `&&` is).
    filters: Vec<Expression>,
    /// Whether the last of `parts` is a basic graph pattern that triples may continue: only
    /// FILTERs were read since.
    open: bool,
}

impl Group {
    /// The group at its end: `g` and the parts after it joined, under the group's filters.
    #[inline(always)]
    fn end(self) -> GraphPattern {
        let Self {
            mut parts,
            g,
            filters,
            ..
        } = self;
        parts.insert(0, g);
        let g = GraphPattern::join_all(parts);
        match Expression::balanced(filters, Expression::And) {
            Some(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(g),
            },
            None => g,
        }
    }
}

/// `Join`, dropping empty basic graph patterns ([`GraphPattern::join_all`]).
pub(super) fn new_join(left: GraphPattern, right: GraphPattern) -> GraphPattern {
    GraphPattern::join_all(vec![left, right])
}

/// The variables a pattern assigns with `AS`, `BIND` or `VALUES` (what `LATERAL` may not
/// assign again).
fn defined_variables<'p>(pattern: &'p GraphPattern, set: &mut HashSet<&'p Variable>) {
    match pattern {
        GraphPattern::Bgp { .. } | GraphPattern::Path { .. } => {}
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            for input in inputs {
                defined_variables(input, set);
            }
        }
        GraphPattern::LeftJoin { left, right, .. }
        | GraphPattern::Lateral { left, right }
        | GraphPattern::Minus { left, right } => {
            defined_variables(left, set);
            defined_variables(right, set);
        }
        GraphPattern::Extend { inner, bindings } => {
            set.extend(bindings.iter().map(|(variable, _)| variable));
            defined_variables(inner, set);
        }
        GraphPattern::Group {
            variables,
            aggregates,
            inner,
        } => {
            for (v, _) in aggregates {
                set.insert(v);
            }
            let mut inner_set = HashSet::new();
            defined_variables(inner, &mut inner_set);
            set.extend(variables.iter().filter(|v| inner_set.contains(v)));
        }
        GraphPattern::Values { variables, .. } => set.extend(variables),
        GraphPattern::Project { variables, inner } => {
            let mut inner_set = HashSet::new();
            defined_variables(inner, &mut inner_set);
            set.extend(variables.iter().filter(|v| inner_set.contains(v)));
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Service { inner, .. }
        | GraphPattern::Filter { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. } => defined_variables(inner, set),
    }
}

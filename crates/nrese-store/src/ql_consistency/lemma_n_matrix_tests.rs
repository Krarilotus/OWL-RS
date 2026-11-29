#[test]
fn lemma_n_baseline_matrix_and_flips() {
    let mut observed = Vec::new();
    const P: &str = r#"
        :A a owl:Class . :B a owl:Class . :C a owl:Class .
        :r a owl:ObjectProperty, owl:TransitiveProperty .
        :a a owl:NamedIndividual, :C ; :r :b . :b a owl:NamedIndividual, :B .
        [ a owl:Class ; owl:intersectionOf (
          [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :B ] :C
        ) ] rdfs:subClassOf :A ."#;
    const S: &str = ":s a owl:ObjectProperty .";
    const D: &str = ":d a owl:DatatypeProperty .";
    const E: &str = ":e a owl:DatatypeProperty .";
    let rows = [
        ("P", ""),
        ("L1", ":A rdfs:subClassOf owl:Nothing ."),
        (
            "L2",
            ":s a owl:ObjectProperty ; rdfs:subPropertyOf owl:bottomObjectProperty . :a :s :b .",
        ),
        (
            "L3",
            ":d a owl:DatatypeProperty ; rdfs:subPropertyOf owl:bottomDataProperty . :a :d \"x\" .",
        ),
        (
            "L4",
            ":A rdfs:subClassOf [ a owl:Class ; owl:complementOf :C ] .",
        ),
        (
            "L5",
            r#":d rdfs:range [ a rdfs:Datatype ; owl:datatypeComplementOf xsd:string ] . :a :d "x" ."#,
        ),
        ("L6", ":A owl:disjointWith :C ."),
        ("L7", ":U a owl:Class ; owl:disjointUnionOf (:A :C) ."),
        (
            "L8",
            ":t a owl:ObjectProperty ; rdfs:subPropertyOf :s ; owl:propertyDisjointWith :s . :a :t :b .",
        ),
        (
            "L9",
            r#":d rdfs:subPropertyOf :e ; owl:propertyDisjointWith :e . :a :d "x" ."#,
        ),
        (
            "L10",
            ":s a owl:IrreflexiveProperty . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:hasSelf true ] .",
        ),
        (
            "L11",
            ":s a owl:AsymmetricProperty, owl:SymmetricProperty . :a :s :b .",
        ),
        (
            "L12",
            "[] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :r ; owl:targetIndividual :b .",
        ),
        (
            "L13",
            r#":a :d "x" . [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :d ; owl:targetValue "x" ."#,
        ),
        ("L14", ":a owl:differentFrom :b ."),
        (
            "L15",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:maxCardinality "0"^^xsd:nonNegativeInteger ] . :a :s :b ."#,
        ),
        (
            "L16",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:minCardinality "2"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "L16g-max",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:maxCardinality "0"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "L16g-min",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:minCardinality "2"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "L17",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:qualifiedCardinality "2"^^xsd:nonNegativeInteger ; owl:onDataRange xsd:string ] ."#,
        ),
        ("L18", r#":d rdfs:range xsd:integer . :a :d "x" ."#),
        (
            "L19",
            r#":d rdfs:subPropertyOf :e . :e rdfs:range xsd:integer . :a :d "x" ."#,
        ),
        (
            "L20",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:allValuesFrom xsd:integer ] . :a :d "x" ."#,
        ),
        (
            "L21",
            r#":d rdfs:range xsd:integer . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:hasValue "x" ] ."#,
        ),
        (
            "L22",
            ":d rdfs:range xsd:string . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:integer ] .",
        ),
        ("L23", r#":d a owl:FunctionalProperty . :a :d "1", "2" ."#),
        (
            "L24",
            r#":d a owl:FunctionalProperty . :a :d "1" . :b :d "2" ."#,
        ),
        (
            "L25",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:maxCardinality "1"^^xsd:nonNegativeInteger ] . :a :d "1", "2" ."#,
        ),
        (
            "L26",
            r#":d rdfs:range xsd:string . :a :d "1000000000000000000000000000000000000000"^^xsd:integer ."#,
        ),
        ("L27", ":two a owl:ObjectProperty, owl:DatatypeProperty ."),
        (
            "L28",
            "<urn:test:root> a owl:Ontology ; owl:imports <urn:test:unread> .",
        ),
        ("L29", ""),
        ("L30", ":d rdfs:subPropertyOf owl:topDataProperty ."),
        (
            "L31",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ."#,
        ),
        (
            "L31v",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ."#,
        ),
        (
            "L32",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "2"^^xsd:integer ."#,
        ),
        (
            "L31-negative-twin",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer . [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :d ; owl:targetValue "1"^^xsd:integer ."#,
        ),
    ];
    let budget = Budget::unlimited();
    for (id, axioms) in rows {
        let snapshot = dataset([[P, S, D, E, axioms].join("\n")]);
        let mut unresolved = BTreeSet::new();
        if id == "L28" {
            let iri = NamedNodeRef::new_unchecked("urn:test:unread");
            unresolved.insert(snapshot.lookup(iri.into()).unwrap());
        }
        let binding = Binding {
            budget: &budget,
            unresolved: &unresolved,
            custom_rules: id == "L29",
        };
        let result = if matches!(id, "L26" | "L31v") {
            let (lexical, missing_membership) = if id == "L26" {
                (
                    "1000000000000000000000000000000000000000",
                    Some(Datatype::String),
                )
            } else {
                ("01", None)
            };
            let literal = Literal::new_typed_literal(
                lexical,
                NamedNode::new_unchecked(Datatype::Integer.iri()),
            );
            let term = snapshot.lookup(literal.as_ref().into()).unwrap().raw();
            let evidence = ValueWithMissingRead {
                term,
                missing_membership,
                missing_identity: id == "L31v",
            };
            decide_with_evidence(&snapshot, binding, &|| false, &evidence).unwrap()
        } else {
            decide(&snapshot, binding, &|| false).unwrap()
        };
        if let Decision::Singleton(bound) = &result.decision {
            assert!(singleton::replay::verifies(&snapshot, bound), "{id}");
        }
        observed.push((
            id,
            result.verdict(),
            format!("{:?}", result.omissions.causes),
        ));
    }
    for (id, xml) in [
        ("FS2RDF-propertychain-2-ar", include_str!("lemma-chain.rdf")),
        (
            "FS2RDF-propertychain-2-annotated-ar",
            include_str!("lemma-chain-annotated.rdf"),
        ),
    ] {
        let store = StoreService::new(StoreConfig::in_memory()).unwrap();
        let mut tx = store.engine().transaction();
        for quad in RdfParser::from_format(RdfFormat::RdfXml).for_reader(xml.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
        let snapshot = store.engine().snapshot();
        let result = decide(
            &snapshot,
            Binding {
                budget: &budget,
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        if let Decision::Singleton(bound) = &result.decision {
            assert!(singleton::replay::verifies(&snapshot, bound), "{id}");
        }
        observed.push((
            id,
            result.verdict(),
            format!("{:?}", result.omissions.causes),
        ));
    }

    let expected = include_str!("lemma_n_baseline.tsv").lines().skip(1);
    let mut expected_count = 0;
    let mut mismatches = Vec::new();
    for row in expected {
        expected_count += 1;
        let (name, expected) = row.split_once('\t').unwrap();
        let (baseline, causes) = expected.split_once('\t').unwrap();
        let target = if matches!(
            name,
            "P" | "L30"
                | "L31"
                | "FS2RDF-propertychain-2-ar"
                | "FS2RDF-propertychain-2-annotated-ar"
        ) {
            "Consistent"
        } else {
            baseline
        };
        let (_, verdict, actual) = observed.iter().find(|(id, _, _)| *id == name).unwrap();
        let verdict = format!("{verdict:?}");
        println!("LEMMA_N\t{name}\t{verdict}\t{actual}");
        if verdict != target || actual != causes {
            mismatches.push(format!(
                "{name}: got {verdict} {actual}, expected {target} {causes}"
            ));
        }
    }
    assert_eq!(expected_count, observed.len());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn baseline_matrix_and_flips() {
    let mut observed = Vec::new();
    let mut identity_values = Vec::new();
    const POSITIVE: &str = r#"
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
        ("positive_omissions", ""),
        ("empty_class", ":A rdfs:subClassOf owl:Nothing ."),
        (
            "bottom_object_subproperty",
            ":s a owl:ObjectProperty ; rdfs:subPropertyOf owl:bottomObjectProperty . :a :s :b .",
        ),
        (
            "bottom_data_subproperty",
            ":d a owl:DatatypeProperty ; rdfs:subPropertyOf owl:bottomDataProperty . :a :d \"x\" .",
        ),
        (
            "class_complement",
            ":A rdfs:subClassOf [ a owl:Class ; owl:complementOf :C ] .",
        ),
        (
            "data_complement",
            r#":d rdfs:range [ a rdfs:Datatype ; owl:datatypeComplementOf xsd:string ] . :a :d "x" ."#,
        ),
        ("disjoint_classes", ":A owl:disjointWith :C ."),
        (
            "disjoint_union",
            ":U a owl:Class ; owl:disjointUnionOf (:A :C) .",
        ),
        (
            "disjoint_object_subproperty",
            ":t a owl:ObjectProperty ; rdfs:subPropertyOf :s ; owl:propertyDisjointWith :s . :a :t :b .",
        ),
        (
            "disjoint_data_subproperty",
            r#":d rdfs:subPropertyOf :e ; owl:propertyDisjointWith :e . :a :d "x" ."#,
        ),
        (
            "irreflexive_self",
            ":s a owl:IrreflexiveProperty . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:hasSelf true ] .",
        ),
        (
            "asymmetric_symmetric_edge",
            ":s a owl:AsymmetricProperty, owl:SymmetricProperty . :a :s :b .",
        ),
        (
            "negative_object_assertion",
            "[] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :r ; owl:targetIndividual :b .",
        ),
        (
            "negative_data_assertion",
            r#":a :d "x" . [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :d ; owl:targetValue "x" ."#,
        ),
        ("different_individuals", ":a owl:differentFrom :b ."),
        (
            "zero_object_bound",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:maxCardinality "0"^^xsd:nonNegativeInteger ] . :a :s :b ."#,
        ),
        (
            "two_object_successors",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:minCardinality "2"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "zero_on_transitive_role",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:maxCardinality "0"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "minimum_on_transitive_role",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:minCardinality "2"^^xsd:nonNegativeInteger ] ."#,
        ),
        (
            "exactly_two_data_values",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:qualifiedCardinality "2"^^xsd:nonNegativeInteger ; owl:onDataRange xsd:string ] ."#,
        ),
        (
            "range_mismatch",
            r#":d rdfs:range xsd:integer . :a :d "x" ."#,
        ),
        (
            "inherited_range_mismatch",
            r#":d rdfs:subPropertyOf :e . :e rdfs:range xsd:integer . :a :d "x" ."#,
        ),
        (
            "universal_mismatch",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:allValuesFrom xsd:integer ] . :a :d "x" ."#,
        ),
        (
            "has_value_mismatch",
            r#":d rdfs:range xsd:integer . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:hasValue "x" ] ."#,
        ),
        (
            "existential_range_mismatch",
            ":d rdfs:range xsd:string . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:integer ] .",
        ),
        (
            "functional_property_two_values",
            r#":d a owl:FunctionalProperty . :a :d "1", "2" ."#,
        ),
        (
            "functional_property_distinct_subjects",
            r#":d a owl:FunctionalProperty . :a :d "1" . :b :d "2" ."#,
        ),
        (
            "qualified_data_bound",
            r#":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:maxCardinality "1"^^xsd:nonNegativeInteger ] . :a :d "1", "2" ."#,
        ),
        (
            "unavailable_membership",
            r#":d rdfs:range xsd:string . :a :d "1000000000000000000000000000000000000000"^^xsd:integer ."#,
        ),
        (
            "property_kind_conflict",
            ":two a owl:ObjectProperty, owl:DatatypeProperty .",
        ),
        (
            "unresolved_import",
            "<urn:test:root> a owl:Ontology ; owl:imports <urn:test:unread> .",
        ),
        ("custom_rules", ""),
        (
            "top_data_superproperty",
            ":d rdfs:subPropertyOf owl:topDataProperty .",
        ),
        (
            "functional_alias",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ."#,
        ),
        (
            "unavailable_alias_identity",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ."#,
        ),
        (
            "unavailable_alias_identity_with_difference",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty .
               :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ; owl:differentFrom :b ."#,
        ),
        (
            "functional_distinct_values",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :d a owl:FunctionalProperty . :a :q "01"^^xsd:integer ; :d "2"^^xsd:integer ."#,
        ),
        (
            "negative_alias_assertion",
            r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d . :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer . [] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :d ; owl:targetValue "1"^^xsd:integer ."#,
        ),
    ];
    let budget = Budget::unlimited();
    for (id, axioms) in rows {
        let snapshot = dataset([[POSITIVE, S, D, E, axioms].join("\n")]);
        collect_identity_values(&snapshot, &mut identity_values);
        let mut unresolved = BTreeSet::new();
        if id == "unresolved_import" {
            let iri = NamedNodeRef::new_unchecked("urn:test:unread");
            unresolved.insert(snapshot.lookup(iri.into()).unwrap());
        }
        let binding = Binding {
            budget: &budget,
            unresolved: &unresolved,
            custom_rules: id == "custom_rules",
        };
        let missing_identity = matches!(
            id,
            "unavailable_alias_identity" | "unavailable_alias_identity_with_difference"
        );
        let result = if id == "unavailable_membership" || missing_identity {
            let (lexical, missing_membership) = if id == "unavailable_membership" {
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
                missing_identity,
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
        ("property_chain", include_str!("property-chain.rdf")),
        (
            "annotated_property_chain",
            include_str!("annotated-property-chain.rdf"),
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

    let numerics = dataset([SAME_NUMBER]);
    collect_identity_values(&numerics, &mut identity_values);
    assert_identity_keys(&identity_values);

    let expected = include_str!("singleton_matrix.tsv").lines().skip(1);
    let mut expected_count = 0;
    let mut mismatches = Vec::new();
    for row in expected {
        expected_count += 1;
        let (name, expected) = row.split_once('\t').unwrap();
        let (baseline, causes) = expected.split_once('\t').unwrap();
        let target = if matches!(
            name,
            "positive_omissions"
                | "top_data_superproperty"
                | "functional_alias"
                | "property_chain"
                | "annotated_property_chain"
        ) {
            "Consistent"
        } else {
            baseline
        };
        let (_, verdict, actual) = observed.iter().find(|(id, _, _)| *id == name).unwrap();
        let verdict = format!("{verdict:?}");
        println!("{name}\t{verdict}\t{actual}");
        if verdict != target || actual != causes {
            mismatches.push(format!(
                "{name}: got {verdict} {actual}, expected {target} {causes}"
            ));
        }
    }
    assert_eq!(expected_count, observed.len());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

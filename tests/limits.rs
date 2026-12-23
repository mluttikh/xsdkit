//! What a schema document may not do to the process loading it.

use xsdkit::*;

const XS: &str = "http://www.w3.org/2001/XMLSchema";

fn compile(xsd: String, max_depth: Option<u32>) -> Compilation {
    let b = SchemaSetBuilder::new().text(xsd, "mem://deep.xsd");
    match max_depth {
        Some(limit) => b.max_depth(limit),
        None => b,
    }
    .compile()
}

fn codes(c: &Compilation) -> Vec<&'static str> {
    c.diagnostics.errors().map(|d| d.code.as_str()).collect()
}

/// `levels` anonymous types, each inside the last: three elements deep per
/// level, and the deepest recursion the loader has.
fn nested_types(levels: usize) -> String {
    format!(
        r#"<xs:schema xmlns:xs="{XS}">{}{}</xs:schema>"#,
        r#"<xs:element name="e"><xs:complexType><xs:sequence>"#.repeat(levels),
        "</xs:sequence></xs:complexType></xs:element>".repeat(levels)
    )
}

/// Runs `f` where a debug build's recursion has room. The limit is sized for a
/// release build; unoptimised, the loader spends several times the stack per
/// level, and a test thread has 2 MiB.
fn with_room<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("join")
}

/// Parsing recurses once per level of nesting, and so does the loader. A
/// schema nested a few thousand deep used to overflow the stack and abort the
/// process, which no caller can catch.
///
/// On an ordinary test thread, deliberately: refusing it before any recursion
/// starts is the thing under test.
#[test]
fn a_schema_nested_past_the_limit_is_refused_before_it_is_parsed() {
    assert_eq!(codes(&compile(nested_types(100_000), None)), ["XSD1001"]);

    let plain = format!(
        r#"<xs:schema xmlns:xs="{XS}"><xs:annotation><xs:appinfo>{}{}</xs:appinfo></xs:annotation></xs:schema>"#,
        "<a>".repeat(1_000_000),
        "</a>".repeat(1_000_000)
    );
    assert_eq!(codes(&compile(plain, None)), ["XSD1001"]);
}

#[test]
fn the_default_admits_realistic_nesting_and_the_limit_is_adjustable() {
    assert_eq!(DEFAULT_MAX_DEPTH, 256);
    // 80 levels of anonymous types is 241 elements deep, with the root.
    with_room(|| assert!(codes(&compile(nested_types(80), None)).is_empty()));
    // 90 is 271, past the default, and loads once the limit allows it.
    assert_eq!(codes(&compile(nested_types(90), None)), ["XSD1001"]);
    with_room(|| assert!(codes(&compile(nested_types(90), Some(300))).is_empty()));
    // And a lower limit refuses what the default would take.
    assert_eq!(codes(&compile(nested_types(10), Some(20))), ["XSD1001"]);
}

/// An entity's replacement text opens elements wherever it is referenced, so
/// markup in the internal subset counts toward the limit, or a document could
/// hide its depth there.
#[test]
fn nesting_an_entity_would_insert_counts_toward_the_limit() {
    let inner = "<a>".repeat(200) + &"</a>".repeat(200);
    let xsd = format!(
        r#"<!DOCTYPE xs:schema [<!ENTITY deep "{inner}">]><xs:schema xmlns:xs="{XS}"><xs:annotation><xs:appinfo>{}&deep;{}</xs:appinfo></xs:annotation></xs:schema>"#,
        "<b>".repeat(100),
        "</b>".repeat(100)
    );
    assert_eq!(codes(&compile(xsd, None)), ["XSD1001"]);
}

mod references {
    //! Schemas built to exhaust something.
    //!
    //! A schema is untrusted input. XML nesting is bounded before one is parsed,
    //! but references between components are not nesting: a chain of them is as
    //! long as its author likes, and one component naming another twice doubles
    //! the work at every link. Each case here either overflowed the stack, which
    //! aborts the process, or ran for longer than anyone would wait.
    //!
    //! Most of these assert little beyond finishing, because not finishing is the
    //! failure.

    use std::fmt::Write;
    use xsdkit::*;

    fn compile_as(body: &str, mode: Conformance) -> Compilation {
        SchemaSetBuilder::new()
            .conformance(mode)
            .text(
                format!(
                    r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{body}</xs:schema>"#
                ),
                "mem://limits.xsd",
            )
            .compile()
    }

    fn compile(body: &str) -> Compilation {
        compile_as(body, Conformance::Strict)
    }

    fn clean(body: &str) -> Schemas {
        compile(body)
            .into_result()
            .unwrap_or_else(|d| panic!("{d}"))
    }

    fn is_valid(s: &Schemas, xml: &str) -> bool {
        s.document_validator().validate(xml).is_valid()
    }

    fn reports(c: &Compilation, code: DiagCode, words: &str) {
        assert!(
            c.diagnostics
                .errors()
                .any(|e| e.code == code && e.message.contains(words)),
            "expected {code} saying {words:?}, got:\n{}",
            c.diagnostics
        );
    }

    /// `n` declarations, each built from its index and the one before it, written
    /// last first so that every one refers forward.
    fn derived_first(n: usize, first: &str, link: impl Fn(usize, usize) -> String) -> String {
        let mut out = String::new();
        for i in (1..n).rev() {
            out += &link(i, i - 1);
        }
        out + first
    }

    const LONG: usize = 2_000;

    #[test]
    fn a_long_chain_of_extensions_keeps_what_its_root_declares() {
        let s = clean(&format!(
            r#"{}<xs:element name="r" type="T{}"/>"#,
            derived_first(
                LONG,
                r#"<xs:complexType name="T0"><xs:attribute name="a" use="required"/>
                     <xs:anyAttribute namespace="urn:x" processContents="lax"/></xs:complexType>"#,
                |i, p| format!(
                    r#"<xs:complexType name="T{i}"><xs:complexContent>
                         <xs:extension base="T{p}"/></xs:complexContent></xs:complexType>"#
                )
            ),
            LONG - 1
        ));
        assert!(is_valid(&s, r#"<r a="1" xmlns:x="urn:x" x:b="2"/>"#));
        assert!(!is_valid(&s, "<r/>"), "the attribute was lost on the way");
    }

    #[test]
    fn a_long_chain_of_simple_content_finds_its_simple_type() {
        let s = clean(&format!(
            r#"{}<xs:element name="r" type="T{}"/>"#,
            derived_first(
                LONG,
                r#"<xs:complexType name="T0"><xs:simpleContent>
                     <xs:extension base="xs:int"/></xs:simpleContent></xs:complexType>"#,
                |i, p| format!(
                    r#"<xs:complexType name="T{i}"><xs:simpleContent>
                         <xs:extension base="T{p}"/></xs:simpleContent></xs:complexType>"#
                )
            ),
            LONG - 1
        ));
        assert!(is_valid(&s, "<r>5</r>"));
        assert!(!is_valid(&s, "<r>x</r>"));
    }

    #[test]
    fn a_long_chain_of_attribute_groups_is_flattened() {
        let s = clean(&format!(
            r#"{}<xs:element name="r"><xs:complexType>
                 <xs:attributeGroup ref="G{}"/></xs:complexType></xs:element>"#,
            derived_first(
                LONG,
                r#"<xs:attributeGroup name="G0">
                     <xs:attribute name="a" use="required"/></xs:attributeGroup>"#,
                |i, p| format!(
                    r#"<xs:attributeGroup name="G{i}">
                         <xs:attributeGroup ref="G{p}"/></xs:attributeGroup>"#
                )
            ),
            LONG - 1
        ));
        assert!(is_valid(&s, r#"<r a="1"/>"#));
        assert!(!is_valid(&s, "<r/>"));
    }

    #[test]
    fn a_circular_attribute_group_is_still_reported() {
        let c = compile(
            r#"<xs:attributeGroup name="A"><xs:attributeGroup ref="B"/></xs:attributeGroup>
               <xs:attributeGroup name="B"><xs:attributeGroup ref="A"/></xs:attributeGroup>"#,
        );
        reports(&c, DiagCode::CircularDefinition, "references itself");
    }

    /// A chain of groups, each holding the next inside a sequence.
    fn groups(n: usize) -> String {
        let chain = derived_first(
            n,
            r#"<xs:group name="G0"><xs:sequence><xs:element name="a"/></xs:sequence></xs:group>"#,
            |i, p| {
                format!(
                    r#"<xs:group name="G{i}"><xs:sequence>
                         <xs:group ref="G{p}"/></xs:sequence></xs:group>"#
                )
            },
        );
        // A restriction as well: comparing two models follows references too.
        let top = n - 1;
        format!(
            r#"{chain}
               <xs:complexType name="B"><xs:group ref="G{top}"/></xs:complexType>
               <xs:complexType name="D"><xs:complexContent><xs:restriction base="B">
                 <xs:group ref="G{top}"/></xs:restriction></xs:complexContent></xs:complexType>
               <xs:element name="r" type="D"/>"#
        )
    }

    #[test]
    fn groups_nest_as_deep_as_elements_may_and_no_deeper() {
        let s = clean(&groups(250));
        assert!(is_valid(&s, "<r><a/></r>"));
        assert!(!is_valid(&s, "<r/>"));

        reports(
            &compile(&groups(LONG)),
            DiagCode::Unsupported,
            "deeper than 256 levels",
        );
    }

    /// *Model Group Correct* forbids a group that reaches itself. Nothing said so,
    /// and comparing a restriction against one never came back.
    #[test]
    fn a_circular_model_group_is_reported() {
        let c = compile(
            r#"<xs:group name="G"><xs:sequence><xs:element name="a"/>
                 <xs:group ref="G" minOccurs="0"/></xs:sequence></xs:group>
               <xs:complexType name="B"><xs:group ref="G"/></xs:complexType>
               <xs:complexType name="D"><xs:complexContent><xs:restriction base="B">
                 <xs:group ref="G"/></xs:restriction></xs:complexContent></xs:complexType>"#,
        );
        reports(&c, DiagCode::CircularDefinition, "`G` contains itself");

        // Every group naming every other: a walk that only refuses to revisit
        // what it is inside of takes them in every order there is.
        let n = 14;
        let mut all = String::new();
        for i in 0..n {
            write!(all, r#"<xs:group name="G{i}"><xs:sequence>"#).unwrap();
            for j in (0..n).filter(|j| *j != i) {
                write!(all, r#"<xs:group ref="G{j}"/>"#).unwrap();
            }
            all += "</xs:sequence></xs:group>";
        }
        all += r#"<xs:element name="r"><xs:complexType><xs:group ref="G0"/></xs:complexType></xs:element>"#;
        reports(&compile(&all), DiagCode::CircularDefinition, "itself");
    }

    /// An element whose type holds the group it sits in is recursion through a
    /// *type*, which is how every tree-shaped schema is written.
    #[test]
    fn a_group_may_recur_through_an_elements_type() {
        let s = clean(
            r#"<xs:group name="G"><xs:sequence>
                 <xs:element name="n" minOccurs="0"><xs:complexType>
                   <xs:group ref="G"/></xs:complexType></xs:element>
               </xs:sequence></xs:group>
               <xs:element name="r"><xs:complexType><xs:group ref="G"/></xs:complexType></xs:element>"#,
        );
        assert!(is_valid(&s, "<r><n><n><n/></n></n></r>"));
    }

    /// Two references to one group are fine; it is thirty doublings that are not.
    #[test]
    fn a_group_that_doubles_at_every_level_is_refused() {
        let double = |n| {
            derived_first(
                n,
                r#"<xs:group name="G0"><xs:sequence/></xs:group>"#,
                |i, p| {
                    format!(
                        r#"<xs:group name="G{i}"><xs:sequence><xs:group ref="G{p}"/>
                             <xs:group ref="G{p}"/></xs:sequence></xs:group>"#
                    )
                },
            ) + &format!(
                r#"<xs:element name="r"><xs:complexType><xs:group ref="G{}"/>
                   </xs:complexType></xs:element>"#,
                n - 1
            )
        };
        clean(&double(8));
        reports(&compile(&double(40)), DiagCode::Unsupported, "particles");
    }

    /// Sixty-four copies a level of nothing at all.
    #[test]
    fn repeating_an_empty_group_costs_nothing() {
        let s = clean(&format!(
            r#"<xs:element name="r"><xs:complexType>{}{}</xs:complexType></xs:element>"#,
            r#"<xs:sequence maxOccurs="64">"#.repeat(40),
            "</xs:sequence>".repeat(40)
        ));
        assert!(is_valid(&s, "<r/>"));
        assert!(!is_valid(&s, "<r><a/></r>"));
    }

    #[test]
    fn unions_that_share_members_are_tried_once_each() {
        let s = clean(&format!(
            r#"{}<xs:element name="r" type="U39"/>"#,
            derived_first(
                40,
                r#"<xs:simpleType name="U0"><xs:union memberTypes="xs:int xs:date"/></xs:simpleType>"#,
                |i, p| format!(
                    r#"<xs:simpleType name="U{i}"><xs:union memberTypes="U{p} U{p}"/></xs:simpleType>"#
                )
            )
        ));
        assert!(is_valid(&s, "<r>5</r>"));
        assert!(is_valid(&s, "<r>2024-02-29</r>"));
        assert!(!is_valid(&s, "<r>x</r>"));
    }

    /// Checking an enumeration literal means checking it against the members,
    /// whose own enumerations then check theirs.
    #[test]
    fn enumerations_on_nested_unions_are_parsed_once() {
        let s = clean(&format!(
            r#"{}<xs:element name="r" type="U39"/>"#,
            derived_first(
                40,
                r#"<xs:simpleType name="U0"><xs:restriction base="xs:string"/></xs:simpleType>"#,
                |i, p| format!(
                    r#"<xs:simpleType name="V{i}"><xs:union memberTypes="U{p}"/></xs:simpleType>
                       <xs:simpleType name="U{i}"><xs:restriction base="V{i}">
                         <xs:enumeration value="y"/><xs:enumeration value="x"/>
                       </xs:restriction></xs:simpleType>"#
                )
            )
        ));
        assert!(is_valid(&s, "<r>x</r>"));
        assert!(!is_valid(&s, "<r>z</r>"));
    }

    /// Having been tried is only an answer for a member that refused. Here `I`
    /// takes the value, the union around it does not, and `I` is asked again.
    #[test]
    fn a_member_that_took_the_value_may_be_asked_again() {
        let s = clean(
            r#"<xs:simpleType name="I"><xs:union memberTypes="xs:int"/></xs:simpleType>
               <xs:simpleType name="V"><xs:union memberTypes="I"/></xs:simpleType>
               <xs:simpleType name="Small"><xs:restriction base="V">
                 <xs:enumeration value="1"/></xs:restriction></xs:simpleType>
               <xs:simpleType name="U"><xs:union memberTypes="Small I"/></xs:simpleType>
               <xs:element name="r" type="U"/>"#,
        );
        assert!(is_valid(&s, "<r>1</r>"));
        assert!(is_valid(&s, "<r>5</r>"));
    }

    /// `Lax` keeps a type that contains itself, so checking against one has to
    /// come to an end — and find the members that are not circular.
    #[test]
    fn a_type_that_contains_itself_can_still_be_checked_under_lax() {
        let r = r#"<xs:element name="r" type="U"/>"#;
        for (body, five) in [
            (
                r#"<xs:simpleType name="U"><xs:union memberTypes="U U"/></xs:simpleType>"#,
                false,
            ),
            (
                r#"<xs:simpleType name="U"><xs:union memberTypes="U xs:int U"/></xs:simpleType>"#,
                true,
            ),
            (
                r#"<xs:simpleType name="L"><xs:list itemType="U"/></xs:simpleType>
                   <xs:simpleType name="U"><xs:union memberTypes="L L"/></xs:simpleType>"#,
                false,
            ),
        ] {
            let c = compile_as(&format!("{body}{r}"), Conformance::Lax);
            assert_eq!(is_valid(&c.schemas, "<r>5</r>"), five, "{body}");
            assert!(!is_valid(&c.schemas, "<r>x</r>"), "{body}");
        }
    }

    /// Which member an identifier belongs to is looked for inside unions too,
    /// and that search has to end as well.
    #[test]
    fn an_identifier_in_a_union_that_contains_itself_is_looked_for_once() {
        let body = r#"<xs:simpleType name="U"><xs:union memberTypes="U V xs:IDREF"/></xs:simpleType>
                      <xs:simpleType name="V"><xs:union memberTypes="U xs:int"/></xs:simpleType>
                      <xs:element name="r" type="U"/>"#;
        let c = compile_as(body, Conformance::Lax);
        is_valid(&c.schemas, "<r>a</r>");
        assert!(is_valid(&c.schemas, "<r>5</r>"));
    }
}

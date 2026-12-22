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

    /// `n` declarations, each built from its index and the one before it, written
    /// last first so that every one refers forward.
    fn derived_first(n: usize, first: &str, link: impl Fn(usize, usize) -> String) -> String {
        let mut out = String::new();
        for i in (1..n).rev() {
            out += &link(i, i - 1);
        }
        out + first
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
}

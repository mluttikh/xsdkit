//! Facets that are not legal facets for the type they constrain.
//!
//! These are *schema* errors, not document errors: nothing an instance could
//! say would make `length` mean something on a duration.

use xsdkit::diagnostics::DiagCode;
use xsdkit::*;

const NS: &str = "urn:example";

fn schema(body: &str) -> String {
    format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                      xmlns:tns="{NS}" targetNamespace="{NS}"
                      elementFormDefault="qualified">{body}</xs:schema>"#
    )
}

fn diags(body: &str) -> Diagnostics {
    SchemaSetBuilder::new()
        .version(Version::Xsd11)
        .text(schema(body), "mem://main.xsd")
        .compile()
        .diagnostics
}

/// The one code, and how many errors carry it.
fn count(body: &str, code: DiagCode) -> usize {
    diags(body).errors().filter(|d| d.code == code).count()
}

fn clean(body: &str) {
    let d = diags(body);
    assert!(!d.has_errors(), "expected a clean build, got:\n{d}");
}

// ---------------------------------------------------------------------------
// Applicable facets
// ---------------------------------------------------------------------------

/// The rule is about the *primitive*. `xs:yearMonthDuration` reads like
/// something with a length, but it derives from `xs:duration`, and no duration
/// admits `length`.
#[test]
fn length_is_not_a_facet_of_a_duration() {
    for base in ["xs:duration", "xs:yearMonthDuration", "xs:dayTimeDuration"] {
        let body = format!(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="{base}"><xs:length value="5"/></xs:restriction>
               </xs:simpleType>"#
        );
        assert_eq!(
            count(&body, DiagCode::FacetNotApplicable),
            1,
            "length on {base}"
        );
    }
}

#[test]
fn each_primitive_admits_only_its_own_facets() {
    // Bounds order a value space; a string has none.
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:string"><xs:maxInclusive value="m"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
    // Digit counts belong to decimal, not to every number.
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:double"><xs:fractionDigits value="2"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
    // explicitTimezone is for the date and time types.
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:int">
                   <xs:explicitTimezone value="required"/>
                 </xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
    // With two values, enumerating a boolean either says nothing or
    // contradicts the type.
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:boolean"><xs:enumeration value="true"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
}

#[test]
fn the_applicable_facets_are_still_accepted() {
    clean(
        r#"<xs:simpleType name="A">
             <xs:restriction base="xs:string"><xs:maxLength value="5"/></xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="B">
             <xs:restriction base="xs:decimal">
               <xs:totalDigits value="6"/><xs:fractionDigits value="2"/>
               <xs:minInclusive value="0"/>
             </xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="C">
             <xs:restriction base="xs:dateTime">
               <xs:explicitTimezone value="required"/>
             </xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="D">
             <xs:restriction base="xs:duration">
               <xs:maxInclusive value="P1Y"/>
             </xs:restriction>
           </xs:simpleType>"#,
    );
}

/// A list measures items, so it takes the length facets whatever its item type
/// is — including an item type that would refuse them itself.
#[test]
fn a_list_takes_length_even_when_its_item_type_would_not() {
    clean(
        r#"<xs:simpleType name="L">
             <xs:list itemType="xs:duration"/>
           </xs:simpleType>
           <xs:simpleType name="T">
             <xs:restriction base="tns:L"><xs:maxLength value="3"/></xs:restriction>
           </xs:simpleType>"#,
    );
    // But it still has no order to bound.
    assert_eq!(
        count(
            r#"<xs:simpleType name="L"><xs:list itemType="xs:int"/></xs:simpleType>
               <xs:simpleType name="T">
                 <xs:restriction base="tns:L"><xs:minInclusive value="1"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
}

/// A union has no lexical space of its own to measure and no single order to
/// bound; all it can do is name values and shapes.
#[test]
fn a_union_takes_only_pattern_and_enumeration() {
    clean(
        r#"<xs:simpleType name="U">
             <xs:union memberTypes="xs:int xs:date"/>
           </xs:simpleType>
           <xs:simpleType name="T">
             <xs:restriction base="tns:U"><xs:enumeration value="1"/></xs:restriction>
           </xs:simpleType>"#,
    );
    assert_eq!(
        count(
            r#"<xs:simpleType name="U"><xs:union memberTypes="xs:int xs:short"/></xs:simpleType>
               <xs:simpleType name="T">
                 <xs:restriction base="tns:U"><xs:maxInclusive value="9"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::FacetNotApplicable
        ),
        1
    );
}

// ---------------------------------------------------------------------------
// Facet values
// ---------------------------------------------------------------------------

/// A bound has to name a value of the type it bounds. `xs:dateTimeStamp`
/// requires a timezone, so a bound without one names no instant at all.
#[test]
fn a_bound_must_be_a_value_of_the_type_it_bounds() {
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:dateTimeStamp">
                   <xs:minInclusive value="2001-01-01T00:00:00+09:00"/>
                   <xs:maxInclusive value="2005-01-01T00:00:00"/>
                 </xs:restriction>
               </xs:simpleType>"#,
            DiagCode::InvalidFacetValue
        ),
        1,
        "only the bound without a timezone is wrong"
    );
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:int"><xs:maxInclusive value="ten"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::InvalidFacetValue
        ),
        1
    );
}

#[test]
fn an_enumerated_value_must_be_a_value_of_the_base() {
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:date">
                   <xs:enumeration value="2024-02-29"/>
                   <xs:enumeration value="2023-02-29"/>
                   <xs:enumeration value="not-a-date"/>
                 </xs:restriction>
               </xs:simpleType>"#,
            DiagCode::InvalidFacetValue
        ),
        2,
        "2023 is not a leap year, and the third is not a date at all"
    );
}

/// A QName's prefix means something only against the bindings in scope where
/// it was written, and those are not in the model. Checking one would mean
/// guessing, so these go unchecked rather than falsely rejected.
#[test]
fn qname_and_notation_facet_values_are_left_alone() {
    clean(
        r#"<xs:simpleType name="T">
             <xs:restriction base="xs:QName">
               <xs:enumeration value="tns:anything"/>
               <xs:enumeration value="bare"/>
             </xs:restriction>
           </xs:simpleType>"#,
    );
}

// ---------------------------------------------------------------------------
// Patterns that cannot be enforced
// ---------------------------------------------------------------------------
//
// A pattern that was not compiled used to be dropped in silence: the schema
// built clean, and the type accepted anything. `simple021` in the W3C suite
// is `[^]`, an empty class, and was accepted as a valid schema in both
// versions.

fn pattern_type(pattern: &str) -> String {
    format!(
        r#"<xs:simpleType name="T">
             <xs:restriction base="xs:string"><xs:pattern value="{pattern}"/></xs:restriction>
           </xs:simpleType>
           <xs:element name="e" type="tns:T"/>"#
    )
}

fn build_as(mode: Conformance, body: &str) -> Compilation {
    SchemaSetBuilder::new()
        .conformance(mode)
        .text(schema(body), "mem://main.xsd")
        .compile()
}

/// Not a regular expression at all is the schema's mistake, whatever the
/// conformance mode — the same as any other facet value it gets wrong.
#[test]
fn a_pattern_that_is_not_a_regular_expression_is_an_error() {
    for pattern in ["[^]", "[a-z", "\\q", "\\p{Greek}"] {
        for mode in [Conformance::Strict, Conformance::Lax] {
            let d = build_as(mode, &pattern_type(pattern)).diagnostics;
            assert!(
                d.errors()
                    .any(|e| e.code == DiagCode::InvalidFacetValue && e.message.contains(pattern)),
                "`{pattern}` under {mode:?}:\n{d}"
            );
        }
    }
}

/// A valid pattern the engine will not compile is this crate's limit, not
/// the schema's mistake, so it is `Unsupported`. Still an error by default —
/// the type would otherwise accept what its pattern forbids — and a warning
/// under `Conformance::Lax`.
#[test]
fn a_pattern_the_engine_refuses_is_reported_not_dropped() {
    let body = pattern_type("(a{1000}){1000}");
    let strict = build_as(Conformance::Strict, &body).diagnostics;
    assert!(
        strict
            .errors()
            .any(|e| e.code == DiagCode::Unsupported && e.message.contains("size limit")),
        "{strict}"
    );

    let lax = build_as(Conformance::Lax, &body);
    assert!(!lax.diagnostics.has_errors(), "{}", lax.diagnostics);
    assert!(
        lax.diagnostics
            .iter()
            .any(|d| d.code == DiagCode::Unsupported && d.severity == Severity::Warning),
        "{}",
        lax.diagnostics
    );
}

/// One bad pattern is one diagnostic, at the type that wrote it — not one for
/// every type that inherits it.
#[test]
fn a_bad_pattern_is_reported_once_where_it_is_declared() {
    let body = r#"<xs:simpleType name="Base">
                    <xs:restriction base="xs:string"><xs:pattern value="[^]"/></xs:restriction>
                  </xs:simpleType>
                  <xs:simpleType name="A"><xs:restriction base="tns:Base"/></xs:simpleType>
                  <xs:simpleType name="B"><xs:restriction base="tns:A"/></xs:simpleType>"#;
    assert_eq!(count(body, DiagCode::InvalidFacetValue), 1);
}

/// Steps that compile keep applying when another one does not. A single bad
/// step used to take every pattern on the type down with it.
#[test]
fn the_steps_that_compile_still_apply_beside_one_that_does_not() {
    let body = r#"<xs:simpleType name="Digits">
                    <xs:restriction base="xs:string"><xs:pattern value="[0-9]+"/></xs:restriction>
                  </xs:simpleType>
                  <xs:simpleType name="T">
                    <xs:restriction base="tns:Digits"><xs:pattern value="(a{1000}){1000}"/></xs:restriction>
                  </xs:simpleType>"#;
    let s = build_as(Conformance::Lax, body).schemas;
    let t = s.type_id(Some(NS), "T").expect("T");
    let v = s.value_validator();
    assert!(v.validate(t, "123").is_ok());
    assert!(
        v.validate(t, "abc").is_err(),
        "the base's pattern still applies"
    );
    assert_eq!(v.pattern_errors().len(), 1);
    assert_eq!(
        v.pattern_errors()[0].0,
        t,
        "reported against the type that wrote it"
    );
}

/// XSD 1.1 §G.4.2.4: a block name this build does not know is not an error.
/// The escape matches every character and the processor warns, which is what
/// keeps a schema written against a newer Unicode loading on an older one.
#[test]
fn an_unknown_block_is_a_warning_and_matches_everything() {
    let compiled = SchemaSetBuilder::new()
        .version(Version::Xsd11)
        .conformance(Conformance::Strict)
        .text(schema(&pattern_type("\\p{IsKlingon}+")), "mem://main.xsd")
        .compile();
    assert!(
        !compiled.diagnostics.has_errors(),
        "{}",
        compiled.diagnostics
    );
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning
                && d.code == DiagCode::InvalidFacetValue
                && d.message.contains("IsKlingon")),
        "{}",
        compiled.diagnostics
    );
    let s = compiled.schemas;
    let t = s.type_id(Some(NS), "T").expect("T");
    assert!(s.value_validator().validate(t, "anything at all").is_ok());
}

/// XSD 1.0 names its blocks, so a name outside the list is not a block escape
/// and the pattern is not a regular expression. The W3C suite's `reK88`
/// expects exactly that split between the versions.
#[test]
fn an_unknown_block_is_an_error_in_xsd_1_0() {
    let d = SchemaSetBuilder::new()
        .version(Version::Xsd10)
        .text(schema(&pattern_type("\\p{IsKlingon}+")), "mem://main.xsd")
        .compile()
        .diagnostics;
    assert!(
        d.errors()
            .any(|e| e.code == DiagCode::InvalidFacetValue && e.message.contains("IsKlingon")),
        "{d}"
    );
}

/// A block outside the 27 the table used to list. It failed to translate,
/// and the pattern went with it.
#[test]
fn every_unicode_block_is_enforced() {
    let compiled = build_as(
        Conformance::Strict,
        &pattern_type("\\p{IsCJKCompatibility}+"),
    );
    assert!(compiled.diagnostics.is_empty(), "{}", compiled.diagnostics);
    let s = compiled.schemas;
    let t = s.type_id(Some(NS), "T").expect("T");
    let v = s.value_validator();
    assert!(v.validate(t, "\u{3300}\u{33FF}").is_ok());
    assert!(v.validate(t, "abc").is_err());
}

/// Read back from a cache, a schema has no compiled patterns — a regular
/// expression has no wire form — and has to build them on first use rather
/// than check nothing.
#[cfg(feature = "serde")]
#[test]
fn patterns_survive_a_round_trip_through_serde() {
    let s = build_as(Conformance::Strict, &pattern_type("[0-9]{3}")).schemas;
    let bytes = postcard::to_allocvec(&s).expect("serialize");
    let back: Schemas = postcard::from_bytes(&bytes).expect("deserialize");
    let t = back.type_id(Some(NS), "T").expect("T");
    let v = back.value_validator();
    assert!(v.validate(t, "123").is_ok());
    assert!(v.validate(t, "12a").is_err());
}

// ---------------------------------------------------------------------------
// Facets that contradict each other
// ---------------------------------------------------------------------------

#[test]
fn facets_that_cannot_both_hold_are_rejected() {
    let cases = [
        // `length` fixes what the other two bound.
        r#"<xs:restriction base="xs:string">
             <xs:length value="3"/><xs:minLength value="3"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:string">
             <xs:length value="3"/><xs:maxLength value="9"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:string">
             <xs:minLength value="9"/><xs:maxLength value="3"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:int">
             <xs:minInclusive value="1"/><xs:minExclusive value="1"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:int">
             <xs:maxInclusive value="1"/><xs:maxExclusive value="1"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:decimal">
             <xs:totalDigits value="2"/><xs:fractionDigits value="5"/></xs:restriction>"#,
        r#"<xs:restriction base="xs:decimal"><xs:totalDigits value="0"/></xs:restriction>"#,
    ];
    for c in cases {
        let body = format!(r#"<xs:simpleType name="T">{c}</xs:simpleType>"#);
        assert_eq!(count(&body, DiagCode::ConflictingFacets), 1, "{c}");
    }
}

/// The pairs are only a contradiction on one step. Narrowing a range across
/// two restrictions is ordinary, and belongs to the derivation rules, which
/// are not implemented.
#[test]
fn narrowing_across_two_steps_is_not_a_conflict() {
    clean(
        r#"<xs:simpleType name="A">
             <xs:restriction base="xs:string"><xs:minLength value="1"/></xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="B">
             <xs:restriction base="tns:A"><xs:maxLength value="9"/></xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="C">
             <xs:restriction base="tns:B"><xs:length value="4"/></xs:restriction>
           </xs:simpleType>"#,
    );
}

// ---------------------------------------------------------------------------
// A restriction may only narrow
// ---------------------------------------------------------------------------

/// A bound that widens the one it inherits admits values the base rejects, so
/// the derived type is not a subset of its base.
#[test]
fn a_bound_may_not_widen_the_one_it_inherits() {
    let cases = [
        (
            r#"<xs:minInclusive value="10"/>"#,
            r#"<xs:minInclusive value="5"/>"#,
        ),
        (
            r#"<xs:maxInclusive value="10"/>"#,
            r#"<xs:maxInclusive value="50"/>"#,
        ),
        (
            r#"<xs:minExclusive value="10"/>"#,
            r#"<xs:minExclusive value="5"/>"#,
        ),
        (
            r#"<xs:maxExclusive value="10"/>"#,
            r#"<xs:maxExclusive value="50"/>"#,
        ),
    ];
    for (base, derived) in cases {
        let body = format!(
            r#"<xs:simpleType name="A">
                 <xs:restriction base="xs:int">{base}</xs:restriction>
               </xs:simpleType>
               <xs:simpleType name="B">
                 <xs:restriction base="tns:A">{derived}</xs:restriction>
               </xs:simpleType>"#
        );
        assert_eq!(count(&body, DiagCode::ConflictingFacets), 1, "{derived}");
    }
}

#[test]
fn narrowing_the_same_bound_is_fine() {
    clean(
        r#"<xs:simpleType name="A">
             <xs:restriction base="xs:int">
               <xs:minInclusive value="0"/><xs:maxInclusive value="100"/>
             </xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="B">
             <xs:restriction base="tns:A">
               <xs:minInclusive value="10"/><xs:maxInclusive value="90"/>
             </xs:restriction>
           </xs:simpleType>
           <xs:simpleType name="C">
             <xs:restriction base="tns:B"><xs:maxInclusive value="90"/></xs:restriction>
           </xs:simpleType>"#,
    );
}

/// Sizes and digit counts narrow the same way, and `length` fixes the size
/// outright — an inherited one it disagrees with is a contradiction, not a
/// widening.
#[test]
fn sizes_and_digit_counts_may_only_narrow() {
    let cases = [
        (
            r#"<xs:string"#,
            r#"<xs:minLength value="5"/>"#,
            r#"<xs:minLength value="2"/>"#,
        ),
        (
            r#"<xs:string"#,
            r#"<xs:maxLength value="5"/>"#,
            r#"<xs:maxLength value="9"/>"#,
        ),
        (
            r#"<xs:string"#,
            r#"<xs:length value="5"/>"#,
            r#"<xs:length value="4"/>"#,
        ),
        (
            r#"<xs:decimal"#,
            r#"<xs:totalDigits value="4"/>"#,
            r#"<xs:totalDigits value="8"/>"#,
        ),
        (
            r#"<xs:decimal"#,
            r#"<xs:fractionDigits value="1"/>"#,
            r#"<xs:fractionDigits value="3"/>"#,
        ),
    ];
    for (prim, base, derived) in cases {
        let body = format!(
            r#"<xs:simpleType name="A">
                 <xs:restriction base="{p}">{base}</xs:restriction>
               </xs:simpleType>
               <xs:simpleType name="B">
                 <xs:restriction base="tns:A">{derived}</xs:restriction>
               </xs:simpleType>"#,
            p = prim.trim_start_matches('<')
        );
        assert_eq!(count(&body, DiagCode::ConflictingFacets), 1, "{derived}");
    }
}

/// The narrowing rule alone misses a minimum raised above an *inherited*
/// maximum: nothing widened, and the type still accepts nothing. The composed
/// set is what catches it.
#[test]
fn the_composed_range_must_hold_something() {
    assert_eq!(
        count(
            r#"<xs:simpleType name="A">
                 <xs:restriction base="xs:int"><xs:maxInclusive value="10"/></xs:restriction>
               </xs:simpleType>
               <xs:simpleType name="B">
                 <xs:restriction base="tns:A"><xs:minInclusive value="20"/></xs:restriction>
               </xs:simpleType>"#,
            DiagCode::ConflictingFacets
        ),
        1
    );
    // Both bounds on one step, which is the ordinary way to get it wrong.
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:yearMonthDuration">
                   <xs:minInclusive value="P1Y10M"/>
                   <xs:maxInclusive value="P1Y1M"/>
                 </xs:restriction>
               </xs:simpleType>"#,
            DiagCode::ConflictingFacets
        ),
        1
    );
    // Equal bounds admit that one value — unless an end excludes it, and then
    // the type accepts nothing at all.
    clean(
        r#"<xs:simpleType name="T">
             <xs:restriction base="xs:int">
               <xs:minInclusive value="7"/><xs:maxInclusive value="7"/>
             </xs:restriction>
           </xs:simpleType>"#,
    );
    assert_eq!(
        count(
            r#"<xs:simpleType name="T">
                 <xs:restriction base="xs:yearMonthDuration">
                   <xs:minExclusive value="P1Y1M"/>
                   <xs:maxExclusive value="P1Y1M"/>
                 </xs:restriction>
               </xs:simpleType>"#,
            DiagCode::ConflictingFacets
        ),
        1
    );
}

/// A facet may be declared once per restriction step — including on a
/// `simpleContent` restriction, whose facets used to be read by nothing at
/// all and so could not collide.
#[test]
fn a_repeated_facet_under_simple_content_is_reported() {
    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                   xmlns:tns="urn:example" targetNamespace="urn:example">
        <xs:complexType name="Base">
          <xs:simpleContent><xs:extension base="xs:string"/></xs:simpleContent>
        </xs:complexType>
        <xs:complexType name="T">
          <xs:simpleContent>
            <xs:restriction base="tns:Base">
              <xs:maxLength value="2"/>
              <xs:maxLength value="2"/>
            </xs:restriction>
          </xs:simpleContent>
        </xs:complexType>
      </xs:schema>"#;
    let Compilation {
        schemas: _,
        diagnostics: d,
    } = SchemaSetBuilder::new()
        .text(xsd.to_string(), "mem://sc.xsd")
        .compile();
    assert!(
        d.errors().any(|e| e.code == DiagCode::ConflictingFacets),
        "expected a duplicate-facet report, got:\n{d}"
    );
}

/// XSD 1.1's `explicitTimezone`. A value with no timezone names a 28-hour
/// window rather than an instant, so a schema may insist on one — or refuse
/// it, for a value meant to be read locally.
#[test]
fn explicit_timezone_is_enforced() {
    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                   xmlns:tns="urn:example" targetNamespace="urn:example">
        <xs:simpleType name="Instant">
          <xs:restriction base="xs:dateTime">
            <xs:explicitTimezone value="required"/>
          </xs:restriction>
        </xs:simpleType>
        <xs:simpleType name="Local">
          <xs:restriction base="xs:date">
            <xs:explicitTimezone value="prohibited"/>
          </xs:restriction>
        </xs:simpleType>
        <xs:element name="r" type="tns:Instant"/>
        <xs:element name="p" type="tns:Local"/>
      </xs:schema>"#;
    let s = SchemaSetBuilder::new()
        .version(Version::Xsd11)
        .text(xsd.to_string(), "mem://tz.xsd")
        .compile()
        .into_result()
        .unwrap_or_else(|d| panic!("{d}"));
    let check = |xml: &str| s.document_validator().validate(xml).is_valid();

    assert!(check(r#"<r xmlns="urn:example">2001-01-01T00:00:00Z</r>"#));
    assert!(check(
        r#"<r xmlns="urn:example">2001-01-01T00:00:00+02:00</r>"#
    ));
    assert!(
        !check(r#"<r xmlns="urn:example">2001-01-01T00:00:00</r>"#),
        "`required` must reject a value with no timezone"
    );

    assert!(check(r#"<p xmlns="urn:example">2001-01-01</p>"#));
    assert!(
        !check(r#"<p xmlns="urn:example">2001-01-01Z</p>"#),
        "`prohibited` must reject a value that carries one"
    );
}

// ---------------------------------------------------------------------------
// What a restriction may do to the facets it inherits
// ---------------------------------------------------------------------------

/// `A` restricts `base` with one set of facets, and `B` restricts `A` with
/// another.
fn two_steps(base: &str, first: &str, second: &str) -> String {
    format!(
        r#"<xs:simpleType name="A"><xs:restriction base="{base}">{first}</xs:restriction></xs:simpleType>
           <xs:simpleType name="B"><xs:restriction base="tns:A">{second}</xs:restriction></xs:simpleType>"#
    )
}

/// `kind="value"`, as the element that declares it.
fn facet(f: &str) -> String {
    match f.split_once('=') {
        Some((kind, value)) => format!(r#"<xs:{kind} value={value}/>"#),
        None => String::new(),
    }
}

/// The comparison used to ask only about a bound of the same kind, so writing
/// the other kind got past it.
#[test]
fn a_bound_may_not_widen_one_of_the_other_kind() {
    for (first, second, narrows) in [
        (r#"minExclusive="10""#, r#"minInclusive="1""#, false),
        (r#"minExclusive="10""#, r#"minInclusive="10""#, false),
        (r#"minExclusive="10""#, r#"minInclusive="11""#, true),
        (r#"minInclusive="10""#, r#"minExclusive="9""#, false),
        (r#"minInclusive="10""#, r#"minExclusive="10""#, true),
        (r#"maxExclusive="10""#, r#"maxInclusive="10""#, false),
        (r#"maxExclusive="10""#, r#"maxInclusive="9""#, true),
        (r#"maxInclusive="10""#, r#"maxExclusive="11""#, false),
        (r#"maxInclusive="10""#, r#"maxExclusive="10""#, true),
    ] {
        let body = two_steps("xs:int", &facet(first), &facet(second));
        let found = count(&body, DiagCode::ConflictingFacets);
        assert_eq!(found, usize::from(!narrows), "{first} then {second}");
    }
}

/// `fixed="true"` was read by nothing at all.
#[test]
fn a_fixed_facet_may_be_repeated_and_not_changed() {
    for (base, first, second, kept) in [
        ("xs:string", r#"maxLength="5""#, r#"maxLength="5""#, true),
        ("xs:string", r#"maxLength="5""#, r#"maxLength="4""#, false),
        ("xs:string", r#"length="5""#, r#"length="5""#, true),
        (
            "xs:string",
            r#"whiteSpace="replace""#,
            r#"whiteSpace="collapse""#,
            false,
        ),
        (
            "xs:decimal",
            r#"totalDigits="5""#,
            r#"totalDigits="4""#,
            false,
        ),
        // One value, written two ways.
        (
            "xs:decimal",
            r#"minInclusive="5.0""#,
            r#"minInclusive="5""#,
            true,
        ),
        (
            "xs:decimal",
            r#"minInclusive="5.0""#,
            r#"minInclusive="6""#,
            false,
        ),
        (
            "xs:dateTime",
            r#"explicitTimezone="optional""#,
            r#"explicitTimezone="required""#,
            false,
        ),
    ] {
        let fixed = facet(first).replace("/>", r#" fixed=" 1 "/>"#);
        let found = count(
            &two_steps(base, &fixed, &facet(second)),
            DiagCode::ConflictingFacets,
        );
        assert_eq!(found, usize::from(!kept), "{first} then {second}");
        clean(&two_steps(base, &facet(first), &facet(first)));
    }

    // It holds for every type below, not only the next one.
    let body = two_steps(
        "xs:string",
        r#"<xs:maxLength value="5" fixed="true"/>"#,
        r#"<xs:minLength value="1"/>"#,
    ) + r#"<xs:simpleType name="C"><xs:restriction base="tns:B">
             <xs:maxLength value="4"/></xs:restriction></xs:simpleType>"#;
    assert_eq!(count(&body, DiagCode::ConflictingFacets), 1);
}

/// What a built-in type fixes without declaring a facet counts as inherited.
#[test]
fn whitespace_timezones_and_fractions_only_narrow() {
    for (base, facets, narrows) in [
        ("xs:string", r#"whiteSpace="preserve""#, true),
        ("xs:token", r#"whiteSpace="replace""#, false),
        ("xs:int", r#"whiteSpace="preserve""#, false),
        ("xs:int", r#"whiteSpace="collapse""#, true),
        ("xs:NMTOKENS", r#"whiteSpace="preserve""#, false),
        ("xs:int", r#"fractionDigits="0""#, true),
        ("xs:int", r#"fractionDigits="1""#, false),
        ("xs:dateTimeStamp", r#"explicitTimezone="required""#, true),
        ("xs:dateTimeStamp", r#"explicitTimezone="optional""#, false),
    ] {
        let body = two_steps(base, &facet(facets), "");
        let found = count(&body, DiagCode::ConflictingFacets);
        assert_eq!(found, usize::from(!narrows), "{base} with {facets}");
    }
    let body = two_steps(
        "xs:date",
        &facet(r#"explicitTimezone="prohibited""#),
        &facet(r#"explicitTimezone="optional""#),
    );
    assert_eq!(count(&body, DiagCode::ConflictingFacets), 1);
}

/// The datatypes of these attributes collapse whitespace.
#[test]
fn space_around_a_count_or_a_keyword_is_not_part_of_it() {
    for (base, facets) in [
        ("xs:string", r#"maxLength=" 5 ""#),
        ("xs:string", "minLength=\"\n1\t\""),
        ("xs:string", r#"whiteSpace=" collapse ""#),
        ("xs:decimal", r#"totalDigits=" 5 ""#),
        ("xs:decimal", r#"fractionDigits=" 1 ""#),
        ("xs:date", r#"explicitTimezone=" required ""#),
    ] {
        clean(&two_steps(base, &facet(facets), ""));
    }
    let body = two_steps("xs:string", &facet(r#"maxLength="5 5""#), "");
    assert_eq!(count(&body, DiagCode::InvalidAttributeValue), 1);
}

/// Whether each value is valid against `type B` of [`two_steps`].
fn accepts(body: &str, lexical: &str) -> bool {
    let c = SchemaSetBuilder::new()
        .version(Version::Xsd11)
        .text(schema(body), "mem://main.xsd")
        .compile();
    let s = c.into_result().unwrap_or_else(|d| panic!("{d}"));
    let ty = s.type_id(Some(NS), "B").expect("declared");
    s.value_validator().validate(ty, lexical).is_ok()
}

/// A bound asks for a value on one side of it. One that has no order against
/// it is on neither, and used to pass every bound.
#[test]
fn a_value_no_bound_can_be_compared_with_is_outside_it() {
    for (base, bound, value, within) in [
        (
            "xs:dateTime",
            r#"maxInclusive="2020-01-01T00:00:00Z""#,
            "2020-01-01T00:00:00",
            false,
        ),
        // Fourteen hours clear of it, so ordered after all.
        (
            "xs:dateTime",
            r#"maxInclusive="2020-01-01T00:00:00Z""#,
            "2019-12-31T00:00:00",
            true,
        ),
        ("xs:duration", r#"maxInclusive="P1M""#, "P30D", false),
        ("xs:duration", r#"maxInclusive="P1M""#, "P27D", true),
        ("xs:float", r#"minInclusive="0""#, "NaN", false),
        ("xs:float", r#"minInclusive="NaN""#, "NaN", true),
        ("xs:float", r#"minInclusive="NaN""#, "1", false),
        ("xs:float", r#"minExclusive="NaN""#, "NaN", false),
        // A literal only XSD 1.1 reads is a bound like any other.
        ("xs:gYear", r#"minInclusive="0000""#, "-0001", false),
        ("xs:gYear", r#"minInclusive="0000""#, "0001", true),
    ] {
        let body = two_steps(base, &facet(bound), "");
        assert_eq!(accepts(&body, value), within, "{value} under {bound}");
    }
}

/// An enumeration asks for a value equal *or identical*, and `NaN` is the
/// second without being the first.
#[test]
fn an_enumeration_can_list_nan() {
    let body = two_steps("xs:double", &facet(r#"enumeration="NaN""#), "");
    assert!(accepts(&body, "NaN"));
    assert!(!accepts(&body, "1"));
}

/// A pattern sees the value after whitespace has been dealt with: collapsed
/// for a list, and as the member that took the value has it for a union.
#[test]
fn a_pattern_on_a_list_or_a_union_sees_normalized_text() {
    let list = r#"<xs:simpleType name="A"><xs:list itemType="xs:int"/></xs:simpleType>
        <xs:simpleType name="B"><xs:restriction base="tns:A">
          <xs:pattern value="[0-9]+ [0-9]+"/></xs:restriction></xs:simpleType>"#;
    assert!(accepts(list, " 1\n  2 "));
    assert!(!accepts(list, "1 2 3"));

    let union = r#"<xs:simpleType name="A"><xs:union memberTypes="xs:int tns:S"/></xs:simpleType>
        <xs:simpleType name="S"><xs:union memberTypes="xs:date xs:string"/></xs:simpleType>
        <xs:simpleType name="B"><xs:restriction base="tns:A">
          <xs:pattern value="[0-9\-]+|[a-z]+"/></xs:restriction></xs:simpleType>"#;
    assert!(accepts(union, " 12 "), "xs:int collapses");
    assert!(
        accepts(union, " 2020-01-01 "),
        "so does xs:date, a union deeper"
    );
    assert!(accepts(union, "ab"));
    assert!(!accepts(union, " ab "), "xs:string keeps its spaces");
}

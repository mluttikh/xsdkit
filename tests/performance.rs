//! A guard on how loading scales, not on how fast it is.
//!
//! The loader builds a `Span` for every component, and a span needs a line
//! number. Asking the XML parser for one costs a scan from the start of the
//! document, so doing it per declaration is quadratic — a 1600-element schema
//! took 2.8 seconds before `LineIndex` turned the lookup into a binary search,
//! and 8 milliseconds after.
//!
//! The bound below is deliberately loose. It is not a benchmark: it exists so
//! that reintroducing a per-component rescan fails a test instead of quietly
//! making large schemas unusable.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use xsdkit::SchemaSetBuilder;

const XS: &str = "http://www.w3.org/2001/XMLSchema";

/// Held by each test here while it measures, so they take turns.
///
/// Tests in one binary run at once, and on a runner with three cores another
/// one's work showed up in a measurement of a millisecond as growth that was
/// not there. A test that failed has nothing to say about the next, so its
/// poisoning is ignored.
fn alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A schema with `n` complex types, each with two elements and an attribute,
/// and `n` global elements referring to them. Every one of those carries a
/// span, which is the point.
fn schema_with(n: usize) -> String {
    let mut s =
        format!(r#"<xs:schema xmlns:xs="{XS}" xmlns:tns="urn:scale" targetNamespace="urn:scale">"#);
    for i in 0..n {
        s.push_str(&format!(
            r#"<xs:complexType name="T{i}"><xs:sequence>
                 <xs:element name="a{i}" type="xs:string"/>
                 <xs:element name="b{i}" type="xs:int" minOccurs="0"/>
               </xs:sequence>
               <xs:attribute name="k{i}" type="xs:string"/>
             </xs:complexType>
             <xs:element name="e{i}" type="tns:T{i}"/>"#
        ));
    }
    s.push_str("</xs:schema>");
    s
}

fn load(src: &str) -> Duration {
    let start = Instant::now();
    let set = SchemaSetBuilder::new()
        .text(src, "urn:scale")
        .compile()
        .into_result()
        .expect("the generated schema must compile");
    let elapsed = start.elapsed();
    assert!(set.element_id(Some("urn:scale"), "e0").is_some());
    elapsed
}

#[test]
fn loading_a_large_schema_does_not_scale_quadratically() {
    let _turn = alone();
    // Warm up: the first load pays for lazily built built-in types.
    load(&schema_with(16));

    let small = schema_with(750);
    let large = schema_with(3000);

    // Take the best of three. A loaded CI machine inflates individual runs,
    // but it cannot make one run faster than the work it does.
    let best = |src: &str| (0..3).map(|_| load(src)).min().unwrap();
    let small = best(&small);
    let large = best(&large);

    // Four times the input. Linear says four times the time; quadratic says
    // sixteen. Eight leaves room for cache effects and a noisy machine while
    // still failing on a rescan.
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 8.0,
        "loading grew {ratio:.1}x for 4x the input ({small:?} -> {large:?}); \
         a per-component line scan is the usual cause"
    );

    // An absolute ceiling as well, so a uniformly slow loader is caught too.
    // A debug build does this in about 0.2 s; the quadratic version took 5 s
    // here and would grow with the schema.
    assert!(
        large < Duration::from_secs(20),
        "3000 declarations took {large:?}, which is far past anything reasonable"
    );
}

/// A document with `n` items, each on its own line so line numbers matter.
fn document_with(n: usize) -> String {
    let mut s = String::from("<report xmlns=\"urn:scale\">\n");
    for i in 0..n {
        s.push_str(&format!("  <item k=\"{i}\"><v>{i}</v></item>\n"));
    }
    s.push_str("</report>\n");
    s
}

#[test]
fn validating_a_large_document_does_not_scale_quadratically() {
    let _turn = alone();
    // The same mistake as the loader's, one layer down: every parse event
    // needs a line number for its span, and counting newlines from the start
    // of the document each time is quadratic in the document. A 1.8 MB
    // instance took over two minutes before the counter became a cursor, and
    // 60 ms after.
    let xsd = format!(
        r#"<xs:schema xmlns:xs="{XS}" xmlns:tns="urn:scale" targetNamespace="urn:scale"
                      elementFormDefault="qualified">
             <xs:element name="report">
               <xs:complexType><xs:sequence>
                 <xs:element name="item" maxOccurs="unbounded">
                   <xs:complexType>
                     <xs:sequence><xs:element name="v" type="xs:int"/></xs:sequence>
                     <xs:attribute name="k" type="xs:int"/>
                   </xs:complexType>
                 </xs:element>
               </xs:sequence></xs:complexType>
             </xs:element>
           </xs:schema>"#
    );
    let schemas = SchemaSetBuilder::new()
        .text(xsd, "urn:scale")
        .compile()
        .into_result()
        .expect("the generated schema must compile");

    let time = |doc: &str| {
        let start = Instant::now();
        let report = schemas.document_validator().validate(doc);
        let elapsed = start.elapsed();
        assert!(report.is_valid(), "{}", report.diagnostics);
        elapsed
    };

    let small = document_with(1_000);
    let large = document_with(4_000);
    time(&small); // warm up

    let best = |doc: &str| (0..3).map(|_| time(doc)).min().unwrap();
    let small = best(&small);
    let large = best(&large);

    // Four times the input. Linear says four; quadratic says sixteen.
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 8.0,
        "validating grew {ratio:.1}x for 4x the document ({small:?} -> {large:?}); \
         a per-event line scan is the usual cause"
    );
}

/// A schema with `n` pattern-restricted simple types, and one element that
/// uses none of them.
fn schema_with_patterns(n: usize) -> String {
    let mut s = format!(r#"<xs:schema xmlns:xs="{XS}">"#);
    for i in 0..n {
        s.push_str(&format!(
            r#"<xs:simpleType name="t{i}"><xs:restriction base="xs:string">
                 <xs:pattern value="[A-Z]{{2}}-[0-9]{{{}}}"/>
               </xs:restriction></xs:simpleType>"#,
            i % 9 + 1
        ));
    }
    s.push_str(r#"<xs:element name="root" type="xs:int"/></xs:schema>"#);
    s
}

#[test]
fn a_validation_does_not_pay_for_every_pattern_in_the_schema() {
    let _turn = alone();
    // Every validation builds a validator, and every validator used to compile
    // every pattern the schema declares: 20 ms a call against two thousand of
    // them, for a document of one element. Compiling once, with the schema,
    // makes the per-call cost independent of how many patterns it holds.
    let compile = |n: usize| {
        SchemaSetBuilder::new()
            .text(schema_with_patterns(n), "urn:scale")
            .compile()
            .into_result()
            .expect("the generated schema must compile")
    };
    let small = compile(200);
    let large = compile(800);

    let time = |s: &xsdkit::Schemas| {
        let start = Instant::now();
        for _ in 0..200 {
            let report = s.document_validator().validate("<root>1</root>");
            assert!(report.is_valid(), "{}", report.diagnostics);
        }
        start.elapsed()
    };
    time(&small); // warm up
    let best = |s: &xsdkit::Schemas| (0..10).map(|_| time(s)).min().unwrap();
    let small = best(&small);
    let large = best(&large);

    // Four times the patterns. Paying for them per call says four; paying
    // once, at compile time, says one.
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 2.5,
        "200 validations grew {ratio:.1}x for 4x the patterns ({small:?} -> {large:?}); \
         something is compiling the schema's patterns per call again"
    );
}

/// A content model `n` elements wide, as a repeated choice or as a sequence
/// of optional elements. Both are ordinary: a document-style vocabulary
/// offers hundreds of inline elements anywhere, and a data vocabulary lists
/// hundreds of optional fields.
fn wide_model(shape: &str, n: usize) -> String {
    let (open, close, occurs) = match shape {
        "choice" => (r#"<xs:choice maxOccurs="unbounded">"#, "</xs:choice>", ""),
        _ => ("<xs:sequence>", "</xs:sequence>", r#" minOccurs="0""#),
    };
    let mut s =
        format!(r#"<xs:schema xmlns:xs="{XS}"><xs:element name="root"><xs:complexType>{open}"#);
    for i in 0..n {
        s.push_str(&format!(
            r#"<xs:element name="e{i}" type="xs:string"{occurs}/>"#
        ));
    }
    s.push_str(&format!(
        "{close}</xs:complexType></xs:element></xs:schema>"
    ));
    s
}

#[test]
fn a_wide_content_model_does_not_compile_in_cubic_time() {
    let _turn = alone();
    // Both shapes have a state for every position with an edge to nearly
    // every other, so the automaton itself is quadratic in the width. The
    // UPA check compared every pair of a state's targets, and building the
    // automaton asked each follow row whether it already held an edge, and
    // each made the whole cubic: a thousand elements took 6.4 s as a
    // sequence and 19 s as a choice, in a release build.
    let compile = |src: &str| {
        let start = Instant::now();
        SchemaSetBuilder::new()
            .text(src, "urn:scale")
            .compile()
            .into_result()
            .expect("the generated schema must compile");
        start.elapsed()
    };
    for shape in ["choice", "optional sequence"] {
        compile(&wide_model(shape, 16)); // warm up
        let (small, large) = (wide_model(shape, 250), wide_model(shape, 1000));
        let best = |src: &str| (0..3).map(|_| compile(src)).min().unwrap();
        let (small, large) = (best(&small), best(&large));

        // Four times the width is sixteen times the edges. Quadratic says
        // sixteen; cubic says sixty-four.
        let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
        assert!(
            ratio < 32.0,
            "a {shape} grew {ratio:.1}x for 4x the width ({small:?} -> {large:?}); \
             the UPA check or automaton construction has gone cubic again"
        );
    }
}

/// `n` keys and a reference to each, the keys in groups of `per_box`. The
/// `keyref` is on the root and the `key` on the box, so every table is passed
/// up and merged with its siblings'.
fn keyed_document(n: usize, per_box: usize) -> String {
    let mut s = String::from("<doc>");
    for b in 0..n / per_box {
        s.push_str("<box>");
        for i in 0..per_box {
            s.push_str(&format!(r#"<item id="{}"/>"#, b * per_box + i));
        }
        s.push_str("</box>");
    }
    for i in 0..n {
        s.push_str(&format!(r#"<ref to="{i}.0"/>"#));
    }
    s.push_str("</doc>");
    s
}

#[test]
fn checking_keys_does_not_scale_quadratically() {
    let _turn = alone();
    // Each key was compared with every key before it, each reference with
    // every key, and each table with the one it was merged into: forty
    // thousand keys took four seconds.
    let xsd = format!(
        r#"<xs:schema xmlns:xs="{XS}">
             <xs:element name="doc">
               <xs:complexType><xs:sequence>
                 <xs:element name="box" maxOccurs="unbounded">
                   <xs:complexType><xs:sequence>
                     <xs:element name="item" maxOccurs="unbounded">
                       <xs:complexType><xs:attribute name="id" type="xs:integer"/></xs:complexType>
                     </xs:element>
                   </xs:sequence></xs:complexType>
                   <xs:key name="k"><xs:selector xpath="item"/><xs:field xpath="@id"/></xs:key>
                 </xs:element>
                 <xs:element name="ref" maxOccurs="unbounded">
                   <xs:complexType><xs:attribute name="to" type="xs:decimal"/></xs:complexType>
                 </xs:element>
               </xs:sequence></xs:complexType>
               <xs:keyref name="r" refer="k">
                 <xs:selector xpath="ref"/><xs:field xpath="@to"/>
               </xs:keyref>
             </xs:element>
           </xs:schema>"#
    );
    let schemas = SchemaSetBuilder::new()
        .text(xsd, "urn:scale")
        .compile()
        .into_result()
        .expect("the generated schema must compile");
    let time = |doc: &str| {
        let start = Instant::now();
        let report = schemas.document_validator().validate(doc);
        let elapsed = start.elapsed();
        assert!(report.is_valid(), "{}", report.diagnostics);
        elapsed
    };
    for (shape, boxes) in [("one table", 1), ("many tables", 500)] {
        let doc = |n: usize| keyed_document(n, n / boxes);
        let (small, large) = (doc(2_000), doc(8_000));
        time(&small); // warm up
        let best = |doc: &str| (0..3).map(|_| time(doc)).min().unwrap();
        let (small, large) = (best(&small), best(&large));

        // Four times the keys. Linear says four; quadratic says sixteen.
        let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
        assert!(
            ratio < 8.0,
            "{shape} grew {ratio:.1}x for 4x the keys ({small:?} -> {large:?}); \
             something is comparing keys pairwise again"
        );
    }
}

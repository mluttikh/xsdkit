//! `xs:key`, `xs:keyref` and `xs:unique`.
//!
//! The XPath these take is not XPath: XSD Part 1 Appendix I defines a
//! deliberately tiny subset — an optional `.//`, child steps, and an
//! attribute as a field's last step — so that a validator needs no engine.
//! These tests pin the subset and the value-space equality keys compare by.

use xsdkit::diagnostics::DiagCode;
use xsdkit::*;

const NS: &str = "urn:example";

fn schema(body: &str) -> Schemas {
    let xsd = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                      xmlns:tns="{NS}" targetNamespace="{NS}"
                      elementFormDefault="qualified">{body}</xs:schema>"#
    );
    SchemaSetBuilder::new()
        .text(xsd, "mem://idc.xsd")
        .compile()
        .into_result()
        .unwrap_or_else(|d| panic!("{d}"))
}

fn valid(s: &Schemas, xml: &str) {
    let d = s.document_validator().validate(xml).diagnostics;
    assert!(!d.has_errors(), "expected valid, got:\n{d}");
}

fn invalid(s: &Schemas, xml: &str, code: DiagCode) {
    let d = s.document_validator().validate(xml).diagnostics;
    assert!(
        d.errors().any(|e| e.code == code),
        "expected {code}, got:\n{d}"
    );
}

/// A catalogue with all three kinds of constraint over the same elements.
fn catalogue() -> Schemas {
    schema(
        r#"<xs:element name="cat">
             <xs:complexType><xs:sequence>
               <xs:element name="item" maxOccurs="unbounded">
                 <xs:complexType>
                   <xs:sequence><xs:element name="sku" type="xs:string"/></xs:sequence>
                   <xs:attribute name="id" type="xs:int"/>
                 </xs:complexType>
               </xs:element>
               <xs:element name="ref" minOccurs="0" maxOccurs="unbounded">
                 <xs:complexType><xs:attribute name="to" type="xs:int"/></xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:key name="k">
               <xs:selector xpath="tns:item"/><xs:field xpath="@id"/>
             </xs:key>
             <xs:keyref name="r" refer="tns:k">
               <xs:selector xpath="tns:ref"/><xs:field xpath="@to"/>
             </xs:keyref>
             <xs:unique name="u">
               <xs:selector xpath=".//tns:item"/><xs:field xpath="tns:sku"/>
             </xs:unique>
           </xs:element>"#,
    )
}

const OK: &str = r#"<cat xmlns="urn:example">
    <item id="1"><sku>a</sku></item>
    <item id="2"><sku>b</sku></item>
    <ref to="1"/></cat>"#;

#[test]
fn a_document_satisfying_every_constraint_validates() {
    valid(&catalogue(), OK);
}

#[test]
fn a_key_must_be_unique_among_the_nodes_it_covers() {
    invalid(
        &catalogue(),
        r#"<cat xmlns="urn:example">
             <item id="1"><sku>a</sku></item>
             <item id="1"><sku>b</sku></item></cat>"#,
        DiagCode::DuplicateKey,
    );
}

/// `xs:unique` and `xs:key` differ in one place: a key requires every field
/// to be present, and a unique simply has nothing to say about a node that
/// lacks one.
#[test]
fn a_key_requires_its_fields_and_a_unique_does_not() {
    invalid(
        &catalogue(),
        r#"<cat xmlns="urn:example"><item><sku>a</sku></item></cat>"#,
        DiagCode::MissingKeyField,
    );
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="n" maxOccurs="unbounded">
                 <xs:complexType><xs:attribute name="v" type="xs:string"/></xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:unique name="u"><xs:selector xpath="tns:n"/><xs:field xpath="@v"/></xs:unique>
           </xs:element>"#,
    );
    // Two nodes without the field are not two equal keys.
    valid(&s, r#"<doc xmlns="urn:example"><n/><n/></doc>"#);
    invalid(
        &s,
        r#"<doc xmlns="urn:example"><n v="x"/><n v="x"/></doc>"#,
        DiagCode::DuplicateKey,
    );
}

#[test]
fn a_keyref_must_match_a_key() {
    invalid(
        &catalogue(),
        r#"<cat xmlns="urn:example">
             <item id="1"><sku>a</sku></item>
             <ref to="9"/></cat>"#,
        DiagCode::UnresolvedKeyRef,
    );
}

/// A `unique` over `.//item` reaches items at any depth, which is the only
/// wildcard over depth the subset has.
#[test]
fn a_descendant_selector_reaches_any_depth() {
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="box" maxOccurs="unbounded">
                 <xs:complexType><xs:sequence>
                   <xs:element name="item" maxOccurs="unbounded">
                     <xs:complexType><xs:attribute name="id" type="xs:string"/></xs:complexType>
                   </xs:element>
                 </xs:sequence></xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:unique name="u">
               <xs:selector xpath=".//tns:item"/><xs:field xpath="@id"/>
             </xs:unique>
           </xs:element>"#,
    );
    valid(
        &s,
        r#"<doc xmlns="urn:example"><box><item id="a"/></box><box><item id="b"/></box></doc>"#,
    );
    // Two boxes, one duplicate between them.
    invalid(
        &s,
        r#"<doc xmlns="urn:example"><box><item id="a"/></box><box><item id="a"/></box></doc>"#,
        DiagCode::DuplicateKey,
    );
}

/// Keys compare in the *value* space. Two spellings of one instant are one
/// key, which text comparison could not see.
#[test]
fn keys_compare_as_values_not_as_text() {
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="target" type="xs:time"/>
               <xs:element name="equiv" type="xs:time" maxOccurs="unbounded"/>
             </xs:sequence></xs:complexType>
             <xs:key name="t"><xs:selector xpath="tns:target"/><xs:field xpath="."/></xs:key>
             <xs:keyref name="r" refer="tns:t">
               <xs:selector xpath="tns:equiv"/><xs:field xpath="."/>
             </xs:keyref>
           </xs:element>"#,
    );
    valid(
        &s,
        r#"<doc xmlns="urn:example">
             <target>02:00:00-05:00</target>
             <equiv>07:00:00Z</equiv></doc>"#,
    );
}

/// A one-item list and the value it holds are the same key, which is what
/// lets a list-valued `keyref` refer to an atomic key.
#[test]
fn a_singleton_list_equals_the_value_it_holds() {
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="para" maxOccurs="unbounded">
                 <xs:complexType>
                   <xs:attribute name="key" type="xs:Name" use="required"/>
                   <xs:attribute name="ref" type="tns:Names"/>
                 </xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:key name="k"><xs:selector xpath="tns:para"/><xs:field xpath="@key"/></xs:key>
             <xs:keyref name="r" refer="tns:k">
               <xs:selector xpath="tns:para"/><xs:field xpath="@ref"/>
             </xs:keyref>
           </xs:element>
           <xs:simpleType name="Names"><xs:list itemType="xs:Name"/></xs:simpleType>"#,
    );
    valid(
        &s,
        r#"<doc xmlns="urn:example">
             <para key="alpha"/><para key="beta" ref="alpha"/></doc>"#,
    );
}

/// An unprefixed name in one of these paths is in *no* namespace, whatever
/// the default declaration says — which is why XSD 1.1 added
/// `xpathDefaultNamespace` to override it.
#[test]
fn a_path_does_not_use_the_default_namespace() {
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="item" maxOccurs="unbounded">
                 <xs:complexType><xs:attribute name="id" type="xs:string"/></xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:unique name="u">
               <xs:selector xpath="tns:item"/><xs:field xpath="@id"/>
             </xs:unique>
           </xs:element>"#,
    );
    // The prefixed selector matches, so the duplicate is caught.
    invalid(
        &s,
        r#"<doc xmlns="urn:example"><item id="x"/><item id="x"/></doc>"#,
        DiagCode::DuplicateKey,
    );

    // The same selector written unprefixed names an element in *no*
    // namespace, which this document has none of, so it selects nothing and
    // the duplicate goes unnoticed.
    let bare = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="item" maxOccurs="unbounded">
                 <xs:complexType><xs:attribute name="id" type="xs:string"/></xs:complexType>
               </xs:element>
             </xs:sequence></xs:complexType>
             <xs:unique name="u">
               <xs:selector xpath="item"/><xs:field xpath="@id"/>
             </xs:unique>
           </xs:element>"#,
    );
    valid(
        &bare,
        r#"<doc xmlns="urn:example"><item id="x"/><item id="x"/></doc>"#,
    );
}

const KEY: &str = r#"<xs:key name="k">
      <xs:selector xpath="tns:item"/><xs:field xpath="@id"/></xs:key>"#;

/// `box` elements nest and hold `item`s and `ref`s; the constraints given go
/// on `doc` and on every `box`.
fn boxes(on_doc: &str, on_box: &str) -> Schemas {
    schema(&format!(
        r#"<xs:element name="doc">
             <xs:complexType><xs:choice minOccurs="0" maxOccurs="unbounded">
               <xs:element ref="tns:item"/><xs:element ref="tns:ref"/>
               <xs:element ref="tns:box"/>
             </xs:choice></xs:complexType>{on_doc}</xs:element>
           <xs:element name="box">
             <xs:complexType><xs:choice minOccurs="0" maxOccurs="unbounded">
               <xs:element ref="tns:item"/><xs:element ref="tns:ref"/>
               <xs:element ref="tns:box"/>
             </xs:choice></xs:complexType>{on_box}</xs:element>
           <xs:element name="item">
             <xs:complexType><xs:attribute name="id" type="xs:int"/></xs:complexType>
           </xs:element>
           <xs:element name="ref">
             <xs:complexType><xs:attribute name="to" type="xs:int"/></xs:complexType>
           </xs:element>"#
    ))
}

const REF: &str = r#"<xs:keyref name="r" refer="tns:k">
      <xs:selector xpath="tns:ref"/><xs:field xpath="@to"/></xs:keyref>"#;

fn doc(body: &str) -> String {
    format!(r#"<doc xmlns="urn:example">{body}</doc>"#)
}

/// Constraints on one element are a set. The key's table used to be dropped
/// before a `keyref` written ahead of it was settled, so every reference in a
/// valid document was reported.
#[test]
fn a_keyref_may_be_written_before_its_key() {
    for on_doc in [format!("{KEY}{REF}"), format!("{REF}{KEY}")] {
        let s = boxes(&on_doc, "");
        valid(&s, &doc(r#"<item id="1"/><ref to="1"/>"#));
        invalid(
            &s,
            &doc(r#"<item id="1"/><ref to="2"/>"#),
            DiagCode::UnresolvedKeyRef,
        );
    }
}

/// A key's table travels up to every ancestor of the element declaring it, so
/// a `keyref` out there sees it however deep the key was.
#[test]
fn a_keyref_sees_the_keys_of_its_descendants() {
    let s = boxes(REF, KEY);
    valid(&s, &doc(r#"<ref to="1"/><box><item id="1"/></box>"#));
    valid(
        &s,
        &doc(
            r#"<box><box><item id="1"/></box></box><box><item id="2"/></box>
                <ref to="1"/><ref to="2"/>"#,
        ),
    );
    invalid(
        &s,
        &doc(r#"<box><item id="1"/></box><ref to="2"/>"#),
        DiagCode::UnresolvedKeyRef,
    );
}

/// It does not travel down: a key on an ancestor is no table of this element.
#[test]
fn a_keyref_does_not_see_the_keys_of_its_ancestors() {
    let s = boxes(KEY, REF);
    invalid(
        &s,
        &doc(r#"<item id="1"/><box><ref to="1"/></box>"#),
        DiagCode::UnresolvedKeyRef,
    );
}

/// Two siblings may each hold the same key, since each is its own scope. Above
/// them the value names two nodes, so it names neither.
#[test]
fn a_key_two_children_share_identifies_nothing_above_them() {
    let s = boxes(REF, KEY);
    let twice = r#"<box><item id="1"/></box><box><item id="1"/></box>"#;
    valid(&s, &doc(twice));
    invalid(
        &s,
        &doc(&format!(r#"{twice}<ref to="1"/>"#)),
        DiagCode::UnresolvedKeyRef,
    );
    // A third does not bring it back.
    invalid(
        &s,
        &doc(&format!(r#"{twice}<box><item id="1"/></box><ref to="1"/>"#)),
        DiagCode::UnresolvedKeyRef,
    );
    // The clash is settled where the two meet: one level further up, only
    // what survived there arrives, and a lone key elsewhere still counts.
    valid(
        &s,
        &doc(&format!(
            r#"<box>{twice}</box><box><item id="1"/></box><ref to="1"/>"#
        )),
    );
}

/// An element's own keys win over any its children pass up.
#[test]
fn an_elements_own_key_wins_over_its_childrens() {
    let s = boxes("", &format!("{KEY}{REF}"));
    let children = r#"<box><item id="1"/></box><box><item id="1"/></box>"#;
    valid(
        &s,
        &doc(&format!(
            r#"<box><item id="1"/>{children}<ref to="1"/></box>"#
        )),
    );
    invalid(
        &s,
        &doc(&format!(r#"<box>{children}<ref to="1"/></box>"#)),
        DiagCode::UnresolvedKeyRef,
    );
}

/// `<doc>` of `<i>` elements keyed on `field`, each with attributes `a`, `b`
/// and `x:c` and any number of `<e>` children.
fn keyed_on(field: &str) -> Schemas {
    let other = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:x">
                     <xs:attribute name="c" type="xs:int"/></xs:schema>"#;
    let main = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:x="urn:x">
             <xs:import namespace="urn:x"/>
             <xs:element name="doc">
               <xs:complexType><xs:sequence>
                 <xs:element name="i" maxOccurs="unbounded"><xs:complexType>
                   <xs:sequence>
                     <xs:element name="e" type="xs:int" minOccurs="0" maxOccurs="unbounded"/>
                   </xs:sequence>
                   <xs:attribute name="a" type="xs:int"/>
                   <xs:attribute name="b" type="xs:int"/>
                   <xs:attribute ref="x:c"/>
                 </xs:complexType></xs:element>
               </xs:sequence></xs:complexType>
               <xs:key name="k"><xs:selector xpath="i"/><xs:field xpath="{field}"/></xs:key>
             </xs:element>
           </xs:schema>"#
    );
    SchemaSetBuilder::new()
        .text(other, "mem://x.xsd")
        .text(main, "mem://idc.xsd")
        .compile()
        .into_result()
        .unwrap_or_else(|d| panic!("{d}"))
}

/// Only the first alternative naming an attribute was ever looked for.
#[test]
fn every_alternative_of_a_field_is_tried() {
    let s = keyed_on("@a|@b");
    valid(&s, r#"<doc><i a="1"/><i b="2"/></doc>"#);
    invalid(
        &s,
        r#"<doc><i a="1"/><i b="1"/></doc>"#,
        DiagCode::DuplicateKey,
    );
    invalid(&s, r#"<doc><i/></doc>"#, DiagCode::MissingKeyField);

    let s = keyed_on("e|@a");
    valid(&s, r#"<doc><i a="1"/><i><e>2</e></i></doc>"#);
    invalid(
        &s,
        r#"<doc><i a="1"/><i><e>1</e></i></doc>"#,
        DiagCode::DuplicateKey,
    );
}

/// A field is one node or none. The first of several used to be the key.
#[test]
fn a_field_that_selects_two_nodes_is_an_error() {
    for (field, item) in [
        ("@a|@b", r#"<i a="1" b="2"/>"#),
        ("@*", r#"<i a="1" b="2"/>"#),
        ("e", "<i><e>1</e><e>2</e></i>"),
        ("e|@a", r#"<i a="1"><e>2</e></i>"#),
    ] {
        let xml = format!("<doc>{item}</doc>");
        invalid(&keyed_on(field), &xml, DiagCode::AmbiguousKeyField);
    }
    // Two alternatives that name one node select one node.
    valid(&keyed_on("@a|@*"), r#"<doc><i a="1"/></doc>"#);
}

/// `@x:*` is any attribute *in that namespace*, where it was read as `@*`.
#[test]
fn an_attribute_wildcard_in_a_field_keeps_to_its_namespace() {
    let s = keyed_on("@x:*");
    valid(
        &s,
        r#"<doc xmlns:x="urn:x"><i a="1" x:c="1"/><i a="1" x:c="2"/></doc>"#,
    );
    invalid(&s, r#"<doc><i a="1"/></doc>"#, DiagCode::MissingKeyField);
}

/// `NaN` equals nothing, itself included, but it is itself, and keys go by
/// either.
#[test]
fn nan_twice_is_a_duplicate() {
    let s = schema(
        r#"<xs:element name="doc">
             <xs:complexType><xs:sequence>
               <xs:element name="i" type="xs:double" maxOccurs="unbounded"/>
             </xs:sequence></xs:complexType>
             <xs:unique name="u"><xs:selector xpath="tns:i"/><xs:field xpath="."/></xs:unique>
           </xs:element>"#,
    );
    valid(&s, r#"<doc xmlns="urn:example"><i>NaN</i><i>0</i></doc>"#);
    invalid(
        &s,
        r#"<doc xmlns="urn:example"><i>NaN</i><i>NaN</i></doc>"#,
        DiagCode::DuplicateKey,
    );
}

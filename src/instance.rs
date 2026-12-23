//! Validating instance documents, in one streaming pass.
//!
//! `quick-xml` events in, diagnostics and a PSVI out. No DOM: a document may
//! be larger than memory, and the point of the content automata built in
//! [`crate::content`] is that validation needs only the current element
//! stack.
//!
//! # What the schema decides, and what the instance decides
//!
//! An element's declaration comes from the *enclosing content model*, so the
//! same name can be a different declaration in different places. On top of
//! that the instance gets two words of its own:
//!
//! - `xsi:type` replaces the declared type with any type derived from it.
//! - `xsi:nil="true"` says the element is present but valueless, which is not
//!   the same as being absent.
//!
//! # Not yet
//!
//! XSD 1.1 **assertions** need a whole subtree buffered and an XPath engine,
//! and are deliberately absent rather than half-done — see `DESIGN.md` §3.6.
//! Conditional type assignment is absent for the same reason.
//!
//! Identity constraints used to be listed here too; they are implemented, in
//! `src/identity.rs`, matched against the stack of open elements rather than
//! against a tree. `tests/conformance/spec-rules.tsv` is what noticed the
//! paragraph had outlived them.

use crate::content::ContentMatcher;
use crate::datatypes::WhiteSpace;
use crate::diagnostics::{DiagCode, Diagnostic, Diagnostics, Span};
use crate::identity::{Inherited, KeyTable};
use crate::model::*;
use crate::names::{PsviName, QName, XSI};
use crate::validate::{ValueValidator, chooses_member, nearest_builtin, union_members};
use crate::values::{Namespaces, Value};
use fxhash::{FxHashMap, FxHashSet};
use quick_xml::NsReader;
use quick_xml::escape::EscapeError;
use quick_xml::events::Event;
use quick_xml::events::attributes::AttrError;
use quick_xml::name::ResolveResult;
use std::borrow::Cow;
use std::ops::ControlFlow;

/// How deeply elements may nest in an instance document.
///
/// Validation keeps a stack of its own, so this is not about recursion. It is
/// about what reads the document: `quick-xml`'s namespace resolver counts
/// nesting in a `u16`, and past 65,535 levels it resolves prefixes against the
/// wrong scopes, so a valid document nested that deep was reported invalid.
/// The cap sits well below that, and low enough that a decoded tree's drop
/// glue, which does recurse, stays within a small stack.
pub const MAX_INSTANCE_DEPTH: usize = 10_000;

/// One element or attribute after validation: what the schema says it is.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum PsviEvent {
    StartElement {
        /// The element's expanded name. [`PsviName::Foreign`] for an element a
        /// wildcard admitted whose name appears nowhere in the schema — which
        /// cannot be a `QName`, because interning is impossible after
        /// compilation.
        name: PsviName,
        /// The declaration matched, absent under a `skip` wildcard or a `lax`
        /// one with nothing to match.
        declaration: Option<ElementId>,
        /// The type actually in force, after any `xsi:type` override.
        type_id: TypeId,
        /// Whether `xsi:type` chose that type rather than the declaration.
        type_from_instance: bool,
        /// Whether the element is nil: it says `xsi:nil="true"`, and its
        /// declaration is `nillable` with no `fixed` value. An `xsi:nil` the
        /// declaration does not allow is an error, and leaves this false.
        nil: bool,
        attributes: Vec<AttributePsvi>,
        line: u32,
    },
    /// Character content, typed when the element's type has a value space.
    Text {
        value: Option<Value>,
        type_id: TypeId,
        lexical: String,
        /// True when the element was empty and its declaration's `default`
        /// or `fixed` value supplied the content, as for an absent attribute.
        from_schema: bool,
        line: u32,
    },
    EndElement {
        /// The same name the matching [`PsviEvent::StartElement`] carried: a
        /// consumer folds the stream into a tree by pairing them.
        name: PsviName,
        declaration: Option<ElementId>,
        line: u32,
    },
}

#[derive(Clone, Debug)]
pub struct AttributePsvi {
    /// The attribute's expanded name. [`PsviName::Foreign`] for one a wildcard
    /// admitted under a name the schema never declared, which — as for an
    /// element — cannot be a `QName`.
    pub name: PsviName,
    pub declaration: Option<AttributeId>,
    pub value: Option<Value>,
    pub lexical: String,
    /// True when the document did not spell this attribute out and the
    /// schema supplied it from a `default` or `fixed` value.
    pub from_schema: bool,
}

/// The outcome of validating a document.
#[derive(Clone, Debug)]
pub struct ValidationReport {
    pub diagnostics: Diagnostics,
}

impl ValidationReport {
    pub fn is_valid(&self) -> bool {
        !self.diagnostics.has_errors()
    }
}

/// The name to hand a consumer: the interned one where there is one, and the
/// one the document spelled where there is not.
fn psvi_name(qname: Option<QName>, ns: &Option<String>, local: &str) -> PsviName {
    match qname {
        Some(q) => PsviName::Known(q),
        None => PsviName::Foreign {
            namespace: ns.clone(),
            local: local.to_string(),
        },
    }
}

/// One level of the element stack.
struct Frame<'a> {
    /// Which element this is, for attributing an `xs:ID` it carries.
    id_scope: u32,
    /// The stack key. For a name the schema never interned this is the
    /// *parent's* name, since interning is impossible after compilation — see
    /// where the frame is pushed.
    name: QName,
    /// The name to report to a consumer, which is [`PsviName::Foreign`]
    /// exactly when the schema never interned it. Kept apart from `name`
    /// because the stand-in above is a key and not an answer, and a
    /// `StartElement` that says one name must be closed by an `EndElement`
    /// that says the same.
    reported: PsviName,
    declaration: Option<ElementId>,
    type_id: TypeId,
    matcher: Option<ContentMatcher<'a>>,
    /// Character data accumulated for this element.
    text: String,
    /// Whether any element has started inside this one, which a nil element
    /// may not contain any more than it may contain text.
    has_children: bool,
    nil: bool,
    /// Inside a `processContents="skip"` wildcard nothing is checked until
    /// the subtree closes.
    skipped: bool,
    /// Whether a `StartElement` went out for this frame. The element a
    /// wildcard skipped is announced; the elements *inside* it are not, and
    /// only an announced element may be closed — a consumer counts the pair.
    announced: bool,
    line: u32,
}

/// An attribute as read from the document, with its prefix already resolved.
struct RawAttr {
    namespace: Option<String>,
    local: String,
    value: String,
}

/// Validates instance documents against a compiled schema.
///
/// Holds a [`ValueValidator`], so simple types are prepared once and reused across
/// documents.
#[derive(Debug)]
pub struct DocumentValidator<'a> {
    schemas: &'a Schemas,
    values: ValueValidator<'a>,
}

impl<'a> DocumentValidator<'a> {
    pub fn new(schemas: &'a Schemas) -> Self {
        Self {
            schemas,
            values: ValueValidator::new(schemas),
        }
    }

    /// Validates a document, discarding the PSVI.
    pub fn validate(&self, xml: &str) -> ValidationReport {
        self.validate_with(xml, |_| {})
    }

    /// Validates a document, handing every PSVI event to `sink`.
    ///
    /// A callback rather than an iterator: the events are produced inside the
    /// streaming loop, and an iterator would have to buffer them.
    pub fn validate_with(&self, xml: &str, mut sink: impl FnMut(PsviEvent)) -> ValidationReport {
        self.run(xml, "<instance>", |event| {
            sink(event);
            ControlFlow::Continue(())
        })
    }

    /// Names the document for diagnostics, e.g. a file path.
    pub fn validate_named(
        &self,
        xml: &str,
        uri: &str,
        mut sink: impl FnMut(PsviEvent),
    ) -> ValidationReport {
        self.run(xml, uri, |event| {
            sink(event);
            ControlFlow::Continue(())
        })
    }

    /// [`Self::validate_named`], stopping as soon as `sink` returns
    /// [`ControlFlow::Break`].
    ///
    /// For a reader that has what it came for, or has gone away, and should
    /// not pay for the rest of a large document. No event follows the one the
    /// break answered. The report covers what was read and nothing more, so a
    /// stopped read says nothing about whether the rest is valid.
    pub fn validate_until(
        &self,
        xml: &str,
        uri: &str,
        sink: impl FnMut(PsviEvent) -> ControlFlow<()>,
    ) -> ValidationReport {
        self.run(xml, uri, sink)
    }

    fn run(
        &self,
        xml: &str,
        uri: &str,
        sink: impl FnMut(PsviEvent) -> ControlFlow<()>,
    ) -> ValidationReport {
        let mut run = Run {
            v: self,
            diags: Diagnostics::new(),
            stack: Vec::new(),
            namespaces: Vec::new(),
            ids: FxHashMap::default(),
            idrefs: Vec::new(),
            elements_seen: 0,
            entities: FxHashSet::default(),
            path: Vec::new(),
            scopes: Vec::new(),
            inherited: Vec::new(),
            targets: Vec::new(),
            id_roles: FxHashMap::default(),
            uri: uri.to_string(),
            sink,
            stopped: false,
        };
        run.drive(xml);
        ValidationReport {
            diagnostics: run.diags,
        }
    }
}

struct Run<'a, 'b, S: FnMut(PsviEvent) -> ControlFlow<()>> {
    v: &'b DocumentValidator<'a>,
    diags: Diagnostics,
    stack: Vec<Frame<'a>>,
    /// Namespace declarations from the elements currently open, outermost
    /// first, one entry per open element.
    ///
    /// `xs:QName` and `xs:NOTATION` are the only datatypes whose value depends
    /// on the document rather than the schema, and this is what they resolve
    /// against. Pushed and popped in step with `stack`.
    namespaces: Vec<Vec<(Option<String>, String)>>,
    /// Every `xs:ID` value seen so far, and every `xs:IDREF` still waiting to
    /// match one.
    ///
    /// The only state here that outlives the element stack. It has to: both
    /// rules are document-scope by definition, and a reference may point
    /// forward, so the references cannot be settled until the end.
    ids: FxHashMap<String, u32>,
    idrefs: Vec<(String, u32)>,
    /// A counter distinguishing elements, so an `xs:ID` can be attributed to
    /// the one that claimed it.
    elements_seen: u32,
    /// The unparsed entities the document's DTD declares, which is the only
    /// thing an `xs:ENTITY` value may name.
    entities: FxHashSet<String>,
    /// The names of the open elements, which is what an identity-constraint
    /// path is matched against — the validator has no tree to walk.
    path: Vec<QName>,
    /// Constraints in force, innermost last, and the selector matches whose
    /// fields are still filling in.
    scopes: Vec<crate::identity::Scope>,
    /// Key tables the children of the open elements have finished, outermost
    /// first, held for a `keyref` further out.
    inherited: Vec<Inherited>,
    targets: Vec<crate::identity::Target>,
    /// Whether a type plays an identifier role, keyed by type — answering it
    /// walks a base chain, and most attributes are not identifiers.
    id_roles: FxHashMap<TypeId, Option<IdKind>>,
    uri: String,
    sink: S,
    /// Whether the sink asked to stop. Checked before every reader event, and
    /// before every event handed out: one reader event can produce several.
    stopped: bool,
}

/// The two document-scope roles a value can play.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IdRole {
    /// An `xs:ID`: no other element may claim it.
    Defines,
    /// An `xs:IDREF`: must match one.
    References,
    /// An `xs:ENTITY`: must name an unparsed entity the DTD declared.
    Entity,
}

/// What a *type* can tell us, before seeing a value.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IdKind {
    Defines,
    References,
    Entity,
    /// A union: the member that matched decides, so ask the value.
    PerValue,
}

/// A borrowed view of the open elements' namespace declarations.
struct Scopes<'s>(&'s [Vec<(Option<String>, String)>]);

impl Namespaces for Scopes<'_> {
    fn resolve(&self, prefix: Option<&str>) -> Option<&str> {
        // The `xml` prefix is bound everywhere and cannot be redeclared to
        // anything else, so it never reaches the stack.
        if prefix == Some("xml") {
            return Some(crate::names::XML);
        }
        self.0
            .iter()
            .rev()
            .flat_map(|scope| scope.iter().rev())
            .find(|(p, _)| p.as_deref() == prefix)
            // `xmlns=""` undeclares the default namespace rather than binding
            // it to the empty string.
            .and_then(|(_, uri)| (!uri.is_empty()).then_some(uri.as_str()))
    }
}

/// The namespace declarations an element carries, as bindings.
fn declared_namespaces(attrs: &[RawAttr]) -> Vec<(Option<String>, String)> {
    attrs
        .iter()
        .filter_map(|a| match &a.namespace {
            Some(ns) if ns == crate::names::XMLNS => Some((Some(a.local.clone()), a.value.clone())),
            None if a.local == "xmlns" => Some((None, a.value.clone())),
            _ => None,
        })
        .collect()
}

impl<'a, S: FnMut(PsviEvent) -> ControlFlow<()>> Run<'a, '_, S> {
    /// Hands an event to the sink, unless it has already asked to stop.
    fn emit(&mut self, event: PsviEvent) {
        if !self.stopped {
            self.stopped = (self.sink)(event).is_break();
        }
    }

    fn error(&mut self, code: DiagCode, line: u32, msg: impl Into<String>) {
        let span = Span::new(&self.uri, line);
        self.diags.push(Diagnostic::error(code, msg).at(span));
    }

    // -- identity constraints ----------------------------------------------

    /// Opens the constraints this element carries, and any selector matches
    /// it makes for constraints already open.
    ///
    /// Order matters: a constraint's own scope element is its context node,
    /// so the element cannot be a target of its own constraint. Existing
    /// scopes are asked first, then the new ones are pushed.
    fn open_identity(&mut self, declaration: Option<ElementId>) {
        for i in 0..self.scopes.len() {
            let scope_depth = self.scopes[i].depth;
            if scope_depth > self.path.len() {
                continue;
            }
            let idc = self.scopes[i].constraint;
            let selects = self.v.schemas[idc]
                .selector_paths
                .matches(&self.path[scope_depth..]);
            if selects {
                let n = self.v.schemas[idc].field_paths.len();
                self.targets.push(crate::identity::Target {
                    scope: i,
                    depth: self.path.len(),
                    fields: vec![None; n],
                });
            }
        }
        let Some(d) = declaration else { return };
        for idc in self.v.schemas[d].identity_constraints.clone() {
            self.scopes.push(crate::identity::Scope {
                constraint: idc,
                depth: self.path.len(),
                keys: Default::default(),
                refs: Vec::new(),
            });
        }
    }

    /// Fills any field of an open target that names one of this element's
    /// attributes.
    ///
    /// Driven from the finished `AttributePsvi` rather than from the raw
    /// attributes, because a key compares in the value space and only the
    /// PSVI knows the type: an attribute declared locally has no global
    /// declaration to look the type up in, and guessing `xs:string` there
    /// makes an `Integer(12)` element field and a `String("12")` attribute
    /// field two different keys.
    fn fill_attribute_fields(&mut self, attributes: &[AttributePsvi], line: u32) {
        for t in 0..self.targets.len() {
            let depth = self.targets[t].depth;
            if depth > self.path.len() {
                continue;
            }
            let idc = self.scopes[self.targets[t].scope].constraint;
            let rel: Vec<QName> = self.path[depth..].to_vec();
            for f in 0..self.v.schemas[idc].field_paths.len() {
                // Every attribute any alternative of the path names, each once
                // however many of them name it.
                let wanted = self.v.schemas[idc].field_paths[f].attributes(&rel);
                if wanted.is_empty() {
                    continue;
                }
                for a in attributes {
                    let Some(name) = a.name.qname() else { continue };
                    if let Some(v) = &a.value {
                        if wanted.iter().any(|w| w.matches(name)) {
                            self.fill_field(t, f, v, line);
                        }
                    }
                }
            }
        }
    }

    /// Gives a target's field the value of a node its path selected.
    ///
    /// A field is one node or none, by *Identity-constraint Satisfied* clause
    /// 3. A second is an error, where keeping the first and saying nothing
    /// compared a key the document does not have.
    fn fill_field(&mut self, target: usize, field: usize, value: &Value, line: u32) {
        let t = &mut self.targets[target];
        if t.fields[field].is_none() {
            t.fields[field] = Some(value.clone());
            return;
        }
        let idc = &self.v.schemas[self.scopes[t.scope].constraint];
        let msg = format!(
            "field `{}` of `{}` selects more than one node here",
            idc.fields[field],
            self.show(idc.name)
        );
        self.error(DiagCode::AmbiguousKeyField, line, msg);
    }

    /// Fills any field of an open target that names *this* element, using the
    /// value its type gave it.
    ///
    /// The canonical form rather than the lexical one, so `1.0` and `1.00`
    /// are one key — value equality is what the specification compares.
    fn fill_content_field(&mut self, value: Option<&Value>, line: u32) {
        let Some(value) = value else { return };
        for t in 0..self.targets.len() {
            let depth = self.targets[t].depth;
            if depth > self.path.len() {
                continue;
            }
            let idc = self.scopes[self.targets[t].scope].constraint;
            let rel: Vec<QName> = self.path[depth..].to_vec();
            for f in 0..self.v.schemas[idc].field_paths.len() {
                // An element field, not an attribute one.
                if self.v.schemas[idc].field_paths[f].selects(&rel) {
                    self.fill_field(t, f, value, line);
                }
            }
        }
    }

    /// Settles every target and scope that ends with this element.
    fn close_identity_scopes(&mut self, line: u32) {
        let depth = self.path.len();

        while self.targets.last().is_some_and(|t| t.depth >= depth) {
            let t = self.targets.pop().expect("checked");
            let idc = self.scopes[t.scope].constraint;
            let kind = self.v.schemas[idc].kind;
            let name = self.show(self.v.schemas[idc].name);
            let key = crate::identity::key(&t.fields);
            match (kind, key) {
                // `key` insists every field be present; `unique` simply has
                // nothing to say about a node that does not have them all.
                (IdcKind::Key, None) => {
                    self.error(
                        DiagCode::MissingKeyField,
                        line,
                        format!("`{name}` requires every field, and one is absent here"),
                    );
                }
                (IdcKind::Key | IdcKind::Unique, Some(key)) => {
                    if !self.scopes[t.scope].keys.insert(key) {
                        self.error(
                            DiagCode::DuplicateKey,
                            line,
                            format!("`{name}` is not unique: this key has already appeared"),
                        );
                    }
                }
                (IdcKind::KeyRef, Some(_)) => self.scopes[t.scope].refs.push((t.fields, line)),
                _ => {}
            }
        }

        // Most elements carry no constraint and hold no table.
        if self.scopes.last().is_none_or(|s| s.depth < depth)
            && self.inherited.last().is_none_or(|t| t.depth < depth)
        {
            return;
        }
        // Both are in depth order, as the elements they belong to are, so
        // this element's are at the end.
        let from = self.scopes.partition_point(|s| s.depth < depth);
        let closing = self.scopes.split_off(from);
        let from = self.inherited.partition_point(|t| t.depth < depth);
        let inherited = self.inherited.split_off(from);

        // Every table before any reference: the constraints on an element are
        // a set, so a `keyref` may be written ahead of the key it names.
        let mut tables: FxHashMap<IdcId, KeyTable> = FxHashMap::default();
        let mut references = Vec::new();
        for scope in closing {
            match self.v.schemas[scope.constraint].refer {
                Some(refer) => references.push((scope.constraint, refer, scope.refs)),
                None => {
                    tables.insert(scope.constraint, scope.keys);
                }
            }
        }
        for t in inherited {
            let own = tables.remove(&t.constraint).unwrap_or_default();
            tables.insert(t.constraint, own.over(t.keys));
        }

        for (idc, refer, refs) in references {
            let table = tables.get(&refer);
            let name = self.show(self.v.schemas[idc].name);
            for (fields, at) in refs {
                let resolved = crate::identity::key(&fields)
                    .is_some_and(|key| table.is_some_and(|t| t.resolves(&key)));
                if !resolved {
                    let shown: Vec<String> =
                        fields.iter().flatten().map(|v| v.to_string()).collect();
                    self.error(
                        DiagCode::UnresolvedKeyRef,
                        at,
                        format!(
                            "`{name}` refers to `{}`, which no key matches",
                            shown.join(", ")
                        ),
                    );
                }
            }
        }

        // A table goes further only while something further out can still ask,
        // which for most schemas is never.
        tables.retain(|_, keys| !keys.is_empty());
        if tables.is_empty() {
            return;
        }
        let wanted: FxHashSet<IdcId> = self
            .scopes
            .iter()
            .filter_map(|s| self.v.schemas[s.constraint].refer)
            .collect();
        let parent = depth - 1;
        let from = self.inherited.partition_point(|t| t.depth < parent);
        for (constraint, keys) in tables {
            if !wanted.contains(&constraint) {
                continue;
            }
            match self.inherited[from..]
                .iter_mut()
                .find(|t| t.constraint == constraint)
            {
                Some(t) => t.keys.merge(keys),
                None => self.inherited.push(Inherited {
                    constraint,
                    depth: parent,
                    keys,
                }),
            }
        }
    }

    /// Records the identifiers a value carries, if its type gives it that
    /// role.
    ///
    /// `xs:ID` binds a value to the element carrying it, and two *different*
    /// elements may not claim one — repeating it on a single element is a
    /// binding with one member, which XSD 1.1 says is fine, so `scope` is
    /// which element this is.
    ///
    /// Splitting on whitespace serves both the atomic types and the list ones
    /// (`xs:IDREFS`, or a user list of either): an `NCName` cannot contain
    /// whitespace, so an atomic value is exactly one token, and the split is
    /// over the *collapsed* value, which is why ` aaa ` and `aaa` are one
    /// identifier rather than two.
    fn record_identifiers(&mut self, ty: TypeId, lexical: &str, scope: u32, line: u32) {
        // Whatever each *token* is validated against: a list's item type, or
        // the type itself. A list of unions resolves its members item by
        // item, so the question has to be asked at that granularity.
        let item = self.v.values.item_type(ty);
        let kind = match self.id_roles.get(&item) {
            Some(k) => *k,
            None => {
                let k = id_kind(&self.v.values, item);
                self.id_roles.insert(item, k);
                k
            }
        };
        let Some(kind) = kind else { return };
        for token in lexical.split_whitespace() {
            let role = match kind {
                IdKind::Defines => IdRole::Defines,
                IdKind::References => IdRole::References,
                IdKind::Entity => IdRole::Entity,
                // A union's members are tried in order and the first that
                // validates wins, so which one it was decides the role — and
                // that is a question about this token, not about the type.
                IdKind::PerValue => match self.union_member_role(item, token) {
                    Some(r) => r,
                    None => continue,
                },
            };
            match role {
                IdRole::Defines => {
                    let claimed = self.ids.entry(token.to_string()).or_insert(scope);
                    if *claimed != scope {
                        self.error(
                            DiagCode::DuplicateId,
                            line,
                            format!("`{token}` is already the `xs:ID` of another element"),
                        );
                    }
                }
                // Not resolvable yet: an `xs:IDREF` may point forward.
                IdRole::References => self.idrefs.push((token.to_string(), line)),
                // An entity, by contrast, is declared in the DTD before the
                // root element, so it can be settled at once.
                IdRole::Entity => {
                    if !self.entities.contains(token) {
                        self.error(
                            DiagCode::UnknownEntity,
                            line,
                            format!(
                                "`{token}` is not an unparsed entity declared by this document"
                            ),
                        );
                    }
                }
            }
        }
    }

    /// The role one token plays, found the way the validator found its
    /// member: in declaration order, first one that validates, and inside that
    /// one if it is a union too.
    fn union_member_role(&self, union: TypeId, lexical: &str) -> Option<IdRole> {
        let values = &self.v.values;
        let mut asked = vec![union];
        loop {
            let within = *asked.last()?;
            let accepts = |m: &TypeId| {
                values
                    .validate_with(*m, lexical, &Scopes(&self.namespaces))
                    .is_ok()
            };
            let member = values.members(within)?.iter().copied().find(accepts)?;
            let member = values.item_type(member);
            match id_kind(values, member)? {
                IdKind::Defines => return Some(IdRole::Defines),
                IdKind::References => return Some(IdRole::References),
                IdKind::Entity => return Some(IdRole::Entity),
                // `Conformance::Lax` keeps a union that contains itself.
                IdKind::PerValue if asked.contains(&member) => return None,
                IdKind::PerValue => asked.push(member),
            }
        }
    }

    /// How to refer to a type in a message. An anonymous type has no name
    /// to give, so it is described instead of quoted.
    fn show_type(&self, id: TypeId) -> String {
        match self.v.schemas[id].name() {
            Some(q) => format!("`{}`", self.show(q)),
            None => "an anonymous type".to_string(),
        }
    }

    fn show(&self, q: QName) -> String {
        self.v.schemas.display_name(q)
    }

    /// Reports content XML allows only inside the root element.
    ///
    /// Not being well-formed is a fatal error in XML, so the caller stops
    /// reading here, as it does for anything the reader itself refuses.
    fn outside_root(&mut self, line: u32, what: &str, place: &str) {
        self.error(
            DiagCode::MalformedXml,
            line,
            format!("{what} {place} the root element"),
        );
    }

    // -- the event loop ----------------------------------------------------

    fn drive(&mut self, xml: &str) {
        let mut reader = NsReader::from_str(xml);
        reader.config_mut().trim_text(false);
        reader.config_mut().check_end_names = true;
        // No DTD support at all: an instance document is untrusted input, so
        // there is no entity expansion to bound in the first place.

        let mut line = 1u32;
        // How much of the document the line counter has already walked.
        // `buffer_position` only moves forward, so each event's line is the
        // previous line plus the newlines since the previous event — where
        // rescanning from the start of the document, once per event, made
        // validating an n-byte document cost O(n²).
        let mut counted = 0usize;
        // Counted here rather than read off `self.stack`, because this is
        // what the reader's own nesting counter sees.
        let mut depth = 0usize;
        // A document is one element, with nothing around it but whitespace,
        // comments and processing instructions. The reader checks none of
        // that: a second root validated as a document of its own, and text
        // beside the root was dropped without a word.
        let mut root_ended = false;
        // The first content found before the root. Only misplaced once a root
        // follows it — with no element at all, "no root element" below is the
        // truer thing to say.
        let mut before_root: Option<(u32, &'static str)> = None;
        loop {
            if self.stopped {
                return;
            }
            let event = match reader.read_resolved_event() {
                Ok((ns, event)) => {
                    // The resolved namespace borrows the reader, so anything
                    // needed from it is turned into interned, `Copy` data
                    // before the borrow ends.
                    let mut unbound = None;
                    let name = match &event {
                        Event::Start(e) | Event::Empty(e) => {
                            let uri = match &ns {
                                ResolveResult::Bound(n) => {
                                    std::str::from_utf8(n.as_ref()).ok().map(str::to_owned)
                                }
                                // A prefix nothing declares. Read as a name in
                                // no namespace, it was reported as an element
                                // the schema does not declare, which points at
                                // the schema for a fault in the document.
                                ResolveResult::Unknown(prefix) => {
                                    unbound = Some(String::from_utf8_lossy(prefix).into_owned());
                                    None
                                }
                                ResolveResult::Unbound => None,
                            };
                            let local =
                                String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                            Some((uri, local))
                        }
                        _ => None,
                    };
                    (name, unbound, event)
                }
                Err(e) => {
                    self.error(DiagCode::MalformedXml, line, e.to_string());
                    return;
                }
            };
            let (name, unbound, event) = event;
            if let Some(prefix) = unbound {
                let local = name.as_ref().map_or("", |(_, l)| l.as_str());
                self.error(
                    DiagCode::MalformedXml,
                    line,
                    format!("`{prefix}:{local}` uses a prefix nothing declares"),
                );
                return;
            }
            let position = (reader.buffer_position() as usize).min(xml.len());
            if position > counted {
                // Bytes, not chars: a UTF-8 continuation byte is never a line
                // ending, so counting them cannot land mid-character. A `\r`
                // ends a line unless a `\n` follows to do it.
                let bytes = xml.as_bytes();
                line += (counted..position)
                    .filter(|&i| {
                        bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
                    })
                    .count() as u32;
                counted = position;
            }

            match event {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    if let Some((at, what)) = before_root {
                        self.outside_root(at, what, "before");
                        return;
                    }
                    if root_ended {
                        let local = name.as_ref().map_or("", |(_, l)| l.as_str());
                        self.error(
                            DiagCode::MalformedXml,
                            line,
                            format!(
                                "`{local}` is a second root element; a document has exactly one"
                            ),
                        );
                        return;
                    }
                    if matches!(event, Event::Start(_)) {
                        depth += 1;
                        if depth > MAX_INSTANCE_DEPTH {
                            self.error(
                                DiagCode::MalformedXml,
                                line,
                                format!("elements nest deeper than {MAX_INSTANCE_DEPTH} levels"),
                            );
                            return;
                        }
                    }
                    let (ns, local) = name.expect("start events always carry a name");
                    // A malformed attribute is a malformed document, so this
                    // stops where the other fatal errors above do.
                    let attrs = match read_attributes(&mut reader, e) {
                        Ok(attrs) => attrs,
                        Err(message) => {
                            self.error(DiagCode::MalformedXml, line, message);
                            return;
                        }
                    };
                    let qname = self.v.schemas.qname(ns.as_deref(), &local);
                    self.start(qname, &ns, &local, attrs, line);
                    if matches!(event, Event::Empty(_)) {
                        // An empty element is a start and an end at once.
                        self.end(line);
                    }
                    root_ended = depth == 0;
                }
                Event::End(_) => {
                    depth = depth.saturating_sub(1);
                    self.end(line);
                    root_ended = depth == 0;
                }
                Event::Text(t) => {
                    // References arrive as their own `GeneralRef` events, so
                    // what reaches here is literal text with nothing left to
                    // unescape.
                    match t.decode() {
                        Ok(text) if depth == 0 => {
                            if !is_blank(&text) {
                                if root_ended {
                                    self.outside_root(line, "character data", "after");
                                    return;
                                }
                                before_root.get_or_insert((line, "character data"));
                            }
                        }
                        Ok(text) => {
                            if let Some(f) = self.stack.last_mut() {
                                f.text.push_str(&line_endings(&text));
                            }
                        }
                        Err(e) => self.error(DiagCode::MalformedXml, line, e.to_string()),
                    }
                }
                // `&amp;` and `&#233;` are events of their own, *not* part of
                // the surrounding text. Ignoring them reads `caf&#233;` as
                // `caf` — silently, which is the worst way to be wrong about
                // a value.
                Event::GeneralRef(r) => {
                    if depth == 0 {
                        if root_ended {
                            self.outside_root(line, "a reference", "after");
                            return;
                        }
                        before_root.get_or_insert((line, "a reference"));
                        continue;
                    }
                    let resolved = match r.resolve_char_ref() {
                        Ok(Some(c)) => Some(c.to_string()),
                        Ok(None) => r
                            .decode()
                            .ok()
                            .and_then(|name| predefined_entity(&name).map(str::to_owned)),
                        Err(e) => {
                            self.error(DiagCode::MalformedXml, line, e.to_string());
                            continue;
                        }
                    };
                    match resolved {
                        Some(text) => {
                            if let Some(f) = self.stack.last_mut() {
                                f.text.push_str(&text);
                            }
                        }
                        // A general entity from a DTD. Expanding it needs the
                        // declaration, which this reader does not process, and
                        // guessing the empty string would quietly corrupt the
                        // value.
                        None => {
                            let name = r.decode().unwrap_or_default().into_owned();
                            self.error(DiagCode::MalformedXml, line, unexpandable(&name));
                        }
                    }
                }
                Event::CData(c) => {
                    if depth == 0 {
                        if root_ended {
                            self.outside_root(line, "a CDATA section", "after");
                            return;
                        }
                        before_root.get_or_insert((line, "a CDATA section"));
                        continue;
                    }
                    if let Ok(text) = std::str::from_utf8(c.as_ref()) {
                        if let Some(f) = self.stack.last_mut() {
                            f.text.push_str(&line_endings(text));
                        }
                    }
                }
                // The only part of a DTD this reader looks at: an
                // `xs:ENTITY` value must name an unparsed entity, and the
                // internal subset is where those are declared.
                Event::DocType(t) => {
                    if let Ok(text) = t.decode() {
                        self.entities.extend(unparsed_entities(&text));
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }

        if let Some(f) = self.stack.last() {
            let (line, name) = (f.line, f.name);
            let shown = self.show(name);
            self.error(
                DiagCode::MalformedXml,
                line,
                format!("document ended with `{shown}` still open"),
            );
        }

        // XML requires exactly one root element, so input carrying none is
        // not a document at all. Without this, an empty string — or a file
        // that turned out to be empty — validated clean against every schema,
        // which is the one answer that cannot be right.
        if self.elements_seen == 0 {
            let span = Span::new(&self.uri, line);
            let mut d =
                Diagnostic::error(DiagCode::MalformedXml, "document has no root element").at(span);
            // Text with no `<` anywhere is not a document that went wrong, it
            // is something that was never a document. Overwhelmingly that is
            // a file *name* passed where the file's *contents* belong, and
            // saying so costs one line and saves the reader the guess.
            if !xml.is_empty() && !xml.contains('<') {
                d = d.with_help(
                    "a document is XML text, not a path — if this was a file name, \
                     pass what the file contains",
                );
            }
            self.diags.push(d);
        }

        // Only now: an `xs:IDREF` may name an `xs:ID` that appears later.
        for (reference, line) in std::mem::take(&mut self.idrefs) {
            if !self.ids.contains_key(&reference) {
                self.error(
                    DiagCode::UnresolvedIdRef,
                    line,
                    format!("`{reference}` matches no `xs:ID` in this document"),
                );
            }
        }
    }

    // -- elements ----------------------------------------------------------

    fn start(
        &mut self,
        qname: Option<QName>,
        ns: &Option<String>,
        local: &str,
        attrs: Vec<RawAttr>,
        line: u32,
    ) {
        // In scope for this element's attributes and for its text, so it goes
        // on before any of them are looked at and comes off in `end`.
        self.namespaces.push(declared_namespaces(&attrs));
        // An `xs:ID` binds a value to *this* element, so it needs an identity
        // before its attributes are read.
        self.elements_seen += 1;
        // Identity-constraint paths are matched against the open elements, so
        // the name goes on before anything asks about it and comes off in
        // `end`, after the subtree has been accounted for.
        self.path
            .push(qname.unwrap_or(crate::names::QName::UNKNOWN));
        // A nil element may not contain one, so its parent has to know.
        if let Some(parent) = self.stack.last_mut() {
            parent.has_children = true;
        }

        // Inside a skipped subtree nothing is checked, but nesting still has
        // to be tracked so the right `End` closes it.
        if self.stack.last().is_some_and(|f| f.skipped) {
            let name = qname.unwrap_or_else(|| self.stack.last().unwrap().name);
            self.stack.push(Frame {
                id_scope: self.elements_seen,
                name,
                // Never announced, so never reported; carried for the shape of
                // the frame rather than for a consumer.
                reported: psvi_name(qname, ns, local),
                declaration: None,
                type_id: self.v.schemas.builtin(crate::datatypes::Builtin::AnyType),
                matcher: None,
                text: String::new(),
                has_children: false,
                nil: false,
                skipped: true,
                announced: false,
                line,
            });
            return;
        }

        let shown = match qname {
            Some(q) => self.show(q),
            None => match ns {
                Some(u) => format!("{{{u}}}{local}"),
                None => local.to_string(),
            },
        };

        // Which declaration? The root asks the schema; anything else asks its
        // parent's content model, because the same name can be a different
        // declaration elsewhere.
        let (declaration, skipped) = if self.stack.is_empty() {
            match qname.and_then(|q| self.v.schemas.globals().elements.get(&q).copied()) {
                Some(id) => (Some(id), false),
                None => {
                    self.error(
                        DiagCode::ElementNotDeclared,
                        line,
                        format!("no global element declaration for `{shown}`"),
                    );
                    (None, true)
                }
            }
        } else {
            let typed = xsi_type(&attrs).is_some();
            self.match_in_parent(qname, ns.as_deref(), local, &shown, typed, line)
        };

        // No declaration and not skipped is an element a `lax` wildcard
        // admitted with nothing to match. It is assessed as `xs:anyType`, the
        // type `declared_type` falls back to below: its attributes against
        // anyType's lax attribute wildcard, its children laxly in turn, and its
        // text as mixed content. Skipping it — which this used to do — kept the
        // document valid and dropped everything inside it from the PSVI.

        // An abstract element declaration exists to be substituted for, not
        // to be used. A content model never offers one — the substitution
        // closure leaves an abstract head out — but the document root asks
        // the schema directly, so that path needs the check of its own.
        if !skipped && declaration.is_some_and(|d| self.v.schemas[d].is_abstract) {
            self.error(
                DiagCode::AbstractElement,
                line,
                format!("`{shown}` is declared abstract, so it cannot appear in a document"),
            );
        }

        let declared_type = declaration
            .map(|d| self.v.schemas[d].type_id)
            .unwrap_or_else(|| self.v.schemas.builtin(crate::datatypes::Builtin::AnyType));

        // Nothing inside a `skip` wildcard is assessed, and `xsi:type` there
        // may name a type this schema has never heard of.
        let (type_id, type_from_instance) = if skipped {
            (declared_type, false)
        } else {
            self.resolve_xsi_type(&attrs, declaration, declared_type, line)
        };

        // An abstract type is a placeholder for its derivations; nothing is
        // ever validated against it directly, whether it was declared or
        // chosen by `xsi:type`.
        if !skipped
            && self.v.schemas[type_id]
                .as_complex()
                .is_some_and(|c| c.is_abstract)
        {
            let name = self.show_type(type_id);
            self.error(
                DiagCode::AbstractType,
                line,
                format!("`{shown}` is validated against {name}, which is abstract"),
            );
        }

        let nil = !skipped && self.resolve_nil(&attrs, declaration, &shown, line);

        if !skipped {
            self.open_identity(declaration);
        }

        let attributes = if skipped {
            Vec::new()
        } else {
            self.check_attributes(type_id, &attrs, line)
        };
        // Now that the attributes are typed, any field naming one can be
        // filled with a value rather than with text.
        self.fill_attribute_fields(&attributes, line);

        let matcher = (!skipped)
            .then(|| self.v.schemas.match_content(type_id))
            .flatten();

        let name = qname.unwrap_or_else(|| {
            // An undeclared name still needs a key for the stack, and interning
            // is not possible after compilation. The parent's name stands in
            // where there is one; at the root there is not, and reaching for
            // some arbitrary global instead used to panic on a schema that
            // declares no elements at all.
            self.stack
                .last()
                .map(|f| f.name)
                .unwrap_or(crate::names::QName::UNKNOWN)
        });
        // That stand-in is a stack key and nothing more. Reporting it as the
        // element's *name* told a consumer that `{urn:other}anything` under a
        // `skip` wildcard was `{urn:t}doc` — the parent's name, confidently
        // wrong, which is the failure mode this crate exists to avoid. The
        // name the document actually spelled goes out instead, owned when the
        // schema has no symbols for it.
        let reported = psvi_name(qname, ns, local);

        self.emit(PsviEvent::StartElement {
            name: reported.clone(),
            declaration,
            type_id,
            type_from_instance,
            nil,
            attributes: attributes.clone(),
            line,
        });

        self.stack.push(Frame {
            id_scope: self.elements_seen,
            name,
            reported,
            declaration,
            type_id,
            matcher,
            text: String::new(),
            has_children: false,
            nil,
            skipped,
            announced: true,
            line,
        });
    }

    /// Whether the element is nil, reporting an `xsi:nil` its declaration
    /// does not allow.
    ///
    /// *Element Locally Valid (Element)* clause 3, which reads the same in
    /// both versions. A declaration that is not `nillable` admits no `xsi:nil`
    /// at all — `xsi:nil="false"` included, because the attribute is the
    /// problem, not its value. A nillable one with a `fixed` value cannot be
    /// nil either, since nil would take away the value the schema fixed.
    ///
    /// Either way the element is not nil, so its content is checked as though
    /// the attribute were absent. That is what keeps `xsi:nil` from switching
    /// off a content model it was never allowed to touch.
    ///
    /// An element with no declaration — one a `lax` wildcard admitted and
    /// nothing declares — has no `nillable` to break and cannot be nil.
    fn resolve_nil(
        &mut self,
        attrs: &[RawAttr],
        declaration: Option<ElementId>,
        shown: &str,
        line: u32,
    ) -> bool {
        let Some(attr) = attrs
            .iter()
            .find(|a| a.namespace.as_deref() == Some(XSI) && a.local == "nil")
        else {
            return false;
        };
        // `xsi:nil` is an `xs:boolean`, so `1` says the same as `true`.
        let said = match attr.value.trim() {
            "true" | "1" => true,
            "false" | "0" => false,
            other => {
                self.error(
                    DiagCode::InvalidValue,
                    line,
                    format!("`xsi:nil` on `{shown}` is `{other}`, which is not an xs:boolean"),
                );
                return false;
            }
        };
        let Some(d) = declaration else {
            return false;
        };
        let decl = &self.v.schemas[d];
        let reason = if !decl.nillable {
            "its declaration is not nillable"
        } else if said && decl.value_constraint.as_ref().is_some_and(|c| c.is_fixed()) {
            "its declaration has a fixed value"
        } else {
            return said;
        };
        let span = Span::new(&self.uri, line);
        self.diags.push(
            Diagnostic::error(
                DiagCode::NilNotAllowed,
                format!("`{shown}` carries `xsi:nil`, but {reason}"),
            )
            .at(span)
            .with_help(if decl.nillable {
                "a fixed value and nil are alternatives: leave out `xsi:nil`, or the `fixed`"
            } else {
                "declare the element with `nillable=\"true\"`, or leave out `xsi:nil`"
            }),
        );
        false
    }

    /// Asks the enclosing content model whether this element belongs here,
    /// and which declaration it is.
    ///
    /// Returns the declaration and whether the element is skipped. `(None,
    /// false)` is an element a `lax` wildcard admitted with no declaration to
    /// find, which is assessed as `xs:anyType`; `(_, true)` is one nothing
    /// inside of is assessed — a `skip` wildcard, or an error already
    /// reported.
    ///
    /// `typed` is whether the element carries `xsi:type`. A `strict` wildcard
    /// asks for a declaration *or* that, so such an element is assessed
    /// against the type it names.
    fn match_in_parent(
        &mut self,
        qname: Option<QName>,
        ns_uri: Option<&str>,
        local: &str,
        shown: &str,
        typed: bool,
        line: u32,
    ) -> (Option<ElementId>, bool) {
        let parent = self.stack.last_mut().expect("called with a parent");
        let parent_name = parent.name;
        let Some(matcher) = parent.matcher.as_mut() else {
            let owner = self.show(parent_name);
            self.error(
                DiagCode::UnexpectedElement,
                line,
                format!("`{owner}` has no element content, so `{shown}` cannot appear in it"),
            );
            return (None, true);
        };
        let Some(q) = qname else {
            // The schema declares no such name, so only a wildcard can admit
            // it — which is exactly what wildcards are for. Matching on
            // interned ids alone would reject every foreign element.
            if matcher.step_foreign(ns_uri, local) {
                // A name the schema never interned has no global declaration
                // to find. `strict` says that is an error, `skip` looks no
                // further, and `lax` assesses the element as `xs:anyType`.
                return match matcher.matched_wildcard() {
                    Some(ProcessContents::Strict) if typed => (None, false),
                    Some(ProcessContents::Strict) => {
                        self.error(
                            DiagCode::ElementNotDeclared,
                            line,
                            format!("`{shown}` is admitted by a `strict` wildcard, which requires a global element declaration or an `xsi:type`"),
                        );
                        (None, true)
                    }
                    Some(ProcessContents::Lax) => (None, false),
                    _ => (None, true),
                };
            }
            let owner = self.show(parent_name);
            self.error(
                DiagCode::UnexpectedElement,
                line,
                format!("`{shown}` is not permitted in `{owner}`"),
            );
            return (None, true);
        };
        if matcher.step(q) {
            if let Some(mode) = matcher.matched_wildcard() {
                // A wildcard admitted it, so `processContents` decides what
                // happens next rather than the wildcard's mere presence.
                // `skip` looks no further; the other two want the global
                // declaration this name has, if it has one.
                let global = self.v.schemas.globals().elements.get(&q).copied();
                // XSD 1.1 checks Element Declarations Consistent here rather
                // than when the schema is read: a wildcard admitting a name
                // the model also writes out is only a problem if the two
                // declarations disagree, and only a document can show that
                // they were both reachable.
                let sibling = matcher.sibling_declaration(q);
                if let (Some(id), Some(other)) = (global, sibling) {
                    // Consistent means related, not identical: a wildcard
                    // resolving `e` to `xs:positiveInteger` beside a declared
                    // `xs:integer` describes documents that exist, while one
                    // resolving to `xs:time` beside `xs:date` describes none.
                    let a = self.v.schemas[id].type_id;
                    let b = self.v.schemas[other].type_id;
                    let related = a == b
                        || self.v.schemas.derives_from(a, b)
                        || self.v.schemas.derives_from(b, a)
                        // A union and its members are related too: a value of
                        // the member type is a value of the union, which the
                        // base chain does not record.
                        || in_union(self.v.schemas, a, b)
                        || in_union(self.v.schemas, b, a);
                    if !related && mode != ProcessContents::Skip {
                        self.error(
                            DiagCode::InconsistentDeclarations,
                            line,
                            format!(
                                "`{shown}` is admitted by a wildcard here, but this content model also declares it with a different type"
                            ),
                        );
                        return (None, true);
                    }
                }
                // When the model writes the name out itself, *that*
                // declaration governs — the wildcard admitted the element,
                // but it does not get to reach past a declaration already
                // standing beside it.
                let chosen = sibling.or(global);
                return match (mode, chosen) {
                    (ProcessContents::Skip, _) => (None, true),
                    (_, Some(id)) => (Some(id), false),
                    (ProcessContents::Lax, None) => (None, false),
                    (ProcessContents::Strict, None) if typed => (None, false),
                    (ProcessContents::Strict, None) => {
                        self.error(
                            DiagCode::ElementNotDeclared,
                            line,
                            format!("`{shown}` is admitted by a `strict` wildcard, which requires a global element declaration or an `xsi:type`"),
                        );
                        (None, true)
                    }
                };
            }
            (matcher.matched(), false)
        } else {
            let owner = self.show(parent_name);
            self.error(
                DiagCode::UnexpectedElement,
                line,
                format!("`{shown}` is not permitted in `{owner}` at this position"),
            );
            (None, true)
        }
    }

    /// Applies `xsi:type`, which lets the instance choose any type derived
    /// from the declared one.
    fn resolve_xsi_type(
        &mut self,
        attrs: &[RawAttr],
        declaration: Option<ElementId>,
        declared: TypeId,
        line: u32,
    ) -> (TypeId, bool) {
        let Some(attr) = xsi_type(attrs) else {
            return (declared, false);
        };

        // The value is a QName, so its prefix binds in the document — on any
        // open element, not just this one — and the space around it is not
        // part of it.
        let name = WhiteSpace::Collapse.normalize(&attr.value);
        let (prefix, local) = match name.split_once(':') {
            Some((p, l)) => (Some(p), l),
            None => (None, name.as_ref()),
        };
        let uri = Scopes(&self.namespaces).resolve(prefix).map(str::to_owned);
        if let Some(p) = prefix.filter(|_| uri.is_none()) {
            let msg = format!("`xsi:type` uses the prefix `{p}`, which is not bound here");
            self.error(DiagCode::InvalidXsiType, line, msg);
            return (declared, false);
        }
        let Some(q) = self.v.schemas.qname(uri.as_deref(), local) else {
            self.error(
                DiagCode::InvalidXsiType,
                line,
                format!("`xsi:type` names an unknown type `{}`", attr.value),
            );
            return (declared, false);
        };
        let Some(&chosen) = self.v.schemas.globals().types.get(&q) else {
            self.error(
                DiagCode::InvalidXsiType,
                line,
                format!("`xsi:type` names an unknown type `{}`", attr.value),
            );
            return (declared, false);
        };
        // A member of a union stands in for it without deriving from it.
        let member = |blocked| chooses_member(self.v.schemas, chosen, declared, blocked);
        if !self.v.schemas.derives_from(chosen, declared) && !member(DerivationSet::default()) {
            let want = self.show(q);
            self.error(
                DiagCode::InvalidXsiType,
                line,
                format!("`xsi:type` names `{want}`, which is not derived from the declared type"),
            );
            return (declared, false);
        }

        // The substitution has to be one the schema permits: `block` on the
        // element declaration and on the declared type both forbid reaching a
        // type by the methods they name.
        let blocked = declaration
            .map(|d| self.v.schemas[d].block)
            .unwrap_or_default()
            .union(
                self.v.schemas[declared]
                    .as_complex()
                    .map(|c| c.block)
                    .unwrap_or_default(),
            );
        if !self
            .v
            .schemas
            .derives_from_unblocked(chosen, declared, blocked)
            && !chooses_member(self.v.schemas, chosen, declared, blocked)
        {
            let want = self.show(q);
            self.error(
                DiagCode::InvalidXsiType,
                line,
                format!("`xsi:type` names `{want}`, which is blocked from substituting here"),
            );
            return (declared, false);
        }
        (chosen, true)
    }

    // -- attributes --------------------------------------------------------

    fn check_attributes(
        &mut self,
        type_id: TypeId,
        attrs: &[RawAttr],
        line: u32,
    ) -> Vec<AttributePsvi> {
        let uses: Vec<AttributeUse> = self.v.schemas.attribute_uses(type_id).to_vec();
        let wildcard = self.v.schemas[type_id]
            .as_complex()
            .and_then(|c| c.attribute_wildcard.clone());

        let mut out = Vec::new();
        let mut seen = Vec::new();

        for a in attrs {
            // Namespace declarations are not attributes for validation.
            if a.local == "xmlns" || a.namespace.as_deref() == Some(crate::names::XMLNS) {
                continue;
            }
            // xsi:* is defined by the instance schema, not the document's.
            if a.namespace.as_deref() == Some(XSI) {
                continue;
            }

            let Some(q) = self.v.schemas.qname(a.namespace.as_deref(), &a.local) else {
                // A name the schema never interned has no global declaration
                // to find, so `lax` has nothing to check it against and only
                // `strict` has anything to say.
                let msg = match self.wildcard_for_attribute(a.namespace.as_deref(), None, &wildcard)
                {
                    Some(ProcessContents::Strict) => Some(format!(
                        "attribute `{}` is admitted by a `strict` wildcard, which requires a global attribute declaration",
                        a.local
                    )),
                    Some(_) => None,
                    None => Some(format!(
                        "attribute `{}` is not permitted on this element",
                        a.local
                    )),
                };
                if let Some(msg) = msg {
                    self.error(DiagCode::AttributeNotAllowed, line, msg);
                }
                // Reported either way, as an attribute with an interned name
                // is. A wildcard exists to admit what the schema does not
                // declare, and dropping these lost exactly the data the
                // extension point was for. Untyped: no declaration types it.
                out.push(AttributePsvi {
                    name: PsviName::Foreign {
                        namespace: a.namespace.clone(),
                        local: a.local.clone(),
                    },
                    declaration: None,
                    value: None,
                    lexical: a.value.clone(),
                    from_schema: false,
                });
                continue;
            };

            let found = uses
                .iter()
                .find(|u| self.v.schemas[u.attribute].name == q)
                .cloned();

            match found {
                Some(u) if u.kind == AttributeUseKind::Prohibited => {
                    let shown = self.show(q);
                    self.error(
                        DiagCode::AttributeNotAllowed,
                        line,
                        format!("attribute `{shown}` is prohibited on this element"),
                    );
                }
                Some(u) => {
                    seen.push(q);
                    let ty = self.v.schemas[u.attribute].type_id;
                    let value =
                        match self
                            .v
                            .values
                            .validate_with(ty, &a.value, &Scopes(&self.namespaces))
                        {
                            Ok(v) => Some(v),
                            Err(e) => {
                                let shown = self.show(q);
                                self.error(
                                    DiagCode::InvalidValue,
                                    line,
                                    format!("attribute `{shown}`: {e}"),
                                );
                                None
                            }
                        };
                    self.record_identifiers(ty, &a.value, self.elements_seen, line);
                    // A `fixed` value is a constraint, not a default: the
                    // document may repeat it but may not differ from it.
                    // Compared in the value space, as for an element, so
                    // `1.0` satisfies a decimal fixed at `1.00`.
                    let constraint = u
                        .value_constraint
                        .clone()
                        .or_else(|| self.v.schemas[u.attribute].value_constraint.clone());
                    if let (Some(vc), Some(v)) = (&constraint, &value) {
                        if vc.is_fixed() {
                            let want = self
                                .v
                                .values
                                .validate_with(ty, vc.value(), &Scopes(&self.namespaces))
                                .ok();
                            if want.as_ref() != Some(v) {
                                let shown = self.show(q);
                                self.error(
                                    DiagCode::InvalidValue,
                                    line,
                                    format!(
                                        "attribute `{shown}` is fixed at `{}`, not `{}`",
                                        vc.value(),
                                        a.value
                                    ),
                                );
                            }
                        }
                    }
                    out.push(AttributePsvi {
                        name: PsviName::Known(q),
                        declaration: Some(u.attribute),
                        value,
                        lexical: a.value.clone(),
                        from_schema: false,
                    });
                }
                None => {
                    let shown = self.show(q);
                    let mode =
                        self.wildcard_for_attribute(a.namespace.as_deref(), Some(q), &wildcard);
                    let global = self.v.schemas.globals().attributes.get(&q).copied();
                    // A wildcard admits the *name*; `processContents` decides
                    // whether the value is looked at.
                    let declaration = match (mode, global) {
                        (None, _) => {
                            let msg =
                                format!("attribute `{shown}` is not permitted on this element");
                            self.error(DiagCode::AttributeNotAllowed, line, msg);
                            None
                        }
                        (Some(ProcessContents::Skip), _) => None,
                        (Some(_), Some(id)) => Some(id),
                        (Some(ProcessContents::Lax), None) => None,
                        (Some(ProcessContents::Strict), None) => {
                            let msg = format!(
                                "attribute `{shown}` is admitted by a `strict` wildcard, which requires a global attribute declaration"
                            );
                            self.error(DiagCode::AttributeNotAllowed, line, msg);
                            None
                        }
                    };
                    let value = match declaration {
                        Some(id) => {
                            let ty = self.v.schemas[id].type_id;
                            let v = match self.v.values.validate_with(
                                ty,
                                &a.value,
                                &Scopes(&self.namespaces),
                            ) {
                                Ok(v) => Some(v),
                                Err(e) => {
                                    let msg = format!("attribute `{shown}`: {e}");
                                    self.error(DiagCode::InvalidValue, line, msg);
                                    None
                                }
                            };
                            self.record_identifiers(ty, &a.value, self.elements_seen, line);
                            v
                        }
                        None => None,
                    };
                    out.push(AttributePsvi {
                        name: PsviName::Known(q),
                        declaration,
                        value,
                        lexical: a.value.clone(),
                        from_schema: false,
                    });
                }
            }
        }

        for u in &uses {
            let name = self.v.schemas[u.attribute].name;
            if seen.contains(&name) {
                continue;
            }
            if u.kind == AttributeUseKind::Required {
                let shown = self.show(name);
                self.error(
                    DiagCode::MissingRequiredAttribute,
                    line,
                    format!("required attribute `{shown}` is absent"),
                );
                continue;
            }
            if u.kind == AttributeUseKind::Prohibited {
                continue;
            }
            // An absent attribute with `fixed` or `default` is *supplied* by
            // the schema. That is the whole point of a schema-fixed unit:
            // `<length>3.2</length>` still has a unit, and a reader that only
            // reported attributes the document spelled out would miss it.
            let Some(vc) = u
                .value_constraint
                .as_ref()
                .or(self.v.schemas[u.attribute].value_constraint.as_ref())
            else {
                continue;
            };
            let ty = self.v.schemas[u.attribute].type_id;
            let lexical = vc.value().to_string();
            let value = self
                .v
                .values
                .validate_with(ty, &lexical, &Scopes(&self.namespaces))
                .ok();
            // A schema-supplied `xs:ID` is still an identifier in the
            // document it lands in.
            self.record_identifiers(ty, &lexical, self.elements_seen, line);
            out.push(AttributePsvi {
                name: PsviName::Known(name),
                declaration: Some(u.attribute),
                value,
                lexical,
                from_schema: true,
            });
        }

        out
    }

    /// How the type's wildcard says an attribute that no declaration matched
    /// should be processed, or `None` when no wildcard admits it at all.
    ///
    /// `name` is absent when the schema never interned it — the usual case
    /// for a wildcard, which exists to admit what the schema does not
    /// declare, so the namespace is matched by URI rather than by id.
    fn wildcard_for_attribute(
        &self,
        ns: Option<&str>,
        name: Option<QName>,
        wildcard: &Option<Wildcard>,
    ) -> Option<ProcessContents> {
        let w = wildcard.as_ref()?;
        let admitted = w.namespace.admits_uri(self.v.schemas.names(), ns)
            && !name.is_some_and(|q| w.not_qname.contains(&q))
            && !(w.not_defined
                && name.is_some_and(|q| self.v.schemas.globals().attributes.contains_key(&q)));
        admitted.then_some(w.process_contents)
    }

    // -- ends --------------------------------------------------------------

    fn end(&mut self, line: u32) {
        let Some(frame) = self.stack.pop() else {
            self.error(
                DiagCode::MalformedXml,
                line,
                "an end tag with no open element",
            );
            return;
        };
        self.finish(frame, line);
        // Only now: the text just checked resolved its QNames against this
        // element's own declarations.
        self.namespaces.pop();
        // And only now: a target's fields are complete once its subtree is,
        // and a scope's tables once everything it covers has passed.
        self.close_identity_scopes(line);
        self.path.pop();
    }

    fn finish(&mut self, frame: Frame<'a>, line: u32) {
        if frame.skipped {
            // Nothing in a skipped subtree is checked, but what was announced
            // still has to be closed: a stream whose starts outnumber its ends
            // cannot be folded into a tree by anyone, and a consumer that
            // tries attributes the following elements to the wrong parent.
            // The elements *within* the skipped subtree were never announced,
            // so closing them would unbalance it the other way.
            if frame.announced {
                self.emit(PsviEvent::EndElement {
                    name: frame.reported,
                    declaration: frame.declaration,
                    line,
                });
            }
            return;
        }

        let shown = self.show(frame.name);

        if frame.nil {
            // No character or element children at all — whitespace included,
            // since it is character data like any other. The content model is
            // not asked: nil is what satisfies it.
            if frame.has_children || !frame.text.is_empty() {
                self.error(
                    DiagCode::NilElementNotEmpty,
                    line,
                    format!("`{shown}` is `xsi:nil` but has content"),
                );
            }
        } else {
            self.check_content(&frame, &shown, line);
        }

        self.emit(PsviEvent::EndElement {
            name: frame.reported,
            declaration: frame.declaration,
            line,
        });
    }

    fn check_content(&mut self, frame: &Frame<'a>, shown: &str, line: u32) {
        let ty = frame.type_id;

        // A simple type, or a complex type with simple content, validates its
        // character data. Everything else must have none of significance.
        let simple_target = if self.v.schemas[ty].is_simple() {
            Some(ty)
        } else {
            match self.v.schemas[ty].as_complex().map(|c| c.content) {
                Some(ContentType::Simple(t)) if !t.is_placeholder() => Some(t),
                _ => None,
            }
        };

        if let Some(target) = simple_target {
            // An element with no character content takes its declaration's
            // `default` or `fixed` value — the schema supplying what the
            // document left out, exactly as for an absent attribute. An
            // `xsi:nil` element never reaches here, which is right: nil and a
            // value constraint are alternatives, not a pair.
            let constraint = frame
                .declaration
                .and_then(|d| self.v.schemas[d].value_constraint.clone());
            let from_schema = constraint.is_some() && frame.text.is_empty();
            let lexical = match &constraint {
                Some(vc) if from_schema => vc.value().to_string(),
                _ => frame.text.clone(),
            };
            let value =
                match self
                    .v
                    .values
                    .validate_with(target, &lexical, &Scopes(&self.namespaces))
                {
                    Ok(v) => Some(v),
                    Err(e) => {
                        self.error(DiagCode::InvalidValue, line, format!("`{shown}`: {e}"));
                        None
                    }
                };
            // `fixed` is a constraint, not a default: content the document
            // did write may not differ from it. Compared in the value space,
            // so `1.0` satisfies a decimal fixed at `1.00`.
            if let (Some(vc), Some(v)) = (&constraint, &value) {
                if vc.is_fixed() && !from_schema {
                    let want = self
                        .v
                        .values
                        .validate_with(target, vc.value(), &Scopes(&self.namespaces))
                        .ok();
                    if want.as_ref() != Some(v) {
                        let msg =
                            format!("`{shown}` is fixed at `{}`, not `{lexical}`", vc.value());
                        self.error(DiagCode::InvalidValue, line, msg);
                    }
                }
            }
            self.record_identifiers(target, &lexical, frame.id_scope, line);
            self.fill_content_field(value.as_ref(), line);
            self.emit(PsviEvent::Text {
                value,
                type_id: target,
                lexical,
                from_schema,
                line,
            });
        } else {
            let mixed = self.v.schemas.content_is_mixed(ty);
            let fixed = frame
                .declaration
                .and_then(|d| self.v.schemas[d].value_constraint.as_ref())
                .filter(|c| c.is_fixed())
                .map(|c| c.value().to_string());
            // Mixed content fixed at a value is that text and nothing else.
            // There is no type to compare in, so it is compared as written.
            // An empty element takes the value, as one with a simple type does.
            if let Some(want) = fixed.filter(|_| mixed) {
                if frame.has_children {
                    self.error(
                        DiagCode::InvalidValue,
                        line,
                        format!("`{shown}` is fixed at `{want}`, so it cannot contain elements"),
                    );
                } else if !frame.text.is_empty() && frame.text != want {
                    let msg = format!("`{shown}` is fixed at `{want}`, not `{}`", frame.text);
                    self.error(DiagCode::InvalidValue, line, msg);
                }
            }
            if !mixed && !frame.text.trim().is_empty() {
                self.error(
                    DiagCode::UnexpectedText,
                    line,
                    format!("`{shown}` has element-only content, but contains character data"),
                );
            } else if mixed && !frame.text.is_empty() {
                // Character data in a mixed type is content, and until now no
                // PSVI consumer could see it: this branch only checked that it
                // was allowed. It carries no `value` because a mixed type has
                // no value space to parse it into, and it is not trimmed
                // because in mixed content whitespace is content.
                self.emit(PsviEvent::Text {
                    value: None,
                    type_id: ty,
                    lexical: frame.text.clone(),
                    from_schema: false,
                    line,
                });
            }
        }

        if let Some(m) = &frame.matcher {
            if !m.accepts_end() {
                self.error(
                    DiagCode::IncompleteContent,
                    line,
                    format!("`{shown}` ended before its content model was satisfied"),
                );
            }
        }
    }
}

/// The `xsi:type` an element carries.
fn xsi_type(attrs: &[RawAttr]) -> Option<&RawAttr> {
    attrs
        .iter()
        .find(|a| a.namespace.as_deref() == Some(XSI) && a.local == "type")
}

/// Text with its line endings as XML has them: `\r\n`, and `\r` on its own,
/// are one `\n` before anything else looks at them. A `&#13;` is not one, and
/// does not come through here.
///
/// Without this a value depended on the machine its document was saved on.
fn line_endings(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Reads an element's attributes with their prefixes resolved.
///
/// `Err` is a fatal error in the document's shape, for the caller to report
/// and stop on. An attribute the reader cannot make sense of used to be
/// dropped instead, so `<e a="1" a="2"/>` and `<e a=1/>` — neither of them a
/// well-formed document — validated without a word.
fn read_attributes(
    reader: &mut NsReader<&[u8]>,
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<Vec<RawAttr>, String> {
    let attrs: Vec<_> = e
        .attributes()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| attribute_error(e, &err))?;
    let out: Vec<RawAttr> = attrs
        .into_iter()
        .map(|a| {
            let (ns, local) = reader.resolver_mut().resolve_attribute(a.key);
            let local = String::from_utf8_lossy(local.as_ref()).into_owned();
            let namespace = match ns {
                ResolveResult::Bound(n) => std::str::from_utf8(n.as_ref()).ok().map(str::to_owned),
                // An attribute with no prefix is in no namespace, which is
                // ordinary. A prefix nothing declares is not: read as no
                // namespace, `p:a` was validated as the `a` the schema
                // declares, so a document XML rejects outright validated
                // clean.
                ResolveResult::Unknown(prefix) => {
                    return Err(format!(
                        "`{}:{local}` uses a prefix nothing declares",
                        String::from_utf8_lossy(&prefix)
                    ));
                }
                ResolveResult::Unbound => None,
            };
            Ok(RawAttr {
                namespace,
                local,
                // Attribute-value normalization is required by XML 1.0
                // §3.3.3 — tab, CR and LF become spaces — and is exactly the
                // difference between an attribute and element text.
                //
                // A reference it cannot resolve is an error, as in element
                // text. Falling back to the empty string validated a value
                // nobody wrote.
                value: a
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map(std::borrow::Cow::into_owned)
                    .map_err(|err| {
                        let name = String::from_utf8_lossy(a.key.as_ref());
                        value_error(&name, &err)
                    })?,
            })
        })
        .collect::<Result<Vec<RawAttr>, String>>()?;

    // The reader above compares the names as written, which leaves the pair
    // two prefixes for one namespace make: `a:x` and `b:x` are one attribute
    // twice, and Namespaces in XML §5.3 forbids that as much as `x` twice.
    // Both were accepted, and the attribute was then validated twice over.
    // Most elements carry two or three attributes, where a pairwise scan
    // beats building a table; a document is untrusted input, so the wide case
    // gets the table rather than a quadratic scan.
    let mut seen = FxHashSet::default();
    for (i, a) in out.iter().enumerate() {
        let key = (a.namespace.as_deref(), a.local.as_str());
        let repeated = if out.len() > 8 {
            !seen.insert(key)
        } else {
            out[..i]
                .iter()
                .any(|b| (b.namespace.as_deref(), b.local.as_str()) == key)
        };
        if !repeated {
            continue;
        }
        let name = e.name();
        let shown = String::from_utf8_lossy(name.as_ref());
        return Err(match &a.namespace {
            Some(ns) => format!(
                "`{{{ns}}}{}` appears twice on `{shown}`, under two prefixes; \
                 two attributes may not share a name",
                a.local
            ),
            None => format!(
                "`{}` appears twice on `{shown}`; two attributes may not share a name",
                a.local
            ),
        });
    }
    Ok(out)
}

/// Says what is wrong with an attribute, in the document's own words.
///
/// The reader reports a byte offset into the start tag, which is no use to
/// anyone reading a document: this names the element, and the attribute where
/// the offset points at one.
fn attribute_error(e: &quick_xml::events::BytesStart<'_>, err: &AttrError) -> String {
    let tag = e.as_ref();
    let shown = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    // The run of name characters at an offset, which for a duplicate is the
    // attribute's name and for an unquoted value is the value itself.
    let token = |at: usize| {
        let rest = tag.get(at..).unwrap_or_default();
        let len = rest
            .iter()
            .position(|b| b.is_ascii_whitespace() || matches!(b, b'=' | b'/' | b'>'))
            .unwrap_or(rest.len());
        String::from_utf8_lossy(&rest[..len]).into_owned()
    };
    match err {
        AttrError::Duplicated(at, _) => format!(
            "`{}` appears twice on `{shown}`; two attributes may not share a name",
            token(*at)
        ),
        AttrError::UnquotedValue(at) => format!(
            "the value `{}` on `{shown}` is not quoted; XML requires `\"` or `'` around one",
            token(*at)
        ),
        // The offset points past the attribute's name rather than at it, so
        // the reader's own words are as close as this gets.
        other => {
            let said = other.to_string();
            let said = said
                .split_once(": ")
                .map_or(said.as_str(), |(_, rest)| rest);
            format!("`{shown}` has a malformed attribute: {said}")
        }
    }
}

/// Says what is wrong with an attribute's value: in practice, a reference
/// that resolves to nothing. The reader's own words for one carry byte
/// ranges into the value.
fn value_error(name: &str, err: &quick_xml::Error) -> String {
    match err {
        quick_xml::Error::Escape(EscapeError::UnrecognizedEntity(_, entity)) => {
            format!("in `{name}`: {}", unexpandable(entity))
        }
        quick_xml::Error::Escape(EscapeError::UnterminatedEntity(_)) => format!(
            "`{name}` holds an `&` that starts no reference; write a literal one as `&amp;`"
        ),
        other => format!("`{name}` has a malformed value: {other}"),
    }
}

fn unexpandable(entity: &str) -> String {
    format!(
        "cannot expand the entity reference `&{entity};`; only the five XML \
         predefines and character references are resolved"
    )
}

/// Whether text outside the root element is only what XML allows there:
/// whitespace as XML defines it, which is narrower than Unicode's.
fn is_blank(text: &str) -> bool {
    text.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

/// The five entities XML predefines. Anything else is declared in a DTD,
/// which this reader does not process.
fn predefined_entity(name: &str) -> Option<&'static str> {
    match name {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        _ => None,
    }
}

/// Whether values of this type can be document-scope identifiers.
///
/// A union cannot be answered from the type alone — which member matched
/// decides — so it defers to the value.
fn id_kind(values: &ValueValidator<'_>, ty: TypeId) -> Option<IdKind> {
    if values.members(ty).is_some() {
        // Only worth asking per value if some member could be one. A list
        // among them counts by its items, and is not looked into further than
        // that: its item type may be a union as well, which is among these.
        return union_members(values.schemas(), ty)
            .into_iter()
            .flat_map(|m| {
                let item = values.item_type(m);
                std::iter::once(item).chain(union_members(values.schemas(), item))
            })
            .any(|m| values.members(m).is_none() && id_kind(values, m).is_some())
            .then_some(IdKind::PerValue);
    }
    match nearest_builtin(values.schemas(), ty) {
        Some(crate::datatypes::Builtin::Id) => Some(IdKind::Defines),
        Some(crate::datatypes::Builtin::IdRef | crate::datatypes::Builtin::IdRefs) => {
            Some(IdKind::References)
        }
        Some(crate::datatypes::Builtin::Entity | crate::datatypes::Builtin::Entities) => {
            Some(IdKind::Entity)
        }
        _ => None,
    }
}

/// Whether `member` is one of `union`'s member types, or derives from one.
///
/// Union membership is not derivation — the base chain does not record it —
/// but a value of a member type *is* a value of the union, which is what
/// makes two declarations consistent.
fn in_union(schemas: &Schemas, union: TypeId, member: TypeId) -> bool {
    union_members(schemas, union)
        .into_iter()
        .any(|m| m == member || schemas.derives_from(member, m))
}

/// The unparsed entities an internal DTD subset declares.
///
/// Only those with `NDATA` count: a parsed entity is text the reader expands,
/// while an *unparsed* one names external content the document merely points
/// at, and naming one is the whole meaning of `xs:ENTITY`.
fn unparsed_entities(doctype: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = doctype;
    while let Some(at) = rest.find("<!ENTITY") {
        rest = &rest[at + "<!ENTITY".len()..];
        let Some(end) = rest.find('>') else { break };
        let decl = &rest[..end];
        rest = &rest[end + 1..];
        let mut words = decl.split_whitespace();
        let Some(name) = words.next() else { continue };
        // `<!ENTITY % foo ...>` is a parameter entity, not this.
        if name == "%" {
            continue;
        }
        if decl.split_whitespace().any(|w| w == "NDATA") {
            out.push(name.to_string());
        }
    }
    out
}

impl Schemas {
    /// Builds an [`DocumentValidator`] over this schema.
    pub fn document_validator(&self) -> DocumentValidator<'_> {
        DocumentValidator::new(self)
    }
}

# AI Contributor Guide: xsdkit

> **This is the canonical AI/agent guide.** `CLAUDE.md` and `GEMINI.md` are
> thin pointers to this file — edit **this file only**, so all AI tools stay
> in sync.

## Project Overview

- **Crate:** `xsdkit` is a **generic XSD reader** — it parses W3C XML Schema
  into a queryable **schema component model**. Python bindings are the next
  phase and are first-class, not an afterthought.
- **Stack:** Rust (edition 2024), `roxmltree` (schema documents),
  `encoding_rs`, `fxhash`, `pyo3` (behind the `python` feature), `serde`
  (behind the `serde` feature), and `quick-xml` for instance reading.

**Two XML libraries, on purpose.** Schema loading needs random access —
lookahead into children before deciding, three passes over one subtree,
`appinfo` captured verbatim — and runs once per schema, so it uses
`roxmltree`. Instance validation (P4) is strictly forward over unbounded
input, so it will use `quick-xml`, as `xml2arrow` does. Same split
CodeSynthesis ships deliberately (C++/Tree vs C++/Parser). The cost is near
zero: `roxmltree` has no transitive dependencies. The risk to watch is that
the two libraries have subtly different XML-level semantics — entity handling,
whitespace, DTD acceptance — so where that matters it must be a documented
contract, not an accident.
- **Not in this crate:** generating a config or a binding for some particular
  downstream reader. That belongs in a library of its own. Never add a
  dependency on one here — someone with an XSD problem and no interest in your
  output format must still want this crate.
- **No interpretation of conventions the standard does not define.** Where a
  schema family encodes something of its own — in `appinfo`, in an attribute
  name, in a type-naming scheme — the crate exposes the facts and stops. Any
  built-in detection would be a heuristic: right most of the time, silently
  wrong the rest, and a silently wrong answer is worse than no answer.
- **Design rationale:** `DESIGN.md`. Read Part I before touching the model —
  most XSD bugs come from not knowing the spec, not from bad Rust.

**Core philosophy:**
- **The component model is the product.** Validation and every other
  consumer are built on it. Nothing may shortcut back into the document
  syntax.
- **Compile once, query many.** `Schemas` is immutable and reusable.
- **Collect diagnostics, never bail on the first.** A schema author fixing a
  40-file import graph needs the whole list.
- **Correctness over cleverness:** silently wrong components are the worst
  failure mode. Prefer a structured diagnostic over a guess.

## Architecture & Data Flow

Four phases, in strict order:

1. **Load** (`load.rs`) — `roxmltree` reads each document into components.
   References are **not** resolved here: a `ref`/`base`/`type` becomes a
   placeholder id plus an entry in `Loader::fixups`. This linker split is the
   only thing that copes with circular import graphs.
2. **Compile** (`compile.rs`) — ordered steps, each finishing before the
   next begins: `resolve_references` → `bound_model_groups` →
   `merge_attribute_groups` →
   `resolve_simple_content` → `check_cycles` → `build_substitution_closure`.
   Order is load-bearing; attribute groups cannot flatten before their
   references resolve.
3. **Content** (`content.rs`) — every complex type's particle tree compiles
   to a Glushkov position automaton. Runs against the *assembled* `Schemas`
   so it can expand substitution groups while building.
4. **Query** (`model.rs`, `content.rs`) — `Schemas`, immutable, `Send + Sync`.

`SchemaSetBuilder` and `Schemas` are separate types so an unresolved
`Schemas` is not representable — .NET needs an `IsCompiled` flag because C#
cannot express this.

## Critical Rules (MUST follow)

### 1. Arenas and ids
- Components live in `Arena<T>` and are named by `Copy` u32 ids. **Never**
  introduce `Rc`/`RefCell` — schemas are cyclic graphs and it would poison
  every signature with lifetimes and leak.
- `Id::PLACEHOLDER` is `u32::MAX` and exists **only** between load and
  resolve. `prune_placeholders` guarantees none reaches a `Schemas`; the
  `Index` impls `debug_assert!` on it. If you add a reference kind, add its
  `Fixup` variant *and* its pruning.

### 2. Diagnostics
- Use `Diagnostic` / `DiagCode` — never stringly-typed errors. **`DiagCode`
  string values are permanent**; adding a variant is fine, renumbering is
  not.
- Every diagnostic needs a `Span`. A diagnostic without a source location is
  a bug report the user cannot act on.
- Errors and warnings are both collected; `Conformance::Lax` downgrades
  violations that still permit building components.

### 3. Content models
- **UPA is automaton determinism.** A content model is 1-unambiguous exactly
  when no state has two out-transitions with overlapping labels. Do not write
  a separate UPA checker; extend the overlap test instead.
  `PairFinder` decides which pairs `overlap` is asked about — two elements
  only through a name they share, a wildcard with everything — so it must
  stay a superset: a candidate that can overlap without sharing a name has to
  be paired there as well, or the ambiguity is missed in silence.
  `the_pair_finder_misses_no_overlapping_pair` checks it against asking every
  pair.
- **Occurrence ranges are unrolled, not counted.** `a{2,4}` becomes three
  positions. This keeps the automaton ordinary — no counter machinery — and
  it is what makes `a{2,2}, a` correctly *not* a UPA breach, where collapsing
  bounds to `+` would report a false positive.
- **Two budgets, for two different blowups.** `MAX_UNROLL` (64 copies) bounds
  the *quadratic* cost of unrolling; `MAX_POSITIONS` (4096) bounds total model
  size and is deliberately far looser, because a flat sequence of hundreds of
  distinct elements is ordinary. Past either, the range is widened to
  unbounded and `approximated` is set, which downgrades UPA findings on that
  model to warnings. Widening only ever *adds* reachable positions, so an
  approximated model accepts a superset — false positives, never false
  negatives.
- **Extension appends, restriction replaces — for *content*.** 
  `effective_particles` walks the base chain and stops at the first
  restriction step.
- **Attributes are different: *both* derivation methods inherit them.**
  Extension adds uses; restriction may only narrow one already present or
  remove it with `use="prohibited"`. `merge_inherited_attributes` folds the
  chain, and an own use replaces the inherited one for the same name. Getting
  this wrong is invisible on synthetic schemas and fatal on real ones: GML's
  whole measure family is *vacuous* extensions of `gml:MeasureType`, so every
  measure type reported no `uom` at all. Building from a
  type's own particle alone silently loses every inherited child; a real
  schema catches this immediately (`xs:keyref` adds only an attribute).
- **`xs:all` gets counters, not an automaton.** Interleaving `n` members is
  `n!` paths as a regex; per-member counts are smaller and are what the spec
  actually describes.
- The matcher simulates an NFA rather than determinising, so a model that
  breaches UPA still matches — which is what `Conformance::Lax` needs.
- **A failed step must not move the matcher.** Open content can accept a child
  the declared model rejects, so `step_automaton` leaves `active` alone when
  no position matches. Assigning an empty `active` and *then* trying open
  content loses the position the next child needs — the model accepted the
  wildcard and then rejected everything after it.
- **A wildcard must match names the schema never interned.** That is what
  wildcards are *for*, so matching cannot go through `QName` alone: an
  un-interned URI is not `None` (which means *no* namespace), it is simply
  not one of the enumerated ones. `NamespaceConstraint::admits_uri` and
  `ContentMatcher::step_foreign` are that path; the validator takes it
  whenever `Schemas::qname` returns `None`.
- **`lax` assesses what it cannot declare; `skip` does not look.** An element
  a `lax` wildcard admits with no global declaration is assessed as
  `xs:anyType` — attributes against its lax attribute wildcard, children laxly
  in turn, text as mixed content — so a globally declared element deep inside
  is still checked, and everything reaches the PSVI. `match_in_parent` says
  so with `(None, false)`; `(_, true)` is reserved for `skip` and for an error
  already reported, whose subtree is left alone. `lax` used to share the skip
  path, which kept documents valid and dropped their content from `decode`.
- **XSD 1.1 is opt-in** via `Version::Xsd11`, and it *relaxes* rules as well
  as adding syntax — an element competing with a wildcard is a UPA breach in
  1.0 and legal in 1.1. Default is 1.0: the stricter reading, and what most
  shipping schemas are.
- **Open content lives beside the model, not in the automaton.** Interleaved
  open content is the shuffle of the declared language with the wildcard's,
  which a position automaton cannot express — but the matcher decides it in
  one extra check.

### 4. Behavioral contracts (pinned by tests — do not "fix" these)
- **`whiteSpace` applies before lexical parsing.** It is the only difference
  between `xs:string` and `xs:token`, and why `<v> 42 </v>` parses as
  `xs:int`.
- **Patterns OR within a restriction step, AND across steps.**
  `FacetSet::patterns` is `Vec<Vec<String>>` for exactly this reason.
- **A pattern that is not enforced is reported, never dropped.** Each
  restriction step's patterns compile once, on the type that wrote them, and
  a step that will not compile is a diagnostic at that type: `XSD1306` when it
  is not an XSD regular expression, `XSD1104` when it is valid and the `regex`
  crate refuses it (a warning under `Conformance::Lax`). They used to be
  dropped without a word — the schema built clean, the type accepted anything,
  and `saxonData/Simple/simple021` (`[^]`) was accepted as a valid schema. A
  step that fails no longer takes the type's other steps with it.
- **An unknown Unicode block matches every character, with a warning.** XSD
  1.1 §G.4.2.4 says so, and lets a processor refuse the name only at the
  user's request. XSD 1.0 lists its blocks, so read as 1.0 an unknown name is
  an invalid pattern (`XSD1306`), which the W3C suite's `reK88` expects. The
  block table is `src/regex/blocks.rs`, generated from the `Blocks.txt` of the
  Unicode version the `regex` crate implements (16.0.0) by
  `scripts/generate-unicode-blocks.py`, plus the three Unicode 3.1 names XSD
  1.1 asks processors to keep. Bump it with the crate. A block is emitted as a
  class of its own, so `\P{IsX}` nests correctly inside `[...]`; the category
  names are XSD's fixed grammar, not whatever the `regex` crate accepts.
- **A translated pattern means what the XSD one means, part by part.** Every
  escape is translated once, the same inside a class and out, and anything
  that names a set is emitted as a bracketed class or a `\p{…}`, which reads
  the same on its own and nested: `[a\D]` became `[a^0-9]`, a literal `^`,
  when negated escapes were spliced into a class as contents. A literal is
  escaped whenever the crate gives it a meaning — `&&`, `--` and `~~` are set
  operations inside its classes. `.` is `[^\n\r]`, `\d` is `\p{Nd}` and `\w`
  is `[^\p{P}\p{Z}\p{C}]`, never the crate's own. A subtraction nests both
  sides whole, `[[^G]&&[^[C]]]`, so each negation stays on its own set.
  Nothing outside XSD's grammar is read as a literal: a quantifier with
  nothing to repeat is refused, so `.*?` and `(?:a)` are invalid patterns
  rather than ones that quietly want a `?`. Hyphens in a class follow XSD 1.1
  §G.4.1, and read as 1.0 an unescaped `-` may only open or close the group,
  as XSD 1.0 §F.1 says; the translator is told the version for that and for
  unknown blocks, and nothing else differs.
  `python/tests/test_pattern_differential.py` checks generated patterns
  against libxml2 and elementpath by vote, since each is wrong somewhere the
  other is not, and its docstring lists what both get wrong and so is not
  generated.
- **A pattern is matched over a compressed alphabet** (`src/regex/alphabet.rs`):
  characters it cannot tell apart share a symbol, and the value is rewritten
  before matching. Spelled out, `\w{1,255}` needed 16 MiB and was refused.
  Never print an `Hir` to get a pattern back: `regex-syntax` writes `(?:a+)?`
  as `a+?`, which is a lazy `a+`.
- **Never recurse along references between components.** `max_depth` bounds
  XML nesting, but a chain of references is as long as its author likes, and a
  stack overflow aborts the process. Use `references_first` in `compile.rs`,
  or `validate::union_members`. Following a `GroupRef` recursively is safe
  only after `bound_model_groups` has cut the circular and oversized ones. And
  visit each component once: one naming another twice doubles the work per
  level. `tests/limits.rs`, module `references`, holds a case for each.
- **The innermost enumeration wins**; a restriction may only narrow.
- **Chameleon includes** key the document cache on `(uri, coerced_ns)`, never
  on `uri` alone. The same file yields different components per includer.
- **`xs:override` replaces *any* top-level component; `xs:redefine` only
  four.** They share `read_modifications`, which handled just the types and
  the two kinds of group — so an `<xs:element>` inside an override fell
  through to "ignoring unrecognised" and the overridden document's own
  declaration stayed in force. Element, attribute and notation are accepted
  there now, and still refused inside a redefine.
- **Inside `xs:redefine`, a reference to the name being redefined means the
  *original*.** `<complexType name="T"><extension base="T">` extends the
  included T, not the one being declared. `capture_originals` snapshots them
  and `pin_self_references` resolves those fixups immediately, before the new
  component takes the name. `xs:override` has no such rule — its references
  mean the new components — which is why the two share a reader but differ in
  one argument.
- **The `xml:` prefix is bound implicitly**, and `xml:lang`/`space`/`base`/`id`
  are predeclared. A schema must not need to fetch `xml.xsd`.
- **Facets under a `simpleContent` restriction declare a type of their own.**
  Written with no `xs:simpleType` wrapper, they narrow the base's simple type,
  so the loader builds an anonymous simple type for them. Its base is what the
  *complex* base validates against, which is not known until the simple-content
  chain can be walked — so these wait in `Loader::simple_content_facets` and
  `resolve_simple_content` fills them in before its own walk. Reading them as
  nothing, which is what used to happen, made the whole restriction do nothing.
- **`##other` bars no namespace as well as the target one**, and only
  `##other` does. XSD 1.0 says so in *Wildcard allows Namespace Name* clause
  2.3, 1.1 by putting absent in the set: a wildcard meaning "somebody else's
  namespace" does not mean "unqualified". `notNamespace` is the opposite case
  — it bars what it lists, and `##local` is how it names absent — so the rule
  belongs on the `##other` arm of `read_wildcard` and nowhere else. A test
  used to assert the permissive reading; it was recording the implementation,
  which is what §3's warning about writing expectations from the code is
  about.
- **`read_facets` is shared by both restriction shapes.** A `simpleContent`
  one legitimately carries `xs:attribute`, `xs:attributeGroup`,
  `xs:anyAttribute` and `xs:assert` beside its facets. `not_a_facet` is the
  single list of those; it is consulted twice in that function, and extending
  only one of the two turns a legal attribute into an invalid-value error.
- **Attribute wildcards combine two ways, in opposite directions.** Those
  arriving from `xs:attributeGroup` references are **intersected** into the
  type's own — an attribute must satisfy every wildcard that reached the type.
  Extension then **unions** the result with the base's, because an extension
  may only widen; restriction states its wildcard in full and keeps only what
  it declared. Both live in `compile.rs`; the operations are
  `NamespaceConstraint::intersect` / `union`.
- **Substitution blocking belongs in the admits sets, not the matcher.**
  Whether a member may stand in for a head is static, so
  `permitted_substitutes` filters the group once at build time and
  `ContentMatcher` stays unaware.
  The blocking constraint is the head element's `block` *unioned with its
  type's* — a type can refuse to be restricted into a substitute while the
  element says nothing. And the derivation chain is only walked when a method
  is actually barred: a member's type need not derive from the head's at all,
  which is a schema-validity question answered elsewhere, and requiring it
  here threw out a legal substitution the tests already pinned.
- **An `xs:ID` binds to an *element*, not to a value.** Two different elements
  may not claim one; a single element repeating it across two attributes is a
  binding with one member and is legal, which XSD 1.1 spells out and the
  suite's own annotation states. Frames carry an `id_scope` for this. Two
  suite documents disagree — `saxonData/Id/id003.v01` and `id004.v01` put the
  same value on two sibling elements and expect valid — but they contradict
  their own negative counterparts, which add a *third* element carrying that
  value and expect invalid. No rule counting distinct elements satisfies both,
  so the specification wins and those two stay as false alarms.
- **A sibling declaration governs over a global one.** When a wildcard admits
  a name the content model also writes out, that model's declaration is the
  one the element is validated against — the wildcard does not reach past a
  declaration already standing beside it. `wild064` is the case: local
  `xs:integer`, global `xs:decimal`, and `93.7` has to fail.
- **Element Declarations Consistent is *dynamic* in XSD 1.1.** 1.0 rejected a
  schema where a wildcard could admit a name the model also declares; 1.1
  accepts it and reports the clash only when a document reaches it, which is
  why `Content::sibling_decls` exists and the check lives in
  `match_in_parent`. Consistent means *related*, not identical — a value of
  one can be a value of the other — and that covers derivation in either
  direction **and union membership**, which the base chain does not record.
  Narrowing it to "types differ" rejects `xs:positiveInteger` beside
  `xs:integer`; narrowing it to derivation alone rejects a union beside one of
  its own members.
- **`xs:ENTITY` reads the one part of a DTD that matters to it.** A value must
  name an *unparsed* entity — declared with `NDATA`, pointing at content the
  document does not contain. A parsed entity is text the reader expands and
  does not count, and `<!ENTITY % x ...>` is a parameter entity, not this.
  `unparsed_entities` in `instance.rs` scans the internal subset for exactly
  that and nothing else.
- **The XPath in an identity constraint is not XPath.** Appendix I defines a
  tiny subset — an optional `.//`, child steps, and an attribute as a field's
  last step — so no engine is needed; `src/identity.rs` is the whole of it.
  Paths are parsed at *load* time, because their prefixes bind in the schema
  document, and an unprefixed name in one is in **no** namespace whatever the
  default declaration says. Matching is against the stack of open elements,
  never a tree: a scope opens on the element carrying the constraint, a target
  when the names below it spell the selector, and the tuple settles when the
  target closes.
- **Keys compare as values, and every field must be typed the same way.**
  `07:00:00Z` and `02:00:00-05:00` are one key, and a one-item list equals the
  value it holds. Filling attribute fields from raw text while element fields
  carry typed values makes `Integer(12)` and `String("12")` two keys — which
  is why they come from `AttributePsvi` rather than from a global-declaration
  lookup that a locally declared attribute would miss.
- **A key is hashed as a `KeyValue`, not compared as a `Value`.** `KeyValue`
  is the value reduced to what equality looks at, so it derives `Eq` and
  `Hash` and the two cannot disagree. Comparing keys pairwise made forty
  thousand of them take four seconds. A new `Value` variant needs an arm
  there, and the test beside it checks every datatype against the pairwise
  rule it replaced. The table uses the standard library's keyed hasher: the
  keys come from the document, and one written to collide would bring the
  scan back.
- **A field selects one node or none.** Every alternative of its path is
  tried, and a second node is `XSD2020`. Two alternatives naming the same node
  are one.
- **Identifier roles are settled per *token*, not per value.** A list's item
  type is what each whitespace-separated token validates against, and when
  that item type is a union the member is resolved for each token separately.
  Asking the *list* type for its union members finds none — a list has none —
  so `list of (IDREF | integer)` recorded nothing at all until this was fixed.
- **Whether a union value is an identifier depends on the member that
  matched**, not on the type: members are tried in declaration order and the
  first that validates wins, so `union of (integer, boolean, ID)` makes `abc`
  an ID and leaves `123` an integer. `nearest_builtin` finds nothing on a
  union, so `IdKind::PerValue` defers the question to the value.
- **`processContents` decides what happens inside a wildcard.** `skip` looks
  no further, `lax` validates against a global declaration when one exists,
  `strict` requires one. `ContentMatcher` knew a wildcard had matched only by
  returning `matched() == None`, which is indistinguishable from matching
  nothing useful, so it carries `matched_wildcard()` alongside — set on all
  four step paths (named and foreign, automaton and `xs:all`) and on the
  XSD 1.1 open-content path, which is a wildcard with a mode of its own.
  Treating every wildcard as `skip` left a hole where nothing was checked, and
  the W3C's own NIST datatype tests sit inside one. The same rule applies to
  `xs:anyAttribute`, through `wildcard_for_attribute` — which returns the mode
  rather than reporting, so the caller can find the declaration, validate
  against it, and put it in the PSVI.
- **A wildcard's presence is not permission.** `report_unknown_attribute` must
  test the namespace constraint, by URI rather than by interned id — a
  wildcard exists to admit names the schema never declared, so `admits_uri`
  is the right question and `admits` is not. Accepting on `wildcard.is_some()`
  hid the missing attribute-group intersection above for as long as it stood,
  and made 112 W3C documents look like a harness problem.
- **A reference is its own parser event.** `quick-xml` reports `&amp;` and
  `&#233;` as `Event::GeneralRef`, *not* as part of the surrounding
  `Event::Text`. A `match` that falls through on them reads `caf&#233;` as
  `caf` with no diagnostic. The five XML predefines and character references
  are resolved in `instance.rs`; anything else needs a DTD and is reported.
- **The reader does not check a document's shape.** `quick-xml` reads a second
  root element, or text, a reference or CDATA beside the root, as happily as
  anything else. `drive` tracks when the root has ended and reports all of
  them as `MalformedXml`, and stops reading, as XML's fatal errors require.
  Content before the root is only reported once an element follows it: text
  with no element at all is still "no root element", with the hint about
  passing a file name.
- **Nor do its attributes check themselves.** `e.attributes()` yields a
  `Result`, and the errors it carries — a name twice, a value with no quotes
  around it — were dropped with `filter_map(Result::ok)`, so documents XML
  refuses validated clean. `read_attributes` returns them, and it adds the two
  checks the reader cannot make: one namespace under two prefixes is still one
  attribute twice, and a prefix nothing declares is a fatal error rather than
  a name in no namespace. That last one matters most: read as no namespace,
  `p:id` was validated as the `id` the schema declares.
- **An empty element takes its declaration's `default` or `fixed` value**, the
  same way an absent attribute does, and `PsviEvent::Text::from_schema` says
  so. Whitespace is content, not absence, so `<n> </n>` does not take one.
  `fixed` also constrains content the document *did* write, compared in the
  value space — `1.0` satisfies a decimal fixed at `1.00`.
- **`xsi:nil` is the declaration's to allow.** A declaration that is not
  `nillable` admits no `xsi:nil` at all, `"false"` included, and a `fixed`
  one cannot be nil; either is `XSD2019`, and the element's content is then
  checked as though the attribute were absent. It used to be read without
  asking the declaration, so any element could be marked nil and emptied of
  whatever its content model required. A nil element may hold no child
  elements and no text, whitespace included — Saxonica's `all004.n02` and
  libxml2 both say so — and `PsviEvent`'s `nil` is true only when the
  element really is nil, not whenever the attribute says `true`.
- **An `xs:boolean` attribute has four spellings.** `mixed`, `nillable`,
  `abstract`, `appliesToEmpty` and `xsi:nil` all take `true`, `false`, `1` and
  `0`, and the value is whitespace-collapsed first. Read them with `flag()` in
  `load.rs`, never `== Some("true")` — the W3C suite writes `mixed="1"`, and
  comparing against one spelling turned a mixed content model into an
  element-only one.
- **Mixedness is inherited through a vacuous extension.** An
  `<xs:extension>` whose own content is empty takes the base's content type
  whole, so a type that adds only attributes to a mixed base is mixed without
  saying so. `Schemas::content_is_mixed` walks for it; restriction states its
  content in full, so the walk stops there — the same rule the effective
  particles follow.
- **`xsi:type` is subject to `block`, and the block reaches the whole chain.**
  The element declaration's `block` and the declared type's, unioned, forbid
  the named derivation method at *every* step from the chosen type up to the
  declared one — `block="extension"` stops a restriction of an extension of
  that type, not just a direct extension. An abstract type cannot be the type
  in force at all, whether declared or chosen.
- **A union's member stands in for it, unless the union has facets.** The rule
  is `chooses_member` in `validate.rs`, for `xsi:type` and for restricting a
  content model alike. XSD 1.0 does not state the exception and the W3C suite
  expects it there too, or choosing the member would step around the facets.
- **A restricted list or union is still one.** `SimpleType::variety` says
  `Atomic` for it, since a type stores only what it declares. Ask
  `effective_variety`, or `ValueValidator::item_type` and `members`; asking
  the type itself took the values of a restricted `xs:IDREF` list out of the
  ID/IDREF check.
- **Redeclaring a built-in is not a duplicate-global error.** The
  schema-for-schemas declares all 50; ours win so `Schemas::builtin` stays a
  stable handle.
- **Local declarations are not globally addressable.** `{name, ns}` keys
  global components only; locals carry `Scope::Local(TypeId)`.
- **Seven symbol spaces.** `Foo` the type and `Foo` the element never collide.
- **Internal DTD subsets are accepted**; external entities are impossible
  because `roxmltree` performs no I/O. Do not "harden" this by rejecting
  DTDs — it would reject the W3C's own schema.

### 5. Performance
- **A line number must never cost a scan.** Every component carries a `Span`,
  so the loader asks for a line once per declaration. `roxmltree`'s
  `text_pos_at` counts newlines from the start of the document on each call,
  which turns that into O(n²) — a 1600-element schema took **2.8 s**, and
  8 ms once `LineIndex` (built once per document, binary-searched per lookup)
  replaced it. `tests/performance.rs` pins the shape: 4× the input must not
  cost more than 8× the time. If you add a per-node query to the loader, check
  what it costs on the *whole* document, not on one node.
- **A value check must not rebuild what the schema already settled.** Every
  validation builds a `ValueValidator`, and each one used to compose every
  type's facets and compile every pattern in the schema — 20 ms a call against
  two thousand patterns, for a one-element document, from Rust and from every
  Python entry point alike. That work is `PreparedTypes`, built once while the
  schema compiles and kept on `Schemas` in a `OnceLock` that serde skips (a
  compiled regex has no wire form, so a deserialized schema rebuilds it on
  first use). `tests/performance.rs` holds 200 validations to the same cost
  against four times the patterns.
- **A content model costs its follow relation, and no more.** A repeated
  choice of *n* elements, or a sequence of *n* optional ones, has close to
  *n²* edges, so quadratic is the floor. It was cubic twice over: the UPA check
  compared every pair of every state's targets, building a hash set for each
  comparison, and `Builder::link` asked each follow row whether it already
  held an edge with `contains`. A thousand elements took 6.4 s as a sequence
  and 19 s as a choice; they take 10 ms and 5 ms. `PairFinder` and a bitset per
  follow row are why, and both keep the output identical — the same
  diagnostics, and the same follow rows in the same order, which is the order
  the matcher tries them in.

### 9. Security
- Network fetching is **opt-in**: `FileResolver` refuses `http(s)://`.
- Every graph walk needs a bound: `MAX_DEPTH` for includes, `nodes_limit` per
  document, cycle guards in `base_chain` and `check_cycles`.
- **Anything that recurses per level of XML nesting needs a depth bound in
  front of it**, because a stack overflow aborts the process. `roxmltree`
  recurses, and so does the loader. `nesting_depth` measures a schema document
  before it is parsed — counting start tags its DTD could insert through an
  entity — against `max_depth` (default 256, sized for a 1 MiB stack in a
  release build; debug builds spend several times as much per level, so a test
  that loads anything deep runs on a thread with a large stack). The instance
  reader caps nesting at `MAX_INSTANCE_DEPTH` (10,000): quick-xml's namespace
  resolver counts levels in a `u16` and misresolves past 65,535.
- **`xs:anyType` has a particle**: a sequence holding one lax `##any` wildcard,
  repeated, in mixed content. The restriction check skips it as a base —
  everything restricts the ur-type — and an explicit extension of it inherits
  the wildcard, as XSD 1.0 §3.4.2 says it does. An extension whose base does
  not resolve is turned into a restriction of the `xs:anyType` stand-in, so it
  inherits nothing: extending the stand-in reported its wildcard as an
  ambiguous content model on top of the missing reference.

## Public API & Compatibility

`src/lib.rs` re-exports are the public API. `SchemaSetBuilder`, `Schemas`,
`Diagnostics`, `Resolver` and the component types are the surface to keep
stable. Component structs have public fields on purpose — this is a model to
be read. Adding a field is breaking for struct-literal construction; call it
out in the PR.

## Releasing

**One version number.** It lives in `version` under `[package]` in
`Cargo.toml`; `pyproject.toml` declares `dynamic = ["version"]` and maturin
reads it from there. Nothing else needs bumping, and
`.github/workflows/release.yml` refuses a tag that disagrees with it — a
mismatch would publish a wheel whose filename contradicts its own metadata,
and the version is burned either way, since neither registry lets one be
reused.

**Cutting a release.**

1. Tag a commit CI is green on. The release workflow does not re-run the
   test matrix; it builds wheels and runs `python/tests` against each of
   them. `ci.yml` triggers on pushes to `main`, not on tags.
2. Bump `version` in `Cargo.toml`, and run the gate.
3. `cargo publish --dry-run` — it packages and builds from the packaged
   copy, which is the one check that sees what a consumer will get rather
   than what your working tree holds.
4. `git tag -a v0.1.0 -m "..." && git push origin v0.1.0`. That builds
   thirteen wheels — eight abi3 ones (glibc and musl × x86_64 and aarch64,
   macOS and Windows on both architectures) and five for free-threaded 3.14t
   (glibc on both, macOS arm64, Windows on both) — runs the Python suite
   against every one of them — the
   ones its build runner cannot execute on an ARM runner, in Alpine or under
   Rosetta — publishes them to PyPI only once all have passed, and cuts a GitHub release
   with the artifacts attached — `pyproject.toml` advertises that page as
   the changelog, so it has to exist.
5. `cargo publish`. This one is deliberately manual: it cannot be undone —
   a version can be yanked but never deleted, and the name is claimed for
   good.

**One wheel per platform, not per Python.** The extension is built against
the stable ABI (`abi3-py310`), so one wheel serves 3.10 upward. That is why the
matrix has no Python dimension — except for free-threaded CPython, which has no
stable ABI before 3.15 (`abi3t`). PyO3 builds a version-specific extension for
a free-threaded interpreter even with `abi3-py310` on, so the `-ft` rows build
one 3.14t wheel each; 3.15t will need rows of its own, or `abi3t-py315`.
`#[pymodule]` leaves `gil_used` at its default, false, which is what keeps the
GIL off when a free-threaded interpreter imports the module, and
`test_importing_xsdkit_leaves_the_gil_off` fails if that ever stops holding.

**One-time setup, before the first tag.**

- On PyPI, add a *pending* trusted publisher for the project: owner
  `mluttikh`, repository `xsdkit`, workflow `release.yml`, environment
  `pypi`. Pending is the right kind — the project does not exist on PyPI
  until the first upload creates it.
- In the repository settings, create the `pypi` environment the workflow
  names. Protection rules on it are worth having: it is the gate between a
  tag and a permanent upload.
- `cargo login` locally for step 5. No crates.io token belongs in the repo,
  because nothing in CI publishes the crate.

**`cargo-semver-checks` runs in CI** against the newest version on crates.io,
which is why it could not exist before 0.1.0 was published. It checks the
default feature set plus `serde` — deliberately not `--all-features`, which
would turn on `extension-module` and link libpython.

It catches the break nobody meant to make: the component structs have public
fields on purpose, so adding one is breaking for anyone constructing by
literal. Deliberate breakage before 1.0 is fine — bump the minor version,
which is the major under Cargo's 0.x rules, and the check passes.

`public-api` is the same argument, deferred to 1.0.

## Conformance

`tests/w3c_suite.rs` runs the **W3C XML Schema Test Suite** — 5,737 schema
cases from NIST, Microsoft, IBM, Sun, Boeing and Saxonica. It is 231 MB
checked out and not vendored; point `XSDTESTS` at a clone of
<https://github.com/w3c/xsdtests> and it runs, otherwise it skips.

```bash
scripts/fetch-w3c-suite.sh /tmp/xsdtests   # the commit the baselines describe
XSDTESTS=/tmp/xsdtests cargo test --test w3c_suite -- --nocapture
```

**The gate is `tests/conformance/*.tsv`, one row per case**, not the
percentages below. A percentage cannot see three fixes landing beside three
regressions; a per-case file sees both and names the cases. Each row is
`set/group · version run · expected · verdict · error codes`, and the
verdict is `accept`, `reject`, `panic` or `skip`. After a deliberate change,
re-bless it *in the same commit* as the change:

```bash
XSDTESTS=/tmp/xsdtests XSDKIT_BLESS=1 cargo test --test w3c_suite
```

**The instance cases also run through the Python bindings**, against the same
baseline: `scripts/check-w3c-python.py`, in the `python-conformance` job. The
Rust harness never reaches `src/python.rs`, and a date conversion there once
made `decode` raise on nine documents `validate` accepted. The script fails
when the cases it selects differ from the baseline's rows, when `validate`
reaches another verdict or other codes, when `iter_typed`, `read_typed` or a
schema set round-tripped through `serialize` disagrees with `validate`, when
`decode` raises for a valid document or not for an invalid one, and on any
exception that is not an `XsdError`. Its case selection mirrors
`tests/suite/mod.rs` rule for rule, so a rule changed there changes here in
the same commit, or the job reports the drift. About half a minute:

```bash
pip install . && XSDTESTS=/tmp/xsdtests python3 scripts/check-w3c-python.py
```

Read the diff before you do. The failure output pairs each changed case with
what it used to say, so a rule that starts catching a case for a *different*
reason — the codes column changed, the verdict did not — is visible, and that
is exactly the change a percentage hides. The percentage floors in the harness
survive as a second, far weaker check: they are what still means something on
a machine whose baseline was blessed against a half-fetched suite.

The baselines are blessed against one snapshot of the suite, pinned in
`tests/conformance/SUITE`, which is what CI fetches. Bumping the pin and
re-blessing are the same change. They are also `exclude`d from the published
crate: 5 MB that only this test reads, and about 180 KB packed.

**Every group the suite prescribes for both versions is run as both.** 4,786
of the 5,737 groups declare no version, and running those as 1.0 alone — on
the reasoning that 1.0 is the stricter reading — left the whole XSD 1.1 path
measured by the 921 groups that name it. So the schema half is 10,511 runs
rather than 5,725, and the figures are **per version**, because one percentage
over both would be an average of two different languages:

| | XSD 1.0 | XSD 1.1 |
|---|---|---|
| valid schemas accepted | **99.8%** (4,562/4,573) | **99.8%** (5,238/5,248) |
| invalid schemas rejected | **78.7%** (174/221) | **70.8%** (332/469) |

The single figure this replaced was 66.5%, and the difference is not a change
in the code: it was an average over a mix of 1.0 and 1.1 runs, which is a
number true of neither. The 1.1 column is lower because the 1.1-only test sets
are largely assertions, conditional type assignment and `openContent` — three
features this version does not claim.

The suite also hands us one relation for free: XSD 1.1 is meant to be a
superset, so a schema read as 1.0 should still read as 1.1. Over the 4,786
groups run as both, **0** are accepted as 1.0 and rejected as 1.1, and 3 go
the other way, which is ordinary — 1.1 relaxes rules. The count is in the
baseline header, so a change to it is a diff rather than an assertion with a
hand-maintained exception list.

That asymmetry is by construction, not neglect: the Schema Component
Constraints and the Derivation Valid rules are largely unimplemented (see §7).
A schema this crate accepts is not thereby a *valid* schema. Implemented so
far: the facet rules (`src/facets.rs`), the declaration value-constraint
rules (`src/declarations.rs`), and the Schema Representation Constraints —
annotation placement, `block`/`final` keywords, `default` beside `fixed`, the
shape of a group definition. Those last live in `check_representation` in the
loader, as one sweep of the document tree: they are answerable from the XML
alone, with nothing resolved, and several concern elements the loader
otherwise never visits. `final` is enforced too (`src/derivation.rs`).

Three examples read the same cases the gate does, and are how to pick what to
implement next:

- `examples/w3c_gap.rs` clusters the invalid schemas we accept by test-group
  family, so a family with fifty misses is fifty cases one rule buys.
- `examples/w3c_why.rs` clusters the valid schemas we reject by the diagnostic
  that refuses them.
- `examples/w3c_features.rs` scores the XSD 1.1 features by the suite's own
  taxonomy — `XSD1_1TestCategories.xml`, 17 features over 99 categories, which
  the harness had been parsing and discarding. It reads as a map of the 1.1
  surface: `Assertions` at 99% of schemas and 53% of documents is the shape of
  a feature that builds fine and then rejects nothing, and is a different job
  from `AllGroups` at 64% of schemas, which is a rule that is not there.

Which *rules* are enforced is a separate question from either percentage, and
`docs/project/spec-rules.md` is the answer: all 143 named rules in the two
RECs, generated from Appendix B of each, with what this crate does about them.
`tests/spec_rules/main.rs` gates it — every claim names a site, and every
`DiagCode` has to be attributable to a rule. That join is not decoration: it
found `XSD1102` and `XSD1103` declared and never emitted, which is how
*Inclusion Constraints and Semantics* and *Import Constraints and Semantics*
came to be implemented.

**Our own negative corpus lives beside it.** `tests/spec_rules/fixtures.rs`
holds, per rule, the smallest schema that violates it and a near-miss that must
still load — the second being the half that catches a check written too
broadly. The W3C suite cannot supply this: about 220 negative schema cases per
version, shared among 66 Schema Component Constraints, so a rule can be
enforced by a check nobody has ever seen fire. Adding a pair means adding the
rule id to `fixtures::COVERED` and setting the `fixtures` column in the table;
the gate requires the two to agree, and requires the rule not to be one the
table says is unenforced.

The instance half — 21,671 documents, 41,992 runs across the two versions —
splits the same way:

| | XSD 1.0 | XSD 1.1 |
|---|---|---|
| valid documents accepted | **99.9%** (11,311/11,324) | **99.7%** (11,866/11,906) |
| invalid documents rejected | **99.8%** (9,066/9,082) | **98.4%** (9,527/9,680) |

13 false alarms under 1.0 against 40 under 1.1, which is the same story: the
1.1-only sets are the features that are not there yet.

It used to be `#[ignore]`d on the strength of a 4.5-minute figure that
predated the harness's schema cache; measured, both halves together are **7s
in `--release` and 35s in a debug build**, so it was skipping in CI for no
reason. If you find a conformance figure here surprising, re-measure before
believing it: that timing and the count of invalid schemas we still accept had
both drifted while nothing ran them.

That first figure was 88.1% until a one-line bug turned up: an *enumeration on
a list type* compared its literals as strings against a list, so every such
enumeration rejected every value. Fixing it moved 900 documents, and the whole
run from 90.8% to 95.0%. Worth remembering when a conformance number looks
like a long tail of unrelated failures — 1,160 of the 1,412 false alarms sat
in NIST2004-01-14 alone, and they were all that one bug.

**A test may prescribe different results per version.** `<expected>` can carry
its own `version`, and the tokens on it are **and**ed — the result is
prescribed only for a processor supporting all of them. So the harness picks
the `<expected>` matching the version it is running the group as, falls back to
an unqualified one, and *skips the case entirely* when the only expectation
names the other version. Taking the first `<expected>` regardless, which it
used to do, scored 49 cases against the wrong expectation and inflated the
denominator by 10.

Running each group as both versions is what makes that half of the metadata
reachable at all. `substitution-groups/sg-and-defined-Sibling-3` prescribes
**invalid** for 1.0 and **valid** for 1.1, and we now get both right — under
one run per group, one of those two answers could never be scored. The same
mechanism disposes of `full-xpath-in-CTA` and `restricted-xpath-in-CTA`
without a special case: both name 1.1, we implement neither XPath subset, so
neither expectation is about us.

Some groups are unmarked but only make sense in one version. `saxonData/Simple`
is the clearest: `simple001` expects `+INF` to be **valid** (a 1.1-only lexical
form) while `simple004` expects `final="extension"` on a simple type to be
**invalid** (a 1.0-only prohibition), and neither group declares a version.
Under one run per group no single reading satisfied both and two cases were
lost; running both versions costs one of them instead of two — `simple001` is
correct as 1.1 and a false rejection as 1.0, and `simple004` is correct as
both. **Do not "fix" the remaining one by relaxing the 1.0 lexical rules** —
the suite's own `XSD1_1TestCategories.xml` lists
`xsd1_1-Misc-LexicalRepForFloatAndDouble`, "lexical representation +INF for
float and double", as a 1.1 *feature*. The rule is right; the test data is
unmarked.

The harness carries a floor assertion on acceptance. **Raise it as the number
improves; never lower it silently** — a drop means a schema that used to load
no longer does.

It earns its keep. Its first run found a panic that 226 hand-written tests had
not: a type whose whole content was a dangling group reference. Dangling
particles were pruned from their containers, but a *content* particle hangs
off `ComplexType::content` with nothing to be pruned from.

## Testing Conventions

- `src/*/mod tests` — unit tests for pure logic (facets, interning, codes).
- `tests/integration_tests.rs` — a schema document in, components out. Uses
  the in-memory `MapResolver` so composition tests need no files.
- `tests/real_world.rs` — the W3C schema-for-schemas. **Every bug found on a
  real schema gets a repro here**, in addition to a unit test. Three of the
  first four bugs in this crate were found by loading it once.
- The full suite runs in under a second — run it often.
- `cargo llvm-cov --summary-only` for coverage. 87.4% of regions overall; see
  the road to 1.0 for where the floor is and why it is there.

CI (`.github/workflows/ci.yml`) gates on five things: `cargo fmt --check`,
`cargo clippy --all-targets -D warnings`, tests on Linux/macOS/Windows, the
W3C suite against its committed baselines, and `cargo doc` with
`RUSTDOCFLAGS=-D warnings` — broken intra-doc links are only warnings
otherwise, and two had already crept in. The conformance job fetches the
suite commit pinned in `tests/conformance/SUITE`, which takes seconds; it ran
nowhere before, so every conformance number in this file was one somebody
re-derived by hand, and two of them had drifted. The lint job also
`cargo check`s the fuzz crate, which is a separate workspace nothing else
compiles. A fourth job builds on the declared `rust-version`, because nothing
enforces that claim at publish time.
The docs job also compiles every Rust snippet in `docs/` and `README.md`
(`scripts/check-doc-snippets.py`) — `cargo test --doc` only reaches the ones
inside `src/`, and the website's went stale after a rename with nothing to say
so. The Python job runs the Python ones the same way
(`scripts/check-doc-snippets-python.py`), which it can do literally, since they
all work against `docs/examples/report.xsd`. The `python-conformance` job
runs the W3C suite's instance cases through the installed wheel, against the
Rust baseline; see Conformance. Run them all locally before pushing; they
take seconds.

**Check them by exit code, never by grepping output.** `cargo clippy` caches:
a second run on unchanged code prints `Finished` and re-emits nothing, so
`clippy | grep -c warning` reports zero whether or not the code is clean. That
mistake shipped two lint failures to CI. The same trap wearing a different
hat: `cargo check ... | tail -2 && echo OK` reports the exit status of `tail`,
so a chain of gates joined by `&&` prints OK while one of them failed. Pipe to
`/dev/null` and read `$?`. Use what CI uses:

```bash
cargo fmt --check && cargo fmt --check --manifest-path fuzz/Cargo.toml \
  && cargo clippy --all-targets -- -D warnings \
  && cargo clippy --all-targets --features python -- -D warnings \
  && cargo clippy --all-targets --features serde -- -D warnings \
  && cargo test --all-targets && cargo test --doc \
  && cargo test --all-targets --features serde && cargo test --doc --features serde \
  && RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --features serde \
  && python3 scripts/check-doc-snippets.py \
  && cargo check --manifest-path fuzz/Cargo.toml --bins \
  && cargo +1.87 check --all-targets  # the rust-version in Cargo.toml
```

The fuzz crate is in that list because it is a *separate* workspace that
calls the public API directly, so it rots the instant the API changes shape —
and `cargo check --all-targets` in the root does not reach it. A rename pass
broke two of the four targets and nothing said so until the fuzz job ran,
minutes into CI, after installing cargo-fuzz and building with sanitizers.
Plain `cargo check` on the crate costs a fraction of a second, needs neither
nightly nor cargo-fuzz, and catches exactly that.

CI uses `dtolnay/rust-toolchain@stable`, which tracks the newest stable. A
local toolchain even one release behind will miss lints CI enforces, so
`rustup update stable` before trusting a green local run.

Python: `maturin develop`, then `pytest python/tests -q` and
`python3 scripts/check-doc-snippets-python.py`. The test dependencies are the
`test` dependency group in `pyproject.toml` (`pip install --group test`, pip
25.1 or later), and CI and the release workflow install exactly that; `dev`
adds mypy for stubtest, Ruff and maturin. `ruff check` lints every Python file
with Ruff's default rules at the version the `lint` group pins, and the Check &
Lint job runs it. A deliberate exception is a `# noqa: RULE` with its reason on
the line, not a rule switched off in `pyproject.toml` for every file. On a machine with
conda active, maturin refuses to run while both `VIRTUAL_ENV` and
`CONDA_PREFIX` are set — `env -u CONDA_PREFIX` in front of the command.

**`python/tests/test_differential.py` checks xsdkit against two other
implementations** on schemas and documents Hypothesis generates: `validate`
against lxml (libxml2), and `decode` against `xmlschema.to_dict`. Its first
run found two content-model bugs that no hand-written test had —
`minOccurs="2" maxOccurs="unbounded"` refused three children, and a child
repeated by a bounded group decoded as a value. Neither engine is an oracle:
libxml2 rejects whitespace around dates and `INF`, and xmlschema rejects some
valid counted content. What they get wrong is kept out of the generated
subset, or checked another way — whether `decode` gives a list is checked
against the generated schema, because xmlschema's own rule misses some
repeating children — with a note where it is, so a new disagreement is either
an xsdkit bug or a new note. The lxml half skips
on a free-threaded build, because importing lxml turns the GIL back on for
the whole run. CI runs the same examples every time, so a failure reproduces;
for fresh ones,
`XSDKIT_DIFFERENTIAL=thorough pytest python/tests/test_differential.py`.
The `python` feature targets the Python 3.10 stable ABI, so PyO3's build
script refuses an older interpreter: if the `python3` it finds is 3.9,
`cargo clippy --features python` fails before compiling anything, with
"cannot set a minimum Python version 3.10 higher than the interpreter
version". Point `PYO3_PYTHON` at a Python 3.10 or later.

Both import the installed package, never `python/` — that directory holds the
Python source *without* the compiled extension, so putting it on `sys.path`
shadows a real install with one that cannot import. A working copy hides this,
because `maturin develop` installs the source tree as editable and drops the
extension into it; CI installs a wheel and does not. The snippet checker
prints which xsdkit it ran against for that reason. If a Python job passes
locally and fails in CI with `No module named 'xsdkit._xsdkit'`, this is it.

Adding a schema feature? Add: a synthetic test for the feature alone, a
failure test for its malformed form, and a check that it survives the real
fixture.

**Raw strings and `##`.** Schema fixtures are written as raw strings, and XSD
is full of `##any`, `##other`, `##local`. An attribute value that opens with
them puts `"##` in the text, which closes an `r##"…"##` literal early — the
errors it produces name a *prefix* or a "reserved multi-hash token" and point
nowhere near the cause. Count the longest run of `#` after a `"` in the
content and use one more: `namespace="##any"` needs `r###"…"###`.

## Fuzzing

`fuzz/` is a `cargo-fuzz` workspace with four targets, run on nightly:

```bash
cargo +nightly fuzz run load_schema -- -max_total_time=300 -timeout=10 -rss_limit_mb=4096
```

- `load_schema` — arbitrary bytes through the loader in both versions under
  `Conformance::Lax`, then `walk_everything`: a traversal of *every* arena,
  calling every public accessor on every component. This is where the value is.
  A target that only checks "did the build panic" finds nothing, because the
  loader is written to answer rather than fail; the walk is what turns
  `Schemas`'s invariants into assertions. Both crashes it found were surviving
  placeholder ids, and neither was reachable from the schema roots.
- `xsd_regex` — arbitrary text as an XSD pattern, compiled and matched.
- `parse_value` — a leading byte selects the builtin, the rest is the lexical
  form; parse, display, `facet_length`, `partial_cmp_value`, canonical reparse.
  Comparison matters as much as parsing: the one finding here was a hang in an
  *ordering*, not in a parse.
- `validate_instance` — arbitrary bytes as an instance document against one
  fixed schema built once in a `OnceLock`, consuming the PSVI through
  `validate_with` and indexing every id it hands out back into the schema.
  Same idea as the walk: the document picks the path through the automaton, so
  the ids reaching a consumer are steered by the input in a way the loader's
  are not.

**Keep the walk honest.** `iter_*()` enumerates the arena, not the reachable
graph, so a component pruned from its container is still handed to callers. Any
new public accessor belongs in `walk_everything`, or the surface it opens is
unfuzzed.

**And index every id-bearing field there, directly.** Three separate bugs have
now been the same shape: `prune_placeholders` repairs the fields someone
remembered, and one nobody walked kept its placeholder into `Schemas` — an
attribute's type, a dangling particle's term, and the four places one type
points at another. The `debug_assert!` in the arena `Index` impls is what
catches it, so a field is only checked if something *indexes* it. Convenience
accessors do not count: `base_chain` guards against a placeholder and stops,
which is exactly why it never saw the third one. **Adding an id to a component
means adding a repair in `prune_placeholders` and an index in
`walk_everything`, in the same change.**

The corpus is not vendored — it is derived from the same W3C suite `XSDTESTS`
points at, and reseeded with:

```bash
find "$XSDTESTS" -name '*.xsd' -size -64k -exec cp {} fuzz/corpus/load_schema/ \;
find "$XSDTESTS" -name '*.xml' -size -64k -exec cp {} fuzz/corpus/validate_instance/ \;
```

`fuzz/.gitignore` keeps `corpus/`, `artifacts/`, `target/` and `coverage/` out
of the repository; only the targets and their manifest are committed. **A crash
gets a named regression test in `tests/` or a `mod tests`, not an artifact file
checked in** — the artifact is an opaque blob, the test says what was wrong.
Fuzz findings are marked `Found by fuzzing` at the fix site.

## Documentation

The published site is <https://mluttikh.github.io/xsdkit/> — Material for
MkDocs for the guide and the Python reference, with `cargo doc` mounted
underneath at `/rust/`. `.github/workflows/docs.yml` builds it on every push
and deploys from `main`.

```bash
pip install -r docs/requirements.txt
maturin develop --release     # the Python reference needs the built module
./scripts/build-docs.sh       # rustdoc + mkdocs --strict, into site/
mkdocs serve                  # live preview
```

Things that are easy to get wrong here:

- **The Python reference needs both halves.** `python/xsdkit/_xsdkit.pyi` has
  the type annotations and almost no prose; the compiled module has the prose
  from the Rust `///` comments and no annotations, because a pyo3 getter has
  no inspectable return type. `scripts/griffe_runtime_docs.py` reads the stub
  and borrows the text. Do **not** fix this by copying doc comments into the
  stub — that is a second copy that will drift.
- **A docstring after a method is not a docstring.** In a `.pyi`, a string
  literal placed below `def _repr_html_` is a no-op expression, and the class
  silently has no documentation. `Facets` had this bug.
- **Links to the mounted rustdoc are written source-relative**, so
  `docs/reference/rust.md` says `../rust/xsdkit/index.html`, not `../../`.
  MkDocs rewrites it for the output URL. The `../../` form works in a browser
  but fails `--strict`, which is the wrong trade.
- **The build is `--strict`** and rustdoc runs with `-D warnings`, so a broken
  link fails CI rather than shipping.
- Every example on the site runs against `docs/examples/report.xsd`. Verify
  new snippets against it rather than writing plausible output.

## The road to 1.0

Ordered by what gets more expensive the longer it waits, not by size.

**Schema Representation Constraints are the cheap ones.** Three added in one
pass bought 14 invalid schemas with no false rejection at all, because they
are answerable from the document alone: a `ref` that also redescribes what it
points at, an `xs:openContent` whose mode promises a wildcard it does not
carry, and a `mixed` that contradicts itself across `xs:complexType` and
`xs:complexContent`. `check_representation` in `load.rs` is where they go.
Look there before reaching for a component-level rule.

The valid schemas still rejected — 16 by the harness, 17 by
`examples/w3c_why.rs`, which scores one case differently — break down by
diagnostic code as: **10** `UnresolvedReference` (the `Assert` and `Missing`
sets, naming components we do not find), **2** `DuplicateGlobal`, **2**
`InvalidValueConstraint` (`+INF` as a default), **1** `AmbiguousContentModel`
on `snbranch.xsd`, and **2** that are correct behaviour — the
entity-reference-loop guard firing on `ElementDeclarations.xsd`, and
`FileResolver` refusing to fetch `xlink.xsd` over the network.

The `precisionDecimal` cluster that used to dominate this list is gone.

Regenerate that with `examples/w3c_why.rs` (why we reject valid schemas, by
code) and `examples/w3c_gap.rs` (which invalid schemas we accept, clustered by
test-group family, so a family with fifty misses is fifty cases one rule buys).
Both need `XSDTESTS`. Re-run them before trusting any number here.

### P0 — the irreversible one

~~**Get `oxsdatatypes` out of the public API.**~~ **Done, and then some** —
the dependency is gone entirely (`src/atomic.rs` implements all 14 datatypes).
The wrapping came first and made the removal possible: with `Value` no longer
naming the library's types, replacing them one at a time was an internal
change rather than a breaking one. What follows is why the wrapping mattered,
kept because the same trap will exist for whatever replaces it.

`Value` is public, so whatever it held was this crate's API, and it held the
library's types directly. Anyone matching on `Value::DateTime(dt)` had to add
`oxsdatatypes` to their own `Cargo.toml` and was pinned to our exact version,
so a patch bump on our side was a breaking change on theirs.

The 14 datatypes are now newtypes that forward to it. **Nothing outside
`src/atomic.rs` may name `oxsdatatypes`** — not even in a `From` impl, which
is why `TimezoneOffset::wrap` is an inherent function rather than the obvious
`From`. A public trait impl naming a foreign type is the same leak wearing a
different hat. `grep -rl oxsdatatypes src/` should list `atomic.rs` and
nothing else but prose.

What the wrappers expose is what a consumer actually does with a parsed value:
`Display` for the canonical form, ordering, and the components — enough to
build a `chrono::DateTime`, an Arrow column or a Python `datetime`. Add to
that list rather than handing out the inner value.

This was never about leaving the library; `DESIGN.md` §3.12.4 says why keeping
it is right. It is that after 1.0 the choice could not be revisited, and now
replacing any one type is an internal change.

### P1 — correctness bugs, all small, all with repros

1. ~~**Identity-constraint `ref`.**~~ **Done.** XSD 1.1 lets a constraint be
   referenced rather than defined (`<unique ref="a:u1"/>`); the loader read
   `name` unconditionally, so the `ref` form got the empty local name and the
   second one collided with the first. Recovered the 7 predicted rejections
   and cost 1 — a schema that is invalid for an unrelated reason was being
   caught by the bogus duplicate, which is a reminder that a rejection being
   *right* is not the same as a rejection being *correct*.
2. ~~**`values::parse` does not know the version.**~~ **Done.** `Schemas` now
   carries the XSD it was read as (`Schemas::xsd_version`), and
   `values::parse_with` takes it on a `ParseContext`. The bare `values::parse`
   still reads the 1.1 superset — with no schema in hand there is nothing to
   say which language applies.
3. ~~**Four UPA false positives.**~~ **Done**, and they were two unrelated
   gaps rather than one bug in the checker. `notNamespace` was never parsed,
   so such a wildcard silently became `##any` and two wildcards *partitioning*
   the namespaces looked identical. And `notQName`'s `##defined` /
   `##definedSibling` keywords were dropped, so a wildcard meant to stand
   aside for its named siblings competed with them.

   The second one is why `Content` carries a `siblings` set: "the content
   model this wildcard sits in" is only settled once group references are
   expanded and an extension's base is folded in, so it cannot be resolved at
   load time. `content::wildcard_admits` is the single place that answers
   whether a wildcard takes a name — **add new exclusions there**, not at the
   call sites, of which there are five.

### P2 — particle subsumption

*Derivation Valid (Restriction, Complex)* — partly done, in
`src/restriction.rs`. Read that module's header before touching it: **it is
the one place in this crate that errs towards accepting**, and the
[`Verdict`]-style three-way answer is what makes that safe. A pair it cannot
judge is not a match; treating it as one lets an ordered walk consume a base
particle it never checked, which is how the first version rejected the W3C
schema for schemas.

Implemented: *Occurrence Range OK*, *Elt:Elt NameAndTypeOK*, *Elt:Any
NSCompat*, *Any:Any NSSubset*, *RecurseAsIfGroup*, *Recurse* for
sequence-against-sequence and for anything against an `xs:all`, and
*RecurseLax* for choice-against-choice.

Still unjudged, and each accepted rather than guessed at: *MapAndSum* (a
restriction naming substitution-group members, whose bounds must be summed
across them), *NSRecurseCheckCardinality* (a group restricting a wildcard),
and the remaining cross-compositor pairs.

Two normalisations the rules need and the specification assumes: a base's
content model is its **whole derivation chain**, not the particle it declared
itself, and a same-compositor inline group occurring exactly once is spliced
into its parent. Without either, every type in a derivation chain looks like it
has the wrong number of particles.

### P3 — finishing the hardening pass

4. ~~**Coverage in the two thin modules.**~~ **Largely done.**
   `cargo llvm-cov --summary-only` now puts the crate at **88.9%** of regions,
   with `values.rs` up from 79.7% to **87.5%** — `tests/canonical.rs` covers
   the canonical forms and orderings, which is precisely the half fuzzing
   cannot judge. Ten million runs establish that nothing panics; none of them
   can say whether `--02-29` is a date.

   It found one, and it was in the backend rather than here: see
   `DESIGN.md` §3.12.4 and `src/atomic.rs`. **Write expectations from the
   specification, not from what the code prints** — a test that records
   current output asserts nothing.

   `content.rs` is at 84.0% and is the remaining floor along with
   `atomic.rs` (82.6%, mostly component accessors).
5. ~~**`vc:` conditional inclusion**~~ **Done.** The test is on `reads`, the
   filter every descend point in the loader now uses — *not* at the places
   components are created. An excluded element takes its subtree with it, and
   two alternatives for one name must never both be registered, which is what
   the failures looked like (`duplicate global element`). The conditions may
   also sit on `xs:schema` itself, excluding a whole document; that is checked
   where the root is validated.

   **Any new descend point must use `reads`, not `is_xs_element`** — the latter
   is what `reads` is built from and does not apply the conditions.

### P4 — optional, and genuinely optional

6. ~~Report the `oxsdatatypes` findings upstream.~~ **Dropped**, deliberately
   rather than forgotten: the crate no longer depends on it. The three
   findings stay written down in `DESIGN.md` §3.12.4, since they are the
   evidence for the decision recorded there.

7. ~~**Drop `oxsdatatypes` entirely.**~~ **Done.** All 14 datatypes are in
   `src/atomic.rs`, and the crate's remaining dependencies are `encoding_rs`,
   `fxhash`, `indexmap`, `quick-xml`, `regex`, `regex-syntax` and `roxmltree`.
   Conformance went *up*: instance cases correct 20,490 -> 20,492, invalid
   documents rejected 9,104 -> 9,106.

   Kept below is the reasoning that said not to, because it was right up until
   the evidence changed, and because the same judgement will be needed again.

   The evidence *had* said no (`DESIGN.md` §3.12.4): a direct probe found it
   correct on the parts that are genuinely hard, its only dependency was
   `thiserror`, and the problems this crate hit were one performance bug we
   routed around and two version differences that were ours. What changed the
   answer:

   - **`precisionDecimal`** (item 8) needs a decimal type it does not have.
     That is additive, and writing one turned out to be the natural first step.
   - A finding in the date-time family that is *wrong* rather than slow. **One
     has now fired**: `--02-29` was rejected as an `xs:gMonthDay`, and that
     type is implemented here as a result. Two more of the same kind would be
     a reason to reconsider the whole family; one is a reason to own one type.

   That is what happened, and the method is the part worth keeping: one type
   at a time, behind its existing wrapper, each landing with the suite and the
   fuzzer green. The fuzzer found four bugs in the new code — a char-boundary
   panic, an `unreachable!` on `P8TH`, an `i128` overflow comparing a
   thirteen-digit year, and a stack overflow on a list of itself — and the
   suite found a fifth that no amount of fuzzing would have: **equality on the
   temporal types is the order relation, not the fields**, because
   `13:00+01:00` and `12:00Z` are one instant written two ways.
8. ~~**`precisionDecimal`.**~~ **Done** — `src/atomic.rs`, and
   `tests/precision_decimal.rs` for the semantics, which came from the suite's
   own data rather than from a specification: the type never made it into a
   normative REC. It is optional in XSD 1.1 and this crate has it, so
   `vc:typeAvailable="xs:precisionDecimal"` answers yes.

   Three things it does that nothing else does. It **remembers its scale**, so
   `1.0` and `1.00` are the same number and different values, and `totalDigits`
   counts the digits as *written* — `1.000` has four where an `xs:decimal`
   would say one. Its `minScale` is **signed**, which is why it replaces
   `fractionDigits` rather than joining it. And it has infinities, a NaN and a
   signed zero, which makes it a **primitive in its own right** rather than a
   decimal.

   Was, before this: 40 of the 58 false rejections — 27
   unresolved `xs:precisionDecimal` plus 13 `minScale`/`maxScale` facets. It is
   the largest single cluster. It took the false rejections from 41 to **17**
   and the instance half from 20,492 correct to 20,541.

## Planned, not present

**A foreign attribute does not reach the PSVI at all.** An attribute whose
name the schema never interned is dropped before `AttributePsvi` is built — so
unlike an element, it is absent rather than named. That is why
`AttributePsvi::name` is still a `QName` while the element events carry a
[`PsviName`]: the `Foreign` case cannot arise there yet, and making consumers
match on one that never happens would be noise. Fixing it means deciding what
an unassessed attribute looks like in the PSVI, which is a separate question.

**Five of the sixteen PSVI contributions are less than they look.** The
identity-constraint table and the ID/IDREF table are *enforced* and never
*contributed* — both live behind `pub(crate)` — and there is no per-element
`[validity]` property, so a consumer correlates diagnostics by line. An
attribute's type is reachable only through its declaration, which an attribute
admitted by a wildcard with no declaration does not have.
`docs/project/spec-rules.md` says which is which; all five rows said `yes`
until fixtures were written for them.

**`notQName="##defined"` counts our predeclared attributes.** `xml:lang`,
`xml:space`, `xml:base` and `xml:id` are installed so a schema need not fetch
`xml.xsd`, which makes them look like declarations the *schema* made — so a
wildcard excluding `##defined` refuses them. `saxonData/Wild/wild054` expects
`xml:lang` admitted. Telling the two apart needs `Schemas` to remember which
declarations were predeclared, which it does not carry.

**Identity constraints under a `skip` wildcard.** A selector matches element
information items whatever their assessment, but `open_identity` runs only on
elements the validator assessed — so nodes under a `skip` wildcard are not
selected. Under a `lax` one they are: an element it admits with no declaration
is assessed as `xs:anyType`, which is what made
`sunData/combined/identity/idc006` pass once the lax path stopped sharing the
skip path. Selecting inside skipped subtrees would need *untyped* field
values, which brings back the mismatch where an `Integer(12)` key cannot equal
a `String("12")` one, so it is stated here instead.

**Namespace bindings for a `default` or `fixed` value.** `xs:QName` and
`xs:NOTATION` are the only datatypes whose value depends on something outside
the lexical form. The instance validator resolves them against a namespace
stack it keeps as it walks, and `FacetSet::namespaces` now carries the schema's
own bindings for an `xs:enumeration`'s literals — captured per restriction step,
because a schema may rebind a prefix on an inner element.

A `default` or `fixed` value has no equivalent, so `declarations::check_value`
still returns early for QName-typed constraints. Resolving them against the
*instance*'s bindings would be right whenever the two documents happen to agree
on a prefix and quietly wrong otherwise, which is worse than not checking.
Fixing it means `ValueConstraint` carrying bindings captured at the element or
attribute node — the same trick one level out, and a change to a public enum's
shape.


Deliberately out of scope until their phase (see `DESIGN.md` §3.11): XSD 1.1
assertions and conditional type assignment (P5, next).

Three seams already exist and must not be removed:
- `Annotation::appinfo` keeps `appinfo` XML **verbatim** — a caller cannot
  recover a database mapping or a UI hint from a summary.
- `Schemas::possible_children` / `child_repeats` / `child_is_optional` answer
  a consumer's table-versus-column and nullability questions from the
  automaton, not from a guess over the particle tree.
- `ContentMatcher` is the validator's core loop; P4 adds typed values and
  attributes around it rather than replacing it.

When touching the public API, remember P3 is imminent: every type here is
about to be wrapped in a `#[pyclass]` holding `(Arc<Schemas>, Id)`. Keep
accessors cheap and id-shaped, and keep `Schemas: Send + Sync` so the GIL can
be released around `build()`.

### 6. The Python bindings

The API is a Python API, not a transliterated Rust one. What that has meant in
practice, since each was a real complaint:

- **`SchemaSet` is a mapping of global elements** — `len`, `in`, `[]`, `get`,
  iteration — and `types` and `attributes` are `NamedComponents` views of
  their own. Elements, types and attributes are separate symbol spaces, and an
  element and a type sharing a name is one of the commonest patterns in XSD, so
  one mapping over all of them cannot be right. A view iterates and indexes by
  position like a list and looks up by name like a mapping, and a `KeyError`
  names the kind a name does belong to. The XSD built-in types and the
  `xml:`/`xsi:` attributes are filtered out by namespace rather than by
  `Schemas::as_builtin`, which reads `SimpleType::builtin` and so cannot see
  the complex `xs:anyType`. `type()` and `attribute()` still resolve them: the
  views are "what this schema says", the lookup methods are "resolve this
  name".
- **The bindings project `src/refs.rs`, they do not reimplement it.** Every
  `#[pyclass]` holds an `Arc<Schemas>` and an id — a PyO3 class cannot hold a
  borrow — and each accessor makes a reference with `self.r()` and reads
  through that. Anything answered twice will eventually be answered
  differently: `variety` and `accepts` were Python-only until the Rust view
  layer grew them, and `substitutes` disagreed with the validator for as long
  as it called the wrong one of two similarly named methods.

  What is deliberately Python-only is rendering: `tree`, `_repr_html_` and
  `Tree` exist for notebooks and have no business in a Rust API. That is the
  whole list. Anything else appearing on one side and not the other is drift,
  not a decision.
- **Keep shared counts off per-event paths.** On free-threaded Python a count
  every thread touches — an `Arc`, a Python refcount — is written from every
  core at once, and on a path taken once per event that is where the time
  goes. So typed events are the exception to holding handles: a `PsviEvent`
  holds ids and one `Arc<EventSource>` per call, and makes its `Element`,
  `Type` and `Attribute` handles when they are read. A handle per event cloned
  the set's one `Arc<Schemas>` from every thread, and `read_typed` stopped
  getting faster at four. PyO3 has a cost of the same shape that xsdkit cannot
  remove: freeing a `#[pyclass]` instance writes its type object's refcount,
  shared by every thread (0.28 increfs and decrefs it, 0.29 still decrefs),
  and that is what still limits `iter_typed`, which frees an event object per
  event. On macOS, `sample <pid>` shows it as `_Py_IncRef` and
  `_Py_DecRefShared` under PyO3's `tp_dealloc`.
- **The stub is checked in both directions, by test.** `_xsdkit.pyi` is
  hand-written and is the only type surface Python users have.
  `python/tests/test_stubs.py` asserts that everything stubbed exists at
  runtime *and* that everything at runtime is stubbed, that getters are
  stubbed as `@property` and methods are not, and that parameter names and
  keyword-only-ness agree. Adding a `#[getter]` and forgetting the stub is
  otherwise completely silent.
- **Every handle needs `__eq__` and `__hash__`.** Without them a `#[pyclass]`
  falls back to identity, so two lookups of one declaration are unequal and
  hash apart — a set of them silently holds duplicates and nothing raises.
  That is worse than being unhashable.
- **Anything document-shaped takes `str` or `bytes`**, and anything
  path-shaped goes through `os.fspath`. A caller has a `Path` and a file read
  in binary; refusing either is friction with no upside.
- **Iterators, not callbacks.** `iter_typed` composes with `enumerate`,
  `itertools` and generator expressions, where a callback composes with
  nothing, so `read_typed` takes none. A return type that changes with an
  argument — `list | None` decided by a keyword — is worse still.
- **The stub is checked by stubtest, not only by `test_stubs.py`.** CI runs
  `python -m mypy.stubtest xsdkit` against the installed wheel. The home-grown
  test compares names and parameters; stubtest reads the stub the way a type
  checker does, and found 62 disagreements it had let through. So a class
  compiled from a `#[pyclass]` without `subclass` is `@final` in the stub, a
  parameter the stub makes positional-only is positional-only in the
  `#[pyo3(signature)]` too, and a type alias lives in `xsdkit/typing.py` —
  a runtime module, so annotated code can import it — which the stub imports
  without re-exporting. `python/stubtest-allowlist.txt` holds what stubtest
  gets wrong, with the reason; stubtest fails on an entry that no longer
  matches, so it cannot outlive the reason.
- **A `///` on anything Python sees is user documentation.** `#[pyo3]` turns
  it into `__doc__`, which `help()` shows, and
  `scripts/sync-stub-docstrings.py` copies it into the stub, which is what an
  editor's hover shows. `test_the_stub_carries_the_module_docstrings` fails
  when the two differ, so after changing one, rebuild (`maturin develop`) and
  run the script. Write what it does and how to use it; a note for
  maintainers — why a field is renamed for clippy, what an old version did —
  goes in a `//` comment beside it, where no user reads it as advice.
- **Every Rust knob needs a keyword.** `version=` was missing for a long time,
  which made the whole XSD 1.1 implementation unreachable from Python without
  anyone noticing.
- **A component is what it contains.** An `Element` is iterable, sized and
  subscriptable by child name, and carries `children`/`attributes` directly, so
  walking a schema does not say `.type` at every level. Collections hand back
  the components themselves rather than `(name, component)` pairs — the name is
  on the component, and pairs made every caller write `[0][1]`. The complaint
  that produced all of this was one line of real code:
  `x.elements[0][1].type.children[1].type.children[0].qname`.
- **Notebook renderings style themselves with `--jp-*` variables, always with
  a fallback.** JupyterLab redefines them per theme —
  `--jp-content-font-color1` is `rgba(0,0,0,.87)` in light and `#fff` in dark —
  so a hard-coded colour is unreadable in half of all notebooks, and the
  fallback covers the classic Notebook and VS Code, which define none of them.
  A test asserts every colour goes through one. Styles are inline rather than
  in a `<style>` block: an output cell has no scope, so a class name leaks into
  every other rendering on the page. Escape everything — a namespace URI may
  hold an ampersand.
- **Anything meant to be looked at returns a display object, not a `str`.**
  A notebook shows `repr()` of the last expression, and `repr` of a string
  escapes every newline — so `tree()` returning a `str` was unreadable in the
  one place people most want to read it. `Tree` renders as itself through
  `repr`, `str` and `print`, offers `_repr_html_` for Jupyter, and keeps the
  text operations that make it still a piece of text. `Element` and `Type`
  carry `_repr_html_` too, shallower than `tree()`, because the notebook
  gesture is to evaluate rather than to print — but `__repr__` stays a short
  one-liner, or a list of a hundred elements becomes a hundred trees.
- **Every public name carries a docstring**, and `test_stubs.py` fails without
  one. A `#[getter]` with no `///` above it produces an *empty* docstring
  rather than an error, so nothing else notices — coverage had drifted to 51%,
  and the classes missing one entirely were `Element`, `Type` and `Attribute`,
  the three a reader meets first. `help()` is the documentation most people
  read; the `.pyi` is what their editor reads, and the two say the same thing
  on purpose. `test_stubs.py` also runs every `>>>` example in a runtime
  docstring against `docs/examples/report.xsd`, and fails on rustdoc markup:
  a `///` comment reaches `__doc__` verbatim, so an intra-doc link such as
  ``[`Self::facets`]`` is noise in `help()`. Write plain backticks and the
  Python name in `#[pymethods]` doc comments.

- Every wrapper is `(Arc<Schemas>, Id)`. **Never copy components into Python
  objects** — handles must stay free so a schema with thousands of globals
  costs nothing to walk. A method taking a second handle must check
  `Arc::ptr_eq` before comparing ids: an id is an index into one set's
  arenas, and `derives_from` once reported derivations between unrelated
  schema sets whose indices happened to line up.
- `#[pyclass(frozen)]` everywhere: the model is immutable, and `frozen` gives
  `Sync` and skips runtime borrow checks.
- **Release the GIL** with `py.detach()` around every `build()`. That is why
  `Resolver: Send + Sync` — do not remove those bounds.
- Adding a `DiagCode` variant needs no binding change (codes are rendered as
  strings), but adding a **pyclass member** does: `python/xsdkit/_xsdkit.pyi`
  must gain it, and `test_stubs.py` fails if it does not.
- `SchemaError.diagnostics` and `XsdError.diagnostics` have a class-level
  default so `except SchemaError as e: e.diagnostics` is always safe. The stub
  test found that; keep it. Keep it an empty **tuple**: the default is one
  object shared by every error that sets none, and while it was a list a single
  `e.diagnostics.append(...)` reached every later error.
- **Errors follow Python's split.** `XsdError` is the base of what is wrong
  with a schema, a document or a value: `SchemaError`, `DocumentError` from
  `decode`, and `InvalidValueError` from `Type.validate` — which is also a
  `ValueError`, built with `type(...)` at module initialisation because
  `create_exception!` takes one base. A wrong argument type is a `TypeError`,
  and a document path that cannot be read an `OSError` with its errno and
  filename, as anywhere else in Python. Bytes that cannot be decoded are an
  invalid document — a diagnostic in the report — not an exception.
- **A `SchemaSet` pickles through serde.** The `python` feature turns on
  `serde` and postcard. `serialize()` writes a header and the xsdkit version
  ahead of the postcard payload, and `deserialize()` refuses any other
  version: a name is an interner index, so bytes from another build mean
  nothing. `Diagnostic`, `Span` and `ValidationReport` pickle as their fields
  through a private `_rebuild` classmethod, so a `SchemaError` raised in a
  process-pool worker arrives whole.
- **A value `datetime` cannot hold exactly stays lexical.** A year outside
  1–9999, an `xs:date` with a timezone, and digits below the microsecond give
  the canonical lexical form rather than a rounded `datetime`, and seconds go
  through the decimal's digits, never a float. `xs:float` widens through its
  shortest decimal.
- **Release the GIL only where no Python is called.** `validate()` detaches;
  `read_typed()` cannot, because every event becomes a Python object as it
  arrives. `iter_typed()` validates on a worker thread that never touches
  Python, and `__next__` waits for its next batch detached — without holding
  the iteration's lock, which a second thread would otherwise block on while
  holding the GIL the first one needs back.
- **Nothing per value may look up what could be looked up once.** `decode`
  holds the GIL while it builds dictionaries, so its per-value cost is its
  speed and its ceiling on threads. The `Decimal` and `datetime` classes live
  in `PyOnceLock` statics, and each `TypeShape` carries its children's and
  attributes' keys as Python strings. Before, every value paid a module import
  and a `getattr` and every key a new `str`, and `decode` ran 17% slower on one
  thread and reached 2.6× on eight rather than 3.4×.
- **`iter_typed` streams through a worker thread.** The validator pushes events
  into a callback, and an iterator pulls: the worker runs `validate_until` and
  sends events over a bounded channel 256 at a time, and `__next__` makes the
  Python objects. Memory stays flat. When the iterator is dropped the next send
  fails, the sink breaks, and the worker stops rather than validating the rest
  for nobody. `report` raises until the stream has ended, because validity is
  only known at the end of a document.
- **Nothing in the bindings may recurse once per level of a document.** A
  valid document is allowed to be deep, and a native stack overflow kills the
  interpreter with no exception to catch. `decode` converts with an explicit
  stack and takes the `Decoded` tree apart by hand (`dismantle`), because the
  tree's own drop glue recurses as well. `test_a_deeply_nested_document_decodes`
  holds it at 50,000 levels, in a subprocess so a regression fails one test
  rather than the run.
- **A resolver's exception is kept, not just its message.** The `Resolver`
  trait reports failure as a string, so `PyResolver` records what the callable
  raised: the first `Exception` becomes the `SchemaError`'s `__cause__`, and
  anything that is not an `Exception` — `KeyboardInterrupt`, `SystemExit` —
  stops Python being called again and is re-raised when the build returns.
- **Values convert to native types, not strings.** That is most of what the
  binding is for. `xs:duration` and the gregorian fragments stay lexical
  because no lossless Python type exists — months and seconds are not
  commensurable — but everything else maps: `Decimal`, tz-aware `datetime`,
  `date`, `time`, `timedelta`, `bytes`, `list`. A date or duration beyond what
  `datetime` and `timedelta` can hold — XSD allows years past 9999, before 1,
  and in 1.1 a year zero — stays lexical too, rather than raising a bare
  `ValueError` out of `decode` for a document `validate` accepted.
- **A document given as a path is named by its path** in diagnostics, unless
  `uri=` says otherwise; `<instance>` is only for text and bytes.
- A pyclass holding `Py<PyAny>` cannot derive `Clone`; write it by hand with
  `Python::attach` and `clone_ref`.

### 7. Schema-supplied values, and checks we do not do

An absent attribute with `fixed` or `default` is **supplied** by the schema
into the PSVI, flagged `from_schema`. Without that, a value whose meaning the
schema pins with `fixed` would look unqualified in the document — which is the
whole point of the `fixed` pattern.

Two derivation validity checks are **not** implemented, and both currently
pass silently:

- An `xs:extension` that redeclares an attribute the base already has is
  illegal (two attribute uses cannot share a name), but we accept it and let
  the own use win.
- An `xs:restriction` that widens — base `use="required"`, derived omitting
  `use` and so defaulting to `optional` — is illegal, and we accept it.

Both belong with *Derivation Valid (Extension)* and *(Restriction, Complex)*,
which are unimplemented. Do not add them piecemeal; do the set, or leave the
gap documented.

The sealing rule is the exception, and it is done (`src/derivation.rs`): a
type's `final` is complete on its own, needing only the base's `final` and the
method used. What remains is **particle subsumption** — whether a restriction's
content model actually accepts a subset of its base's — which is the single
biggest thing standing between the invalid-schema figure and 100%. It is worth
about 50 of the 160 cases still accepted; `examples/w3c_gap.rs` names them
(the `all`, `simple`, `complex` and `over` families).

### 8. Input encoding

Decoding happens in `encoding.rs` and **only** there. `Resolver` returns
`Vec<u8>` precisely so no resolver reimplements BOM and XML-declaration
sniffing and gets it wrong differently. Do not decode inside a resolver.

Decoding is strict: bytes that are not valid in the encoding they claim are an
error, not a document full of U+FFFD, because a schema quietly full of
replacement characters produces components that are quietly wrong.

Note for tests: `encoding_rs` has **no UTF-16 encoder** — per WHATWG,
`encode()` falls back to UTF-8 — so UTF-16 test bytes must be built by hand.
The first version of that test passed while exercising nothing.

Code generation is **permanently out of scope**. `xsd-parser` covers it.

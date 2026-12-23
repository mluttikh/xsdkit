//! Turning loaded documents into a resolved component graph.
//!
//! Runs as ordered steps, each of which must finish before the next begins —
//! the discipline `xsdata`'s analyzer pipeline demonstrates, and the only
//! thing that keeps flattening logic legible:
//!
//! 1. `resolve_references` patches every placeholder id from the fixup list.
//! 2. `merge_attribute_groups` flattens `xs:attributeGroup` references.
//! 3. `merge_inherited_attributes` folds each type's base chain into its own
//!    attribute uses.
//! 4. `resolve_simple_content` points simple-content types at their base.
//! 5. `check_cycles` rejects derivation and group chains that loop.
//! 6. `build_substitution_closure` precomputes transitive substitution.
//!
//! `bound_model_groups` sits right after the first of these: every later pass
//! that reads a content model follows its group references, so the circular
//! and oversized ones are cut before anything does.
//!
//! 6. [`crate::content`] compiles every content model and checks UPA. It runs
//!    against the finished `Schemas`, so it can expand substitution groups
//!    while building.
//! 7. [`crate::facets`] checks that each simple type's facets are facets that
//!    datatype admits, and that their values are legal.
//! 8. [`crate::declarations`] checks each declaration's `default` or `fixed`
//!    against the type it belongs to.
//! 9. [`crate::derivation`] checks that no type derives from a base whose
//!    `final` forbids it.
//! 10. [`crate::groups`] checks where an `xs:all` may appear and what it may
//!     contain, which needs group references resolved.

use crate::datatypes::Builtin;
use crate::diagnostics::{DiagCode, Diagnostic, Diagnostics, Severity, Span};
use crate::load::{AttrOwner, Conformance, Fixup, Loader};
use crate::model::*;
use crate::names::QName;
use fxhash::{FxHashMap, FxHashSet};

pub(crate) fn compile(mut loader: Loader<'_>, mode: Conformance) -> (Schemas, Diagnostics) {
    resolve_references(&mut loader, mode);
    bound_model_groups(&mut loader);
    merge_attribute_groups(&mut loader);
    merge_inherited_attributes(&mut loader);
    merge_inherited_wildcards(&mut loader);
    resolve_simple_content(&mut loader);
    check_cycles(&mut loader);
    check_structural_cycles(&mut loader);
    let substitution_closure = build_substitution_closure(&loader);
    let version = loader.version();

    let Loader {
        types,
        elements,
        attributes,
        particles,
        model_groups,
        attribute_groups,
        identity_constraints,
        notations,
        annotations,
        names,
        globals,
        builtins,
        diags,
        documents,
        ..
    } = loader;

    let mut schemas = Schemas {
        types,
        elements,
        attributes,
        particles,
        model_groups,
        attribute_groups,
        identity_constraints,
        notations,
        annotations,
        names,
        globals,
        builtins,
        substitution_closure,
        content_models: Vec::new(),
        documents,
        xsd_version: version,
        prepared_types: std::sync::OnceLock::new(),
    };

    // Step 6 needs the query API, so it runs on the assembled value.
    let (models, content_diags) = crate::content::build_all(&schemas, mode, version);
    schemas.content_models = models;
    let mut diags = diags;
    diags.extend(content_diags);
    // Steps 7 and 8 likewise: the facet rules need the base type resolved,
    // and the declaration rules need the composed facet set on top of that.
    // The facet rules are also where every pattern is compiled, once, and
    // kept on the schema for every value check after.
    diags.extend(crate::facets::check_all(&schemas, mode));
    diags.extend(crate::declarations::check_all(&schemas));
    diags.extend(crate::derivation::check_all(&schemas));
    diags.extend(crate::groups::check_all(&schemas));
    diags.extend(crate::restriction::check_all(&schemas));

    (schemas, diags)
}

// ---------------------------------------------------------------------------
// 1. Reference resolution
// ---------------------------------------------------------------------------

fn resolve_references(l: &mut Loader<'_>, mode: Conformance) {
    let fixups = std::mem::take(&mut l.fixups);
    let mut unresolved: Vec<(SymbolSpace, QName, Span)> = Vec::new();

    for f in fixups {
        match f {
            Fixup::ElementType {
                element,
                name,
                span,
            } => {
                match l.globals.types.get(&name).copied() {
                    Some(t) => l.elements.get_mut(element.0).type_id = t,
                    None => {
                        // Keep the graph traversable: an unresolved type
                        // becomes xs:anyType rather than a dangling id.
                        let any = l.builtins[&crate::datatypes::Builtin::AnyType];
                        l.elements.get_mut(element.0).type_id = any;
                        unresolved.push((SymbolSpace::Type, name, span));
                    }
                }
            }
            Fixup::ElementSubstGroup {
                element,
                name,
                span,
            } => match l.globals.elements.get(&name).copied() {
                Some(head) => l.elements.get_mut(element.0).substitution_group.push(head),
                None => unresolved.push((SymbolSpace::Element, name, span)),
            },
            Fixup::AttributeType {
                attribute,
                name,
                span,
            } => match l.globals.types.get(&name).copied() {
                Some(t) => l.attributes.get_mut(attribute.0).type_id = t,
                None => {
                    let any = l.builtins[&crate::datatypes::Builtin::AnySimpleType];
                    l.attributes.get_mut(attribute.0).type_id = any;
                    unresolved.push((SymbolSpace::Type, name, span));
                }
            },
            Fixup::SimpleBase { type_, name, span } => {
                match l.globals.types.get(&name).copied() {
                    Some(t) => {
                        // A simple type restricting a built-in inherits that
                        // built-in's primitive, which the facet engine needs.
                        let primitive = match l.types.get(t.0) {
                            TypeDefinition::Simple(b) => b.primitive.or(b.builtin),
                            TypeDefinition::Complex(_) => None,
                        };
                        if let TypeDefinition::Simple(s) = l.types.get_mut(type_.0) {
                            s.base = t;
                            if s.primitive.is_none() {
                                s.primitive = primitive;
                            }
                        }
                    }
                    None => unresolved.push((SymbolSpace::Type, name, span)),
                }
            }
            Fixup::SimpleItem { type_, name, span } => match l.globals.types.get(&name).copied() {
                Some(t) => {
                    if let TypeDefinition::Simple(s) = l.types.get_mut(type_.0) {
                        s.item_type = Some(t);
                    }
                }
                None => unresolved.push((SymbolSpace::Type, name, span)),
            },
            Fixup::SimpleMember {
                type_,
                index,
                name,
                span,
            } => match l.globals.types.get(&name).copied() {
                Some(t) => {
                    if let TypeDefinition::Simple(s) = l.types.get_mut(type_.0) {
                        if index < s.member_types.len() {
                            s.member_types[index] = t;
                        }
                    }
                }
                None => unresolved.push((SymbolSpace::Type, name, span)),
            },
            Fixup::ComplexBase { type_, name, span } => match l.globals.types.get(&name).copied() {
                Some(t) => {
                    if let TypeDefinition::Complex(c) = l.types.get_mut(type_.0) {
                        c.base = t;
                    }
                }
                None => {
                    // The base is unknown, so there is nothing to inherit. The
                    // type keeps `xs:anyType` as a stand-in, but by
                    // restriction, so its own content is the whole of it.
                    // Extending the stand-in would add `xs:anyType`'s wildcard,
                    // which says nothing about the real base, and report the
                    // result as ambiguous on top of the missing reference.
                    if let TypeDefinition::Complex(c) = l.types.get_mut(type_.0) {
                        c.derivation = DerivationMethod::Restriction;
                    }
                    unresolved.push((SymbolSpace::Type, name, span));
                }
            },
            Fixup::ParticleElementRef {
                particle,
                name,
                span,
            } => match l.globals.elements.get(&name).copied() {
                Some(e) => l.particles.get_mut(particle.0).term = Term::Element(e),
                None => unresolved.push((SymbolSpace::Element, name, span)),
            },
            Fixup::ParticleGroupRef {
                particle,
                name,
                span,
            } => match l.globals.model_groups.get(&name).copied() {
                Some(g) => l.particles.get_mut(particle.0).term = Term::GroupRef(g),
                None => unresolved.push((SymbolSpace::ModelGroup, name, span)),
            },
            Fixup::AttrUseRef {
                owner,
                index,
                name,
                span,
            } => match l.globals.attributes.get(&name).copied() {
                Some(a) => {
                    if let Some(uses) = attribute_uses_mut(l, owner) {
                        if index < uses.len() {
                            uses[index].attribute = a;
                        }
                    }
                }
                None => unresolved.push((SymbolSpace::Attribute, name, span)),
            },
            Fixup::AttrGroupRef {
                owner,
                index,
                name,
                span,
            } => match l.globals.attribute_groups.get(&name).copied() {
                Some(g) => {
                    if let Some(refs) = attribute_group_refs_mut(l, owner) {
                        if index < refs.len() {
                            refs[index] = g;
                        }
                    }
                }
                None => unresolved.push((SymbolSpace::AttributeGroup, name, span)),
            },
            Fixup::KeyRefRefer { idc, name, span } => {
                match l.globals.identity_constraints.get(&name).copied() {
                    Some(k) => l.identity_constraints.get_mut(idc.0).refer = Some(k),
                    None => unresolved.push((SymbolSpace::IdentityConstraint, name, span)),
                }
            }
            Fixup::ElementIdcRef {
                element,
                index,
                name,
                span,
            } => match l.globals.identity_constraints.get(&name).copied() {
                Some(k) => l.elements.get_mut(element.0).identity_constraints[index] = k,
                // The placeholder stays, and `prune_placeholders` drops it.
                None => unresolved.push((SymbolSpace::IdentityConstraint, name, span)),
            },
        }
    }

    for (space, name, span) in unresolved {
        let shown = l.names.display(name);
        let d = Diagnostic::error(
            DiagCode::UnresolvedReference,
            format!("no {} named `{shown}`", space.as_str()),
        )
        .at(span)
        .with_help("check the spelling, or add an xs:import for its namespace");
        l.diags.push(if mode == Conformance::Lax {
            Diagnostic {
                severity: Severity::Warning,
                ..d
            }
        } else {
            d
        });
    }

    // Drop uses and refs whose target never resolved, so no placeholder can
    // reach a `Schemas`.
    prune_placeholders(l);
}

fn attribute_uses_mut<'a>(
    l: &'a mut Loader<'_>,
    owner: AttrOwner,
) -> Option<&'a mut Vec<AttributeUse>> {
    match owner {
        AttrOwner::ComplexType(t) => match l.types.get_mut(t.0) {
            TypeDefinition::Complex(c) => Some(&mut c.attribute_uses),
            TypeDefinition::Simple(_) => None,
        },
        AttrOwner::AttributeGroup(g) => Some(&mut l.attribute_groups.get_mut(g.0).attribute_uses),
    }
}

fn attribute_group_refs_mut<'a>(
    l: &'a mut Loader<'_>,
    owner: AttrOwner,
) -> Option<&'a mut Vec<AttrGroupId>> {
    match owner {
        AttrOwner::ComplexType(t) => match l.types.get_mut(t.0) {
            TypeDefinition::Complex(c) => Some(&mut c.attribute_group_refs),
            TypeDefinition::Simple(_) => None,
        },
        AttrOwner::AttributeGroup(g) => {
            Some(&mut l.attribute_groups.get_mut(g.0).attribute_group_refs)
        }
    }
}

fn prune_placeholders(l: &mut Loader<'_>) {
    for i in 0..l.types.len() as u32 {
        if let TypeDefinition::Complex(c) = l.types.get_mut(i) {
            c.attribute_uses.retain(|u| !u.attribute.is_placeholder());
            c.attribute_group_refs.retain(|g| !g.is_placeholder());
        }
    }
    for i in 0..l.attribute_groups.len() as u32 {
        let g = l.attribute_groups.get_mut(i);
        g.attribute_uses.retain(|u| !u.attribute.is_placeholder());
        g.attribute_group_refs.retain(|r| !r.is_placeholder());
    }
    for i in 0..l.model_groups.len() as u32 {
        let particles = l.model_groups.get(i).group.particles.clone();
        let kept: Vec<_> = particles
            .into_iter()
            .filter(|p| !particle_is_dangling(l, *p))
            .collect();
        l.model_groups.get_mut(i).group.particles = kept;
    }
    for i in 0..l.particles.len() as u32 {
        if let Term::Group(g) = &l.particles.get(i).term {
            let particles = g.particles.clone();
            let kept: Vec<_> = particles
                .into_iter()
                .filter(|p| !particle_is_dangling(l, *p))
                .collect();
            if let Term::Group(g) = &mut l.particles.get_mut(i).term {
                g.particles = kept;
            }
        }
    }
    for i in 0..l.elements.len() as u32 {
        let e = l.elements.get_mut(i);
        if e.type_id.is_placeholder() {
            e.type_id = TypeId::from_index(0); // xs:anyType, installed first
        }
    }
    // A type reference that never resolved. Elements and attributes get their
    // own repair below; these are the four places a *type* can point at
    // another one, and none of them was patched — so `iter_types` handed a
    // caller a placeholder and anything that walked a derivation chain
    // panicked. Same shape of bug as the dangling particle below, and found
    // the same way.
    let any_type = l.builtins[&Builtin::AnyType];
    let any_simple_type = l.builtins[&Builtin::AnySimpleType];
    for i in 0..l.types.len() as u32 {
        match l.types.get_mut(i) {
            TypeDefinition::Simple(s) => {
                if s.base.is_placeholder() {
                    s.base = any_simple_type;
                }
                if s.item_type.is_some_and(|t| t.is_placeholder()) {
                    s.item_type = Some(any_simple_type);
                }
                for m in &mut s.member_types {
                    if m.is_placeholder() {
                        *m = any_simple_type;
                    }
                }
            }
            TypeDefinition::Complex(c) => {
                if c.base.is_placeholder() {
                    c.base = any_type;
                }
            }
        }
    }

    // An identity constraint reached by `ref` that never resolved. Unlike a
    // type there is no sensible substitute — the constraint simply is not
    // there — so the slot goes away rather than pointing at something wrong.
    for i in 0..l.elements.len() as u32 {
        l.elements
            .get_mut(i)
            .identity_constraints
            .retain(|c| !c.is_placeholder());
    }
    // Attributes need the same repair, and a different fallback: an attribute
    // may only carry a simple type, so xs:anyType would be a lie. Reached by a
    // `type` that is not even a well-formed QName — nothing binds, and the
    // declaration keeps its placeholder into `Schemas`. Found by fuzzing.
    let any_simple = l.builtins[&Builtin::AnySimpleType];
    for i in 0..l.attributes.len() as u32 {
        let a = l.attributes.get_mut(i);
        if a.type_id.is_placeholder() {
            a.type_id = any_simple;
        }
    }

    // A type whose *entire* content is a dangling reference. The loops above
    // prune dangling particles out of their containers, but a content
    // particle has no container to be pruned from — it hangs off
    // `ComplexType::content` directly, so it survived and reached `Schemas`
    // as a placeholder. Found by the W3C suite, on a schema whose chameleon
    // include could not be resolved.
    for i in 0..l.types.len() as u32 {
        let drop = match l.types.get(i) {
            TypeDefinition::Complex(c) => match c.content.particle() {
                Some(p) => particle_is_dangling(l, p),
                None => false,
            },
            TypeDefinition::Simple(_) => false,
        };
        if drop {
            if let TypeDefinition::Complex(c) = l.types.get_mut(i) {
                c.content = ContentType::Empty;
            }
        }
    }

    // Everything above unlinks dangling particles from whatever *contained*
    // them, but the particles themselves stay in the arena, still holding the
    // placeholder id. Nothing reachable points at them — and yet
    // `Schemas::iter_particles` walks the arena, not the reachable graph, so a
    // caller enumerating components still meets one and hands it straight back
    // to `child_particles`, which indexes the placeholder and panics.
    //
    // So neutralize the terms too. The invariant `Schemas` is supposed to
    // carry is that no placeholder survives compilation *anywhere*, not just
    // where a traversal from the roots happens to look. An empty sequence is
    // the inert particle: unreachable as it already was, and harmless when
    // enumerated. Found by fuzzing the loader.
    for i in 0..l.particles.len() as u32 {
        let dangling = match &l.particles.get(i).term {
            Term::Element(e) => e.is_placeholder(),
            Term::GroupRef(g) => g.is_placeholder(),
            _ => false,
        };
        if dangling {
            l.particles.get_mut(i).term = Term::Group(ModelGroup {
                compositor: Compositor::Sequence,
                particles: Vec::new(),
            });
        }
    }
}

fn particle_is_dangling(l: &Loader<'_>, p: ParticleId) -> bool {
    match &l.particles.get(p.0).term {
        Term::Element(e) => e.is_placeholder(),
        Term::GroupRef(g) => g.is_placeholder(),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 2. Attribute group flattening
// ---------------------------------------------------------------------------

/// Expands `xs:attributeGroup` references into direct attribute uses.
///
/// Groups may reference groups, so each is expanded in place once everything
/// it references has been.
fn merge_attribute_groups(l: &mut Loader<'_>) {
    let (order, circular) = references_first(l.attribute_groups.len(), |i| {
        l.attribute_groups
            .get(i as u32)
            .attribute_group_refs
            .iter()
            .map(|g| g.index())
            .collect()
    });
    for &(_, back) in &circular {
        let g = l.attribute_groups.get(back as u32);
        let shown = l.names.display(g.name);
        let span = g.span.clone();
        l.diags.push(
            Diagnostic::error(
                DiagCode::CircularDefinition,
                format!("attribute group `{shown}` references itself"),
            )
            .at(span),
        );
    }
    let mut expanded = vec![false; order.len()];
    for id in order {
        let group = l.attribute_groups.get(id as u32);
        let mut uses = group.attribute_uses.clone();
        let mut wildcard = group.attribute_wildcard.clone();
        for r in &group.attribute_group_refs {
            // Not yet expanded only where the references form a cycle.
            if !expanded[r.index()] {
                continue;
            }
            let inner = l.attribute_groups.get(r.0);
            for u in &inner.attribute_uses {
                if !uses.iter().any(|e| e.attribute == u.attribute) {
                    uses.push(u.clone());
                }
            }
            if let Some(w) = &inner.attribute_wildcard {
                wildcard = Some(match wildcard {
                    Some(acc) => acc.intersect(w),
                    None => w.clone(),
                });
            }
        }
        let group = l.attribute_groups.get_mut(id as u32);
        group.attribute_uses = uses;
        group.attribute_wildcard = wildcard;
        expanded[id] = true;
    }

    for i in 0..l.types.len() as u32 {
        let refs = match l.types.get(i) {
            TypeDefinition::Complex(c) => c.attribute_group_refs.clone(),
            TypeDefinition::Simple(_) => continue,
        };
        if refs.is_empty() {
            continue;
        }
        let mut extra = Vec::new();
        let mut from_groups: Option<Wildcard> = None;
        for g in refs {
            let group = l.attribute_groups.get(g.0);
            extra.extend(group.attribute_uses.iter().cloned());
            // A wildcard written inside an attribute group reaches every
            // type that references the group, and several of them
            // *intersect*: an attribute must satisfy each.
            if let Some(w) = &group.attribute_wildcard {
                from_groups = Some(match from_groups {
                    Some(acc) => acc.intersect(w),
                    None => w.clone(),
                });
            }
        }
        if let TypeDefinition::Complex(c) = l.types.get_mut(i) {
            for u in extra {
                if !c.attribute_uses.iter().any(|e| e.attribute == u.attribute) {
                    c.attribute_uses.push(u);
                }
            }
            // The *complete wildcard*: the type's own, narrowed by every one
            // its groups brought in.
            c.attribute_wildcard = match (c.attribute_wildcard.take(), from_groups) {
                (Some(own), Some(g)) => Some(own.intersect(&g)),
                (own, g) => own.or(g),
            };
        }
    }
}

/// Orders `n` components so that each comes after everything it references,
/// with the references that close a cycle, as `(from, to)`.
///
/// Such an order is what lets a pass over references work without recursing.
/// XML nesting is bounded before a schema is parsed, but a chain of references
/// is as long as its author likes, and one stack frame per link overflowed the
/// stack — which aborts the process, and is not an error anyone can catch.
fn references_first(
    n: usize,
    references: impl Fn(usize) -> Vec<usize>,
) -> (Vec<usize>, Vec<(usize, usize)>) {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Unseen,
        Open,
        Done,
    }
    let mut marks = vec![Mark::Unseen; n];
    let mut order = Vec::with_capacity(n);
    let mut circular = Vec::new();
    for root in 0..n {
        if marks[root] != Mark::Unseen {
            continue;
        }
        marks[root] = Mark::Open;
        let mut stack = vec![(root, references(root).into_iter())];
        while let Some((id, rest)) = stack.last_mut() {
            let id = *id;
            match rest.next() {
                None => {
                    marks[id] = Mark::Done;
                    order.push(id);
                    stack.pop();
                }
                // A placeholder: the reference named nothing.
                Some(to) if to >= n => {}
                Some(to) => match marks[to] {
                    Mark::Open => circular.push((id, to)),
                    Mark::Done => {}
                    Mark::Unseen => {
                        marks[to] = Mark::Open;
                        stack.push((to, references(to).into_iter()));
                    }
                },
            }
        }
    }
    (order, circular)
}

// ---------------------------------------------------------------------------
// Model group bounds
// ---------------------------------------------------------------------------

/// How many particles a content model may come to with its group references
/// written out.
///
/// Far past any real model — the automaton stops being exact at 4,096 — and
/// there because a group naming another twice doubles it: thirty such groups
/// are two kilobytes of schema and a billion particles.
const MAX_EXPANDED_PARTICLES: usize = 100_000;

/// What a group comes to once its references are written out.
#[derive(Clone, Copy, Default)]
struct Extent {
    depth: usize,
    particles: usize,
}

/// Cuts the references that would make expanding a model group unbounded: one
/// that leads back to its own group, and one past the depth or size limits.
///
/// Everything that reads a content model after this follows group references
/// by recursing. Doing it here, once, is what bounds all of them; the cut
/// reference becomes an empty sequence, and the schema is in error.
fn bound_model_groups(l: &mut Loader<'_>) {
    let named = l.model_groups.len();
    let (order, circular) = references_first(named, |i| {
        let mut refs = Vec::new();
        walk_inline(
            l,
            &l.model_groups.get(i as u32).group.particles,
            |_, t, _| {
                if let Term::GroupRef(g) = t {
                    refs.push(g.index());
                }
            },
        );
        refs
    });
    let circular: FxHashSet<(usize, usize)> = circular.into_iter().collect();

    let mut extents = vec![Extent::default(); named];
    for id in order {
        let particles = l.model_groups.get(id as u32).group.particles.clone();
        extents[id] = bound_references(l, &particles, &extents, |g| circular.contains(&(id, g)));
    }
    for i in 0..l.types.len() as u32 {
        let TypeDefinition::Complex(c) = l.types.get(i) else {
            continue;
        };
        if let Some(p) = c.content.particle().filter(|p| !p.is_placeholder()) {
            bound_references(l, &[p], &extents, |_| false);
        }
    }
}

/// Measures one content model, cutting the references that break a limit.
fn bound_references(
    l: &mut Loader<'_>,
    particles: &[ParticleId],
    extents: &[Extent],
    circular: impl Fn(usize) -> bool,
) -> Extent {
    let max_depth = l.max_depth();
    let mut total = Extent::default();
    let mut cut = Vec::new();
    walk_inline(l, particles, |pid, term, depth| {
        total.particles += 1;
        total.depth = total.depth.max(depth);
        let Term::GroupRef(g) = term else { return };
        let Some(inner) = extents.get(g.index()) else {
            return;
        };
        let name = || l.names.display(l.model_groups.get(g.0).name);
        let depth = depth + inner.depth;
        let size = total.particles.saturating_add(inner.particles);
        let (code, message, help) = if circular(g.index()) {
            (
                DiagCode::CircularDefinition,
                format!("model group `{}` contains itself", name()),
                "a group may not be reached from its own content, however indirectly".to_string(),
            )
        } else if depth > max_depth {
            (
                DiagCode::Unsupported,
                format!(
                    "the reference to model group `{}` nests this content model deeper than \
                     {max_depth} levels",
                    name()
                ),
                "a trusted schema that needs more can raise `max_depth`".to_string(),
            )
        } else if size > MAX_EXPANDED_PARTICLES {
            (
                DiagCode::Unsupported,
                format!(
                    "the reference to model group `{}` takes this content model past \
                     {MAX_EXPANDED_PARTICLES} particles",
                    name()
                ),
                "group references are counted as if written out, so one group naming another \
                 twice doubles it"
                    .to_string(),
            )
        } else {
            total.depth = total.depth.max(depth);
            total.particles = size;
            return;
        };
        cut.push((pid, code, message, help));
    });
    for (pid, code, message, help) in cut {
        let p = l.particles.get_mut(pid.0);
        p.term = Term::Group(ModelGroup {
            compositor: Compositor::Sequence,
            particles: Vec::new(),
        });
        let span = p.span.clone();
        l.diags
            .push(Diagnostic::error(code, message).at(span).with_help(help));
    }
    total
}

/// Visits particles and those of the groups written inside them, with how
/// deep each sits, without following a reference.
fn walk_inline(
    l: &Loader<'_>,
    particles: &[ParticleId],
    mut visit: impl FnMut(ParticleId, &Term, usize),
) {
    let mut stack: Vec<(ParticleId, usize)> = particles.iter().rev().map(|p| (*p, 1)).collect();
    while let Some((pid, depth)) = stack.pop() {
        let term = &l.particles.get(pid.0).term;
        visit(pid, term, depth);
        if let Term::Group(g) = term {
            stack.extend(g.particles.iter().rev().map(|p| (*p, depth + 1)));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Inherited attribute uses
// ---------------------------------------------------------------------------

/// Folds each complex type's base chain into its own attribute uses.
///
/// **Both** derivation methods inherit attributes, unlike content models
/// where extension appends and restriction replaces. Extension adds uses;
/// restriction may only narrow one already present, or remove it with
/// `use="prohibited"`.
///
/// Without this, a type that extends another without adding attributes has
/// none at all — and that is not a corner case. GML's whole measure family is
/// vacuous extensions of `gml:MeasureType`, so every one of its twenty
/// measure types would report no `uom`.
fn merge_inherited_attributes(l: &mut Loader<'_>) {
    for id in bases_first(l) {
        let TypeDefinition::Complex(c) = l.types.get(id) else {
            continue;
        };
        if c.base.0 == id || c.base.is_placeholder() {
            continue;
        }
        let TypeDefinition::Complex(base) = l.types.get(c.base.0) else {
            continue;
        };
        let mut out = base.attribute_uses.clone();
        for u in &c.attribute_uses {
            let name = l.attributes.get(u.attribute.0).name;
            // An own use replaces the inherited one for the same attribute —
            // that is how a restriction narrows or prohibits.
            match out
                .iter()
                .position(|e| l.attributes.get(e.attribute.0).name == name)
            {
                Some(i) => out[i] = u.clone(),
                None => out.push(u.clone()),
            }
        }
        if let TypeDefinition::Complex(c) = l.types.get_mut(id) {
            c.attribute_uses = out;
        }
    }
}

/// Every type, each after the type it derives from. A derivation cycle is
/// reported by `check_cycles`; here it is simply entered somewhere.
fn bases_first(l: &Loader<'_>) -> Vec<u32> {
    let (order, _) = references_first(l.types.len(), |i| {
        next_base(l, TypeId::from_index(i))
            .map(|b| b.index())
            .into_iter()
            .collect()
    });
    order.into_iter().map(|i| i as u32).collect()
}

/// The `{attribute wildcard}` each complex type ends up with, once its base
/// chain is taken into account.
///
/// Extension may only widen, so the wildcard is the **union** of the type's
/// own complete wildcard and the base's — the opposite direction from the
/// intersection that combined `xs:attributeGroup` references into the
/// complete wildcard in the first place. Restriction states its wildcard in
/// full and keeps only what it declared, which is where the walk stops.
fn merge_inherited_wildcards(l: &mut Loader<'_>) {
    for id in bases_first(l) {
        let TypeDefinition::Complex(c) = l.types.get(id) else {
            continue;
        };
        if c.derivation != DerivationMethod::Extension || c.base.0 == id || c.base.is_placeholder()
        {
            continue;
        }
        let TypeDefinition::Complex(base) = l.types.get(c.base.0) else {
            continue;
        };
        let out = match (&c.attribute_wildcard, &base.attribute_wildcard) {
            (Some(own), Some(inherited)) => Some(own.union(inherited)),
            (own, inherited) => own.as_ref().or(inherited.as_ref()).cloned(),
        };
        if let TypeDefinition::Complex(c) = l.types.get_mut(id) {
            c.attribute_wildcard = out;
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Simple content
// ---------------------------------------------------------------------------

/// Points a `simpleContent` complex type at the simple type it validates
/// character data against, which is its base's.
fn resolve_simple_content(l: &mut Loader<'_>) {
    // A restriction that narrowed its base with facets built an anonymous
    // simple type for them, whose base is whatever the *complex* base
    // validates against. That is only knowable once the chain can be walked,
    // which is here — and the walk must not see these types half-built, so
    // they are filled in first.
    for (anon, owner, inline) in std::mem::take(&mut l.simple_content_facets) {
        let base_of_owner = match l.types.get(owner.0) {
            TypeDefinition::Complex(c) => c.base,
            TypeDefinition::Simple(_) => continue,
        };
        let resolved = inline.unwrap_or_else(|| simple_content_of(l, base_of_owner));
        // A restriction of a list or union is still one, so the variety and
        // its members come from the type being restricted.
        let inherited = match l.types.get(resolved.0) {
            TypeDefinition::Simple(t) => {
                Some((t.variety, t.item_type, t.member_types.clone(), t.primitive))
            }
            TypeDefinition::Complex(_) => None,
        };
        if let TypeDefinition::Simple(t) = l.types.get_mut(anon.0) {
            t.base = resolved;
            if let Some((variety, item, members, primitive)) = inherited {
                t.variety = variety;
                t.item_type = item;
                t.member_types = members;
                t.primitive = primitive;
            }
        }
    }

    // Bases first, so each finds its base's answer one link away.
    for i in bases_first(l) {
        let (needs, base) = match l.types.get(i) {
            TypeDefinition::Complex(c) => match c.content {
                ContentType::Simple(t) if t.is_placeholder() => (true, c.base),
                _ => (false, TypeId::PLACEHOLDER),
            },
            TypeDefinition::Simple(_) => continue,
        };
        if !needs {
            continue;
        }
        let resolved = simple_content_of(l, base);
        if let TypeDefinition::Complex(c) = l.types.get_mut(i) {
            c.content = ContentType::Simple(resolved);
        }
    }
}

/// The simple type a `simpleContent` chain ultimately validates against.
///
/// The base is either a simple type — use it — or a complex type with simple
/// content of its own, whose base may in turn be another such complex type.
/// Following one link is not enough, and neither is resolving the arena in
/// index order: a base may be declared *after* the type deriving from it, in
/// which case its own content is still a placeholder when we get here. That
/// made validation depend on declaration order, silently, which is how
/// `<x>` restricting a complex `Base` declared below it came to report that a
/// complex type has no value space.
///
/// Walking the chain per type removes the ordering assumption. Anything that
/// is not a simple-content link ends the walk and is returned unchanged, so a
/// `simpleContent` over element-only content still reports the error it
/// should.
fn simple_content_of(l: &Loader<'_>, start: TypeId) -> TypeId {
    let mut id = start;
    // `check_cycles` runs after this pass, so a circular base chain is still
    // representable here and the walk needs its own bound. No chain that
    // ends has more links than there are types.
    for _ in 0..l.types.len() {
        match l.types.get(id.0) {
            TypeDefinition::Simple(_) => return id,
            TypeDefinition::Complex(c) => match c.content {
                // Already resolved by an earlier iteration: it is a simple type.
                ContentType::Simple(t) if !t.is_placeholder() => return t,
                // Unresolved simple content — keep climbing.
                ContentType::Simple(_) if c.base != id => id = c.base,
                _ => return id,
            },
        }
    }
    id
}

// ---------------------------------------------------------------------------
// 5. Cycle detection
// ---------------------------------------------------------------------------

fn check_cycles(l: &mut Loader<'_>) {
    let mut reported = FxHashSet::default();
    for i in 0..l.types.len() as u32 {
        let start = TypeId(i);
        let mut slow = start;
        let mut fast = start;
        // Floyd's cycle detection over the derivation chain.
        while let (Some(f1), true) = (next_base(l, fast), true) {
            let Some(f2) = next_base(l, f1) else { break };
            fast = f2;
            slow = next_base(l, slow).unwrap_or(slow);
            if slow == fast {
                if reported.insert(slow) {
                    let name = l.types.get(slow.0).name();
                    let shown = name
                        .map(|n| l.names.display(n))
                        .unwrap_or_else(|| "<anonymous>".into());
                    let span = l.types.get(slow.0).span().clone();
                    l.diags.push(
                        Diagnostic::error(
                            DiagCode::CircularDefinition,
                            format!("type `{shown}` is derived from itself"),
                        )
                        .at(span),
                    );
                }
                break;
            }
        }
    }
}

/// Reports a simple type that reaches itself through its item or member types.
///
/// Separate from the derivation walk above, which follows `base` only. A list
/// of itself and a union containing itself are just as circular, and checking
/// a value against one would not terminate — the fuzzer found the schema that
/// does it before anyone wrote it on purpose.
fn check_structural_cycles(l: &mut Loader<'_>) {
    // Grey means "on the current path", black means "finished and clean".
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        White,
        Grey,
        Black,
    }
    let n = l.types.len();
    let mut marks = vec![Mark::White; n];
    let mut found = Vec::new();

    // An explicit stack: a schema is untrusted input, so the recursion depth
    // would be too.
    for root in 0..n as u32 {
        if marks[root as usize] != Mark::White {
            continue;
        }
        let mut stack = vec![(root, 0usize)];
        marks[root as usize] = Mark::Grey;
        while let Some((id, next)) = stack.pop() {
            let edges = structural_edges(l, TypeId(id));
            match edges.get(next) {
                None => {
                    marks[id as usize] = Mark::Black;
                }
                Some(&child) => {
                    stack.push((id, next + 1));
                    let c = child.index();
                    if c >= n {
                        continue;
                    }
                    match marks[c] {
                        Mark::Grey => found.push(TypeId(child.0)),
                        Mark::White => {
                            marks[c] = Mark::Grey;
                            stack.push((child.0, 0));
                        }
                        Mark::Black => {}
                    }
                }
            }
        }
    }

    let mut reported = FxHashSet::default();
    for id in found {
        if !reported.insert(id) {
            continue;
        }
        let def = l.types.get(id.0);
        let shown = def
            .name()
            .map(|n| l.names.display(n))
            .unwrap_or_else(|| "<anonymous>".into());
        let span = def.span().clone();
        l.diags.push(
            Diagnostic::error(
                DiagCode::CircularDefinition,
                format!("simple type `{shown}` contains itself"),
            )
            .at(span)
            .with_help("a list cannot have itself as its item type, nor a union as a member"),
        );
    }
}

/// The types a simple type is built from: its item type and its members.
///
/// Not `base` — the derivation walk covers that, and following both here would
/// report one cycle twice.
fn structural_edges(l: &Loader<'_>, id: TypeId) -> Vec<TypeId> {
    let TypeDefinition::Simple(s) = l.types.get(id.0) else {
        return Vec::new();
    };
    s.item_type
        .into_iter()
        .chain(s.member_types.iter().copied())
        .filter(|t| !t.is_placeholder())
        .collect()
}

/// The next link in a derivation chain, or `None` at a self-referential root.
fn next_base(l: &Loader<'_>, id: TypeId) -> Option<TypeId> {
    if id.is_placeholder() || id.index() >= l.types.len() {
        return None;
    }
    let base = l.types.get(id.0).base();
    if base == id || base.is_placeholder() {
        None
    } else {
        Some(base)
    }
}

// ---------------------------------------------------------------------------
// 6. Substitution closure
// ---------------------------------------------------------------------------

/// Precomputes, for every head, the transitive set of elements that may
/// substitute for it.
///
/// Substitution is transitive: if `b` substitutes for `a` and `c` for `b`,
/// then `c` may appear wherever `a` is permitted. Without this you cannot
/// know which element names are legal at a position in GML, UBL or WITSML.
fn build_substitution_closure(l: &Loader<'_>) -> FxHashMap<ElementId, Vec<ElementId>> {
    let mut direct: FxHashMap<ElementId, Vec<ElementId>> = FxHashMap::default();
    for i in 0..l.elements.len() as u32 {
        let member = ElementId(i);
        for &head in &l.elements.get(i).substitution_group {
            direct.entry(head).or_default().push(member);
        }
    }

    let mut out: FxHashMap<ElementId, Vec<ElementId>> = FxHashMap::default();
    for &head in direct.keys() {
        let mut seen = FxHashSet::default();
        let mut stack = vec![head];
        let mut members = Vec::new();
        while let Some(cur) = stack.pop() {
            let Some(kids) = direct.get(&cur) else {
                continue;
            };
            for &k in kids {
                if seen.insert(k) {
                    // An abstract member is a head only; it cannot itself
                    // appear in an instance.
                    if !l.elements.get(k.0).is_abstract {
                        members.push(k);
                    }
                    stack.push(k);
                }
            }
        }
        out.insert(head, members);
    }
    out
}

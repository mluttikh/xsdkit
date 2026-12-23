//! Are the facets on a simple type legal facets for that type?
//!
//! Three rules from the datatypes specification, all of which are about the
//! *schema* rather than about any document:
//!
//! 1. **Applicable facets.** Each primitive admits a fixed set. `length` on an
//!    `xs:duration` is not a constraint no document satisfies — it is not a
//!    constraint at all, and the schema is in error.
//! 2. **Facet value validity.** A bound has to be a value of the type it
//!    bounds. `maxInclusive="2005-01-01T00:00:00"` on a restriction of
//!    `xs:dateTimeStamp` names no instant, because a dateTimeStamp requires a
//!    timezone.
//! 3. **Internal consistency.** `minLength` above `maxLength`, `length` beside
//!    either, `fractionDigits` above `totalDigits`: pairs that cannot both
//!    hold.
//!
//! These run against the assembled `Schemas` rather than at load time,
//! because every one of them needs the base type resolved.
//!
//! 4. **Narrowing.** A restriction may only narrow. A bound that widens the
//!    one it inherits admits values the base rejects, so the derived type is
//!    not a subset of it — and a composed range whose minimum sits above its
//!    maximum describes a type that accepts nothing. A facet the base declares
//!    `fixed` may not change at all.
//!
//! Deliberately *not* here: particle subsumption, the same "may only narrow"
//! idea applied to content models. That one is unimplemented as a set (see
//! AGENTS.md §7); these four are each complete on their own.

use crate::datatypes::{Builtin, ExplicitTimezone, FacetKind, FacetSet, Variety, WhiteSpace};
use crate::diagnostics::{DiagCode, Diagnostic, Diagnostics, Severity, Span};
use crate::load::Conformance;
use crate::model::{Schemas, SimpleType, TypeId};
use crate::validate::{self, PatternIssue, ValueValidator};
use crate::values::{self, ParseContext};
use std::cmp::Ordering;

pub(crate) fn check_all(schemas: &Schemas, mode: Conformance) -> Diagnostics {
    let mut diags = Diagnostics::new();
    // Building the validator is what compiles every pattern, once, for this
    // check and every value check after it.
    let v = schemas.value_validator();
    patterns_compile(schemas, mode, &mut diags);
    for (id, def) in schemas.iter_types() {
        let Some(s) = def.as_simple() else { continue };
        // The built-ins are installed by this crate, not read from a
        // document; checking them would only ever accuse ourselves.
        if s.builtin.is_some() {
            continue;
        }
        check_one(schemas, &v, id, s, &mut diags);
    }
    diags
}

fn check_one(
    schemas: &Schemas,
    v: &ValueValidator<'_>,
    id: TypeId,
    s: &SimpleType,
    diags: &mut Diagnostics,
) {
    applicable(schemas, id, s, diags);
    values_are_in_the_base_space(schemas, id, s, diags);
    consistent(s, &s.span, diags);
    narrows(schemas, v, id, s, diags);
}

/// *Pattern value*: an `xs:pattern` has to be an XSD regular expression.
///
/// A pattern that was not compiled is a constraint that is not enforced, and
/// it used to be dropped without a word: the schema built clean and the type
/// accepted anything. Each is now reported once, at the type that declared
/// it, in one of three ways:
///
/// - not a regular expression at all — an error, as for any facet value the
///   schema gets wrong;
/// - valid, but more than the `regex` crate will compile — an error, since
///   the type would otherwise be quietly permissive, and a warning under
///   `Conformance::Lax`, where a caller has said imperfect is acceptable;
/// - a `\p{IsX}` naming a block this build does not know — in XSD 1.1 a
///   warning, as §G.4.2.4 asks, since the escape then matches every
///   character; the same section lets a processor refuse the name only when
///   the user asks. XSD 1.0 lists its blocks, so there the pattern is not a
///   regular expression and this is the first case.
fn patterns_compile(schemas: &Schemas, mode: Conformance, diags: &mut Diagnostics) {
    for (id, issue) in &schemas.prepared_types().pattern_issues {
        let span = schemas[*id].span().clone();
        let d = match issue {
            PatternIssue::Invalid(e) => Diagnostic::error(
                DiagCode::InvalidFacetValue,
                format!(
                    "`xs:pattern` value `{}` is not an XSD regular expression: {}",
                    e.pattern, e.reason
                ),
            )
            .at(span),
            PatternIssue::Unsupported(e) => {
                let mut d = Diagnostic::error(
                    DiagCode::Unsupported,
                    format!(
                        "`xs:pattern` value `{}` cannot be compiled, so it is not enforced: {}",
                        e.pattern, e.reason
                    ),
                )
                .at(span)
                .with_help(
                    "the pattern is valid XSD; the regular expression engine refused it, \
                     most often for its size",
                );
                if mode == Conformance::Lax {
                    d.severity = Severity::Warning;
                }
                d
            }
            PatternIssue::UnknownBlock { pattern, block } => Diagnostic::warning(
                DiagCode::InvalidFacetValue,
                format!(
                    "`xs:pattern` value `{pattern}` names `Is{block}`, which is not a Unicode {} \
                     block, so it matches every character",
                    crate::regex::UNICODE_VERSION
                ),
            )
            .at(span)
            .with_help(
                "block names drop spaces and keep hyphens and case, as in `IsLatin-1Supplement`",
            ),
        };
        diags.push(d);
    }
}

/// Rule 4: a restriction may only narrow.
///
/// Two halves, and both are needed. A bound declared here must not widen the
/// one it inherits — `minInclusive="5"` under a base that already said 10
/// admits values the base rejects, so the derived type is not a subset of it.
/// And the composed set has to describe a non-empty range at all: a type whose
/// effective minimum sits above its effective maximum accepts nothing, which
/// is never what the author meant and is not a legal type.
fn narrows(
    schemas: &Schemas,
    v: &ValueValidator<'_>,
    id: TypeId,
    s: &SimpleType,
    diags: &mut Diagnostics,
) {
    let (variety, ..) = validate::effective_variety(schemas, id);
    let own = &s.facets;

    // The bounds live in a value space, so they need a built-in to parse
    // against — and a union has no single one.
    let builtin = validate::nearest_builtin(schemas, s.base);
    let bounded = builtin
        .filter(|b| variety == Variety::Atomic && !matches!(b, Builtin::QName | Builtin::Notation));
    let cmp = |a: &str, b: &str| {
        let cx = ParseContext::new().version(schemas.xsd_version);
        let value = |lex| values::parse_with(bounded?, lex, &cx).ok();
        value(a)?.partial_cmp_value(&value(b)?)
    };

    let base = v.effective_facets(s.base);
    let mut err = |msg: String| {
        diags.push(Diagnostic::error(DiagCode::ConflictingFacets, msg).at(s.span.clone()));
    };
    let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(a), Some(b)) => a == b || cmp(a, b) == Some(Ordering::Equal),
        _ => a == b,
    };

    // A fixed facet may be repeated and not changed, even to something
    // narrower. Reported once, so what it did instead is not asked below.
    let mut changed = Vec::new();
    if let Some(b) = base {
        for kind in declared_kinds(own) {
            let kept = match kind {
                _ if !b.fixed.contains(&kind) => continue,
                FacetKind::Length => own.length == b.length,
                FacetKind::MinLength => own.min_length == b.min_length,
                FacetKind::MaxLength => own.max_length == b.max_length,
                FacetKind::WhiteSpace => own.white_space == b.white_space,
                FacetKind::MaxInclusive => same(&own.max_inclusive, &b.max_inclusive),
                FacetKind::MaxExclusive => same(&own.max_exclusive, &b.max_exclusive),
                FacetKind::MinInclusive => same(&own.min_inclusive, &b.min_inclusive),
                FacetKind::MinExclusive => same(&own.min_exclusive, &b.min_exclusive),
                FacetKind::TotalDigits => own.total_digits == b.total_digits,
                FacetKind::FractionDigits => own.fraction_digits == b.fraction_digits,
                FacetKind::ExplicitTimezone => own.explicit_timezone == b.explicit_timezone,
                FacetKind::MinScale => own.min_scale == b.min_scale,
                FacetKind::MaxScale => own.max_scale == b.max_scale,
                // These combine with the inherited ones and cannot be fixed.
                FacetKind::Pattern | FacetKind::Enumeration | FacetKind::Assertion => continue,
            };
            if !kept {
                changed.push(kind);
                err(format!(
                    "`xs:{kind}` is fixed by the type this restricts, so it cannot be changed"
                ));
            }
        }
    }
    let free = |kind: FacetKind| !changed.contains(&kind);

    // `whiteSpace` may only do more, and a timezone once required or
    // prohibited stays so. The built-ins settle both without declaring a
    // facet, and a list always collapses.
    let inherited = base
        .and_then(|b| b.white_space)
        .or((variety == Variety::List).then_some(WhiteSpace::Collapse))
        .or(builtin.map(Builtin::white_space));
    if let (Some(o), Some(i)) = (own.white_space, inherited) {
        if o < i && free(FacetKind::WhiteSpace) {
            let name = |w| match w {
                WhiteSpace::Preserve => "preserve",
                WhiteSpace::Replace => "replace",
                WhiteSpace::Collapse => "collapse",
            };
            err(format!(
                "`xs:whiteSpace` `{}` keeps whitespace the inherited `{}` removes",
                name(o),
                name(i)
            ));
        }
    }
    let inherited = base
        .and_then(|b| b.explicit_timezone)
        .or((builtin == Some(Builtin::DateTimeStamp)).then_some(ExplicitTimezone::Required));
    if let (Some(o), Some(i)) = (own.explicit_timezone, inherited) {
        if o != i && i != ExplicitTimezone::Optional && free(FacetKind::ExplicitTimezone) {
            err(format!(
                "`xs:explicitTimezone` cannot loosen the inherited `{}`",
                match i {
                    ExplicitTimezone::Required => "required",
                    _ => "prohibited",
                }
            ));
        }
    }

    // Sizes and digit counts are plain integers, so they compare without a
    // value space and apply to lists as well as atomic types.
    if let Some(b) = base {
        // An integer has no fraction digits, which its built-in type says by
        // what it parses rather than by a facet.
        let fraction = b.fraction_digits.or(builtin
            .is_some_and(|b| b.derives_from(Builtin::Integer))
            .then_some(0));
        let counts = [
            (
                FacetKind::MinScale,
                own.min_scale.map(i64::from),
                b.min_scale.map(i64::from),
                false,
            ),
            (
                FacetKind::MaxScale,
                own.max_scale.map(i64::from),
                b.max_scale.map(i64::from),
                true,
            ),
            (
                FacetKind::MinLength,
                count(own.min_length),
                count(b.min_length),
                false,
            ),
            (
                FacetKind::MaxLength,
                count(own.max_length),
                count(b.max_length),
                true,
            ),
            (
                FacetKind::TotalDigits,
                own.total_digits.map(i64::from),
                b.total_digits.map(i64::from),
                true,
            ),
            (
                FacetKind::FractionDigits,
                own.fraction_digits.map(i64::from),
                fraction.map(i64::from),
                true,
            ),
        ];
        for (kind, o, i, upper) in counts {
            let (Some(o), Some(i)) = (o, i) else { continue };
            if free(kind) && if upper { o > i } else { o < i } {
                err(format!("`xs:{kind}` {o} is wider than the inherited {i}"));
            }
        }
        // `length` fixes the size outright, so any inherited one it disagrees
        // with is a contradiction rather than a widening.
        if let (Some(o), Some(i)) = (own.length, b.length) {
            if o != i && free(FacetKind::Length) {
                err(format!("`xs:length` {o} disagrees with the inherited {i}"));
            }
        }
    }

    // Half one: each bound declared here against the one it inherits, of
    // whichever kind. `minInclusive="1"` under `minExclusive="10"` widens as
    // much as `minExclusive="1"` would, and at the same value the exclusive
    // one is the narrower.
    if bounded.is_none() {
        return;
    }
    if let Some(b) = base {
        for (kind, o, upper) in [
            (FacetKind::MinInclusive, &own.min_inclusive, false),
            (FacetKind::MinExclusive, &own.min_exclusive, false),
            (FacetKind::MaxInclusive, &own.max_inclusive, true),
            (FacetKind::MaxExclusive, &own.max_exclusive, true),
        ] {
            let Some(o) = o.as_ref().filter(|_| free(kind)) else {
                continue;
            };
            let (inclusive, exclusive) = if upper {
                (&b.max_inclusive, &b.max_exclusive)
            } else {
                (&b.min_inclusive, &b.min_exclusive)
            };
            let (Some(i), excludes) = (match exclusive {
                Some(_) => (exclusive, true),
                None => (inclusive, false),
            }) else {
                continue;
            };
            let includes = matches!(kind, FacetKind::MinInclusive | FacetKind::MaxInclusive);
            let widened = match cmp(o, i) {
                Some(Ordering::Equal) => excludes && includes,
                Some(ord) => (ord == Ordering::Greater) == upper,
                None => false,
            };
            if widened {
                let inherited = match (upper, excludes) {
                    (false, false) => FacetKind::MinInclusive,
                    (false, true) => FacetKind::MinExclusive,
                    (true, false) => FacetKind::MaxInclusive,
                    (true, true) => FacetKind::MaxExclusive,
                };
                err(if inherited == kind {
                    format!("`xs:{kind}` `{o}` is wider than the inherited `{i}`")
                } else {
                    format!("`xs:{kind}` `{o}` is wider than the inherited `xs:{inherited}` `{i}`")
                });
            }
        }
    }

    // Half two: the composed range has to hold something. Taking the effective
    // set rather than the declared one is what catches a bound that widens
    // past a *different* bound on the base — a minimum raised above an
    // inherited maximum is not a narrowing, it is an empty type.
    let Some(eff) = v.effective_facets(id) else {
        return;
    };
    let lower = eff.min_inclusive.as_ref().or(eff.min_exclusive.as_ref());
    let upper = eff.max_inclusive.as_ref().or(eff.max_exclusive.as_ref());
    if let (Some(lo), Some(hi)) = (lower, upper) {
        let strict = eff.min_exclusive.is_some() || eff.max_exclusive.is_some();
        match cmp(lo, hi) {
            Some(Ordering::Greater) => {
                err(format!("the minimum `{lo}` is above the maximum `{hi}`"))
            }
            // Equal bounds admit that one value — unless either end excludes
            // it, and then the type accepts nothing at all.
            Some(Ordering::Equal) if strict => err(format!(
                "`{lo}` is both the minimum and the maximum, and one end excludes it"
            )),
            _ => {}
        }
    }
}

fn count(n: Option<u64>) -> Option<i64> {
    n.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
}

/// Rule 1: every facet declared here must be one this datatype admits.
fn applicable(schemas: &Schemas, id: TypeId, s: &SimpleType, diags: &mut Diagnostics) {
    // The variety decides for a list or a union; only an atomic type defers
    // to its primitive.
    let (variety, ..) = validate::effective_variety(schemas, id);
    let declared = declared_kinds(&s.facets);

    for kind in declared {
        let ok = match variety {
            Variety::List => matches!(
                kind,
                FacetKind::Length
                    | FacetKind::MinLength
                    | FacetKind::MaxLength
                    | FacetKind::Pattern
                    | FacetKind::Enumeration
                    | FacetKind::WhiteSpace
                    | FacetKind::Assertion
            ),
            // A union has no lexical space of its own to measure and no
            // order to bound; all it can do is name values and shapes.
            Variety::Union => matches!(
                kind,
                FacetKind::Pattern | FacetKind::Enumeration | FacetKind::Assertion
            ),
            // No built-in ancestor means the base never resolved. Silence
            // here: the unresolved reference is the error worth reporting.
            Variety::Atomic => match validate::nearest_builtin(schemas, id) {
                Some(b) => b.allows_facet(kind),
                None => true,
            },
        };
        if !ok {
            let what = match variety {
                Variety::Atomic => validate::nearest_builtin(schemas, id)
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "this type".into()),
                Variety::List => "a list type".into(),
                Variety::Union => "a union type".into(),
            };
            diags.push(
                Diagnostic::error(
                    DiagCode::FacetNotApplicable,
                    format!("`xs:{kind}` is not applicable to {what}"),
                )
                .at(s.span.clone()),
            );
        }
    }
}

/// Rule 2: a bound, and each enumerated value, must be a value of the base.
///
/// Checked against the base's *built-in* ancestor rather than the base itself.
/// The narrower question — does the bound also satisfy the base's own facets —
/// is a derivation rule, and answering half of one is worse than answering
/// none: a schema that legally narrows a range in two steps would be rejected.
fn values_are_in_the_base_space(
    schemas: &Schemas,
    id: TypeId,
    s: &SimpleType,
    diags: &mut Diagnostics,
) {
    let (variety, ..) = validate::effective_variety(schemas, id);
    if variety != Variety::Atomic {
        return;
    }
    let Some(builtin) = validate::nearest_builtin(schemas, s.base) else {
        return;
    };
    let f = &s.facets;
    // A QName or NOTATION value is a prefix plus a local name, and the prefix
    // only means something against the bindings in scope where it was
    // written. The loader captures those beside the enumeration, so its
    // literals can be checked — but neither datatype is ordered, so the
    // bounds below say nothing about them.
    let ordered = !matches!(builtin, Builtin::QName | Builtin::Notation);
    let bounds = [
        (FacetKind::MinInclusive, &f.min_inclusive),
        (FacetKind::MaxInclusive, &f.max_inclusive),
        (FacetKind::MinExclusive, &f.min_exclusive),
        (FacetKind::MaxExclusive, &f.max_exclusive),
    ];
    if ordered {
        for (kind, value) in bounds {
            let Some(v) = value else { continue };
            if let Err(e) = values::parse_with(
                builtin,
                v,
                &ParseContext::new().version(schemas.xsd_version),
            ) {
                diags.push(
                    Diagnostic::error(
                        DiagCode::InvalidFacetValue,
                        format!(
                            "`xs:{kind}` value `{v}` is not a valid {builtin}: {}",
                            e.reason
                        ),
                    )
                    .at(s.span.clone()),
                );
            }
        }
    }
    for v in f.enumeration.iter().flatten() {
        if let Err(e) = values::parse_with(
            builtin,
            v,
            &ParseContext::new()
                .version(schemas.xsd_version)
                .namespaces(&f.namespaces),
        ) {
            diags.push(
                Diagnostic::error(
                    DiagCode::InvalidFacetValue,
                    format!(
                        "`xs:enumeration` value `{v}` is not a valid {builtin}: {}",
                        e.reason
                    ),
                )
                .at(s.span.clone()),
            );
        }
    }
}

/// Rule 3: pairs declared at this step that cannot both hold.
fn consistent(s: &SimpleType, span: &Span, diags: &mut Diagnostics) {
    let f = &s.facets;
    let mut err = |msg: String| {
        diags.push(Diagnostic::error(DiagCode::ConflictingFacets, msg).at(span.clone()));
    };

    // `length` fixes what the other two bound, so declaring them together at
    // one step is a contradiction even when the numbers happen to agree.
    if f.length.is_some() {
        if f.min_length.is_some() {
            err("`xs:length` and `xs:minLength` cannot both be declared here".into());
        }
        if f.max_length.is_some() {
            err("`xs:length` and `xs:maxLength` cannot both be declared here".into());
        }
    }
    if let (Some(min), Some(max)) = (f.min_length, f.max_length) {
        if min > max {
            err(format!("`xs:minLength` {min} exceeds `xs:maxLength` {max}"));
        }
    }
    // The inclusive/exclusive pairs are checked in the loader instead:
    // `FacetSet::restrict` clears one when the other is set, which is right
    // across restriction steps and leaves nothing to see within one.
    if let (Some(t), Some(fd)) = (f.total_digits, f.fraction_digits) {
        if fd > t {
            err(format!(
                "`xs:fractionDigits` {fd} exceeds `xs:totalDigits` {t}"
            ));
        }
    }
    // totalDigits is a positiveInteger; zero significant digits is no number.
    if f.total_digits == Some(0) {
        err("`xs:totalDigits` must be at least 1".into());
    }
    if let (Some(min), Some(max)) = (f.min_scale, f.max_scale) {
        if min > max {
            err(format!("`xs:minScale` {min} exceeds `xs:maxScale` {max}"));
        }
    }
}

/// Which facets this step actually declared.
fn declared_kinds(f: &FacetSet) -> Vec<FacetKind> {
    let mut out = Vec::new();
    let mut add = |present: bool, k: FacetKind| {
        if present {
            out.push(k);
        }
    };
    add(f.length.is_some(), FacetKind::Length);
    add(f.min_length.is_some(), FacetKind::MinLength);
    add(f.max_length.is_some(), FacetKind::MaxLength);
    add(!f.patterns.is_empty(), FacetKind::Pattern);
    add(f.enumeration.is_some(), FacetKind::Enumeration);
    add(f.white_space.is_some(), FacetKind::WhiteSpace);
    add(f.max_inclusive.is_some(), FacetKind::MaxInclusive);
    add(f.max_exclusive.is_some(), FacetKind::MaxExclusive);
    add(f.min_inclusive.is_some(), FacetKind::MinInclusive);
    add(f.min_exclusive.is_some(), FacetKind::MinExclusive);
    add(f.total_digits.is_some(), FacetKind::TotalDigits);
    add(f.fraction_digits.is_some(), FacetKind::FractionDigits);
    add(f.explicit_timezone.is_some(), FacetKind::ExplicitTimezone);
    add(f.min_scale.is_some(), FacetKind::MinScale);
    add(f.max_scale.is_some(), FacetKind::MaxScale);
    add(!f.assertions.is_empty(), FacetKind::Assertion);
    out
}

//! `xs:key`, `xs:keyref` and `xs:unique` — the restricted XPath they use, and
//! matching it against a document as it streams past.
//!
//! # Why this XPath is not XPath
//!
//! Identity constraints do not take expressions. XSD Part 1 Appendix I defines
//! a deliberately tiny subset so that a validator needs no XPath engine: an
//! optional `.//` prefix, a sequence of child steps, and — for a field only —
//! an attribute as the final step. No predicates, no functions, no axes beyond
//! `child` and `attribute`. That is the whole grammar, and it is why this
//! module is a few hundred lines rather than a dependency.
//!
//! # Matching without a tree
//!
//! The validator never holds a document, so a path is matched against the
//! *stack* of open elements rather than against nodes. A selector opens a
//! target when the stack below the constraint's scope element spells one of
//! its paths; the target's fields then fill in as the subtree passes, and the
//! tuple is settled when the target closes. `.//` is the only wildcard over
//! depth, which is what keeps that a single index comparison rather than a
//! search.

use crate::names::QName;

/// One step of a path: a name to match, or anything. The last step of a field
/// may name an attribute rather than an element.
#[derive(Clone, PartialEq, Eq, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum Step {
    /// One name, or `*` for any.
    Name(Option<QName>),
    /// `ns:*` — any name in one namespace.
    AnyIn(Option<crate::names::Namespace>),
}

/// One alternative of a selector or field.
#[derive(Clone, PartialEq, Eq, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct Path {
    /// `.//` — the steps may start at any descendant depth rather than
    /// directly below the context node.
    pub descendant_or_self: bool,
    pub steps: Vec<Step>,
    /// A field may end at an attribute; a selector may not.
    pub attribute: Option<Step>,
}

/// A parsed selector or field: alternatives, tried in turn.
#[derive(Clone, PartialEq, Eq, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct Paths(pub Vec<Path>);

/// What went wrong, for a diagnostic that quotes the offending text.
#[derive(Debug)]
pub(crate) struct PathError {
    pub reason: String,
}

fn err(reason: impl Into<String>) -> PathError {
    PathError {
        reason: reason.into(),
    }
}

/// How a path's names reach the schema's own tables.
///
/// One object rather than two closures because resolving a prefix reads the
/// interner and interning a local name writes it, and the borrow checker is
/// right to object to holding both at once.
pub(crate) trait PathNames {
    /// The namespace a prefix names in the schema document.
    ///
    /// An unprefixed name in one of these paths is in **no** namespace,
    /// whatever the default declaration says — the specification is explicit,
    /// and it trips people up often enough that XSD 1.1 added
    /// `xpathDefaultNamespace` to override it. So this is only ever asked
    /// about a prefix that was actually written.
    fn namespace(&mut self, prefix: &str) -> Option<crate::names::Namespace>;
    fn intern(&mut self, local: &str) -> crate::names::Symbol;
}

/// Parses a selector or field, resolving prefixes as the schema bound them.
pub(crate) fn parse(
    text: &str,
    is_field: bool,
    names: &mut dyn PathNames,
) -> Result<Paths, PathError> {
    let mut out = Vec::new();
    for alt in text.split('|') {
        out.push(parse_one(alt.trim(), is_field, names)?);
    }
    if out.is_empty() {
        return Err(err("empty path"));
    }
    Ok(Paths(out))
}

fn parse_one(text: &str, is_field: bool, names: &mut dyn PathNames) -> Result<Path, PathError> {
    if text.is_empty() {
        return Err(err("empty path"));
    }
    let (rest, descendant_or_self) = match text.strip_prefix(".//") {
        Some(r) => (r, true),
        None => (text, false),
    };
    if rest.is_empty() {
        return Err(err("`.//` needs a step after it"));
    }

    let mut steps = Vec::new();
    let mut attribute = None;
    let parts: Vec<&str> = rest.split('/').map(str::trim).collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if part.is_empty() {
            return Err(err("an empty step"));
        }
        // `.` is the context node, meaningful only as the whole path or as a
        // leading step.
        if *part == "." {
            continue;
        }
        let attr = part
            .strip_prefix('@')
            .or_else(|| part.strip_prefix("attribute::"));
        if let Some(name) = attr {
            if !is_field {
                return Err(err("a selector may not select an attribute"));
            }
            if !last {
                return Err(err("an attribute can only be the last step"));
            }
            attribute = Some(name_test(name, names)?);
            continue;
        }
        let body = part.strip_prefix("child::").unwrap_or(part);
        steps.push(name_test(body, names)?);
    }
    Ok(Path {
        descendant_or_self,
        steps,
        attribute,
    })
}

/// A name test: `*`, `ns:*`, or a QName.
fn name_test(text: &str, names: &mut dyn PathNames) -> Result<Step, PathError> {
    let text = text.trim();
    if text == "*" {
        return Ok(Step::Name(None));
    }
    let (prefix, local) = match text.split_once(':') {
        Some((p, l)) => (Some(p), l),
        None => (None, text),
    };
    if local == "*" {
        let ns = match prefix {
            Some(p) => match names.namespace(p) {
                Some(n) => Some(n),
                None => return Err(err(format!("undeclared prefix `{p}`"))),
            },
            None => None,
        };
        return Ok(Step::AnyIn(ns));
    }
    if !crate::values::is_ncname(local) {
        return Err(err(format!("`{text}` is not a name")));
    }
    let ns = match prefix {
        Some(p) => match names.namespace(p) {
            Some(n) => Some(n),
            None => return Err(err(format!("undeclared prefix `{p}`"))),
        },
        None => None,
    };
    Ok(Step::Name(Some(QName {
        ns,
        local: names.intern(local),
    })))
}

impl Step {
    pub(crate) fn matches(&self, name: QName) -> bool {
        match self {
            Step::Name(None) => true,
            Step::Name(Some(q)) => *q == name,
            Step::AnyIn(ns) => name.ns == *ns,
        }
    }
}

impl Path {
    /// Whether `names`, the element names below the context node, spell this
    /// path exactly.
    ///
    /// With `.//` the steps may begin at any depth, so this asks whether they
    /// match the *tail*; without it they must start immediately below.
    pub(crate) fn matches(&self, names: &[QName]) -> bool {
        if self.steps.len() > names.len() {
            return false;
        }
        let start = if self.descendant_or_self {
            names.len() - self.steps.len()
        } else if self.steps.len() == names.len() {
            0
        } else {
            return false;
        };
        self.steps
            .iter()
            .zip(&names[start..])
            .all(|(s, n)| s.matches(*n))
    }
}

impl Paths {
    /// Whether any alternative matches.
    pub(crate) fn matches(&self, names: &[QName]) -> bool {
        self.0.iter().any(|p| p.matches(names))
    }

    /// Whether any alternative selects the node `names` spells, rather than an
    /// attribute of it.
    pub(crate) fn selects(&self, names: &[QName]) -> bool {
        self.0
            .iter()
            .any(|p| p.attribute.is_none() && p.matches(names))
    }

    /// What the alternatives select among the attributes of the node `names`
    /// spells. A field ending in `@name` selects that attribute of the node
    /// its steps reached, and several of them may reach the same one.
    pub(crate) fn attributes(&self, names: &[QName]) -> Vec<&Step> {
        self.0
            .iter()
            .filter(|p| p.attribute.is_some() && p.matches(names))
            .filter_map(|p| p.attribute.as_ref())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Matching a document as it streams past
// ---------------------------------------------------------------------------

use crate::atomic::{Decimal, InstantKey};
use crate::model::IdcId;
use crate::values::{QNameValue, Value};
use std::collections::HashMap;
use std::collections::hash_map::Entry;

/// The fields of one node, as they were read.
pub(crate) type Fields = Vec<Option<crate::values::Value>>;

/// One key: the fields of a node that has them all, reduced to what equality
/// looks at.
///
/// Typed rather than text, because keys compare in the *value* space and text
/// cannot see that: `1.0` and `1.00` are one decimal, and `07:00:00Z` and
/// `12:00:00+05:00` are one instant written from two timezones.
///
/// Reduced, so that a table can hash it. Asking every key seen so far whether
/// it was this one made a document of forty thousand keys take four seconds.
pub(crate) type Key = Vec<KeyValue>;

/// The key `fields` spell, or `None` if one is absent.
pub(crate) fn key(fields: &Fields) -> Option<Key> {
    fields
        .iter()
        .map(|f| f.as_ref().map(KeyValue::of))
        .collect()
}

/// One component of a key. Two are equal exactly when the values are.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) enum KeyValue {
    /// The datatypes a string distinguishes, with which one it is: an
    /// `xs:anyURI` is no `xs:string`, whatever it spells.
    Text(Kind, String),
    Boolean(bool),
    /// `xs:decimal` and the integers under it, which share a value space.
    Number(Decimal),
    PrecisionDecimal(Option<&'static str>, Decimal),
    Float(u32),
    Double(u64),
    /// A duration too long to place on a calendar, as months and seconds.
    Unplaced(i64, i128),
    Duration(Box<[(i128, i128); 4]>),
    YearMonthDuration(i64),
    DayTimeDuration(i128),
    Instant(Kind, InstantKey),
    Binary(Kind, Vec<u8>),
    QName(QNameValue),
    List(Vec<KeyValue>),
}

/// Which variant of [`Value`] a component came from.
type Kind = std::mem::Discriminant<Value>;

impl KeyValue {
    pub(crate) fn of(value: &Value) -> Self {
        let kind = std::mem::discriminant(value);
        match value {
            Value::String(s) | Value::AnyUri(s) => Self::Text(kind, s.clone()),
            Value::Boolean(b) => Self::Boolean(*b),
            Value::Decimal(d) => Self::Number(*d),
            Value::Integer(n) => Self::Number(Decimal::from_integer(*n)),
            Value::PrecisionDecimal(p) => {
                let (special, number) = p.equality_key();
                Self::PrecisionDecimal(special, number)
            }
            Value::Float(v) => Self::Float(v.equality_key()),
            Value::Double(v) => Self::Double(v.equality_key()),
            Value::Duration(d) => match crate::values::duration_key(d) {
                Some(instants) => Self::Duration(Box::new(instants)),
                None => Self::Unplaced(d.total_months(), d.total_seconds()),
            },
            Value::YearMonthDuration(d) => Self::YearMonthDuration(d.total_months()),
            Value::DayTimeDuration(d) => Self::DayTimeDuration(d.total_seconds()),
            Value::DateTime(v) => Self::Instant(kind, v.instant_key()),
            Value::Time(v) => Self::Instant(kind, v.instant_key()),
            Value::Date(v) => Self::Instant(kind, v.instant_key()),
            Value::GYearMonth(v) => Self::Instant(kind, v.instant_key()),
            Value::GYear(v) => Self::Instant(kind, v.instant_key()),
            Value::GMonthDay(v) => Self::Instant(kind, v.instant_key()),
            Value::GDay(v) => Self::Instant(kind, v.instant_key()),
            Value::GMonth(v) => Self::Instant(kind, v.instant_key()),
            Value::HexBinary(b) | Value::Base64Binary(b) => Self::Binary(kind, b.clone()),
            Value::QName(q) => Self::QName(q.clone()),
            // A one-item list and the value it holds are the same key. That is
            // what lets a `keyref` whose field is a list refer to a key whose
            // field is atomic, which the specification allows and real schemas
            // rely on.
            Value::List(items) => match &items[..] {
                [one] => Self::of(one),
                _ => Self::List(items.iter().map(Self::of).collect()),
            },
        }
    }
}

/// A constraint in force over one element and everything under it.
pub(crate) struct Scope {
    pub constraint: IdcId,
    /// Path length at the element carrying the constraint; a descendant's
    /// path relative to it starts here.
    pub depth: usize,
    /// Tuples seen, for `key` and `unique`.
    pub keys: KeyTable,
    /// Tuples that must match some key, for `keyref`, each with the line it
    /// is on. The fields and not the key, which cannot be shown to anyone.
    pub refs: Vec<(Fields, u32)>,
}

/// The keys one constraint has at one element.
///
/// Hashed with the standard library's keyed hasher and not `fxhash`: the keys
/// are whatever the document says, and one written to collide would bring back
/// the scan this replaces.
#[derive(Default, Debug)]
pub(crate) struct KeyTable {
    /// Each key, and whether it still identifies a node. Two children that
    /// each pass one up leave it naming neither, and it is kept rather than
    /// removed, or a third child would put it back.
    keys: HashMap<Key, bool>,
    /// How many identify nothing.
    clashes: usize,
}

impl KeyTable {
    /// Adds a key selected at this element. `false` if it was already there.
    pub(crate) fn insert(&mut self, key: Key) -> bool {
        self.keys.insert(key, true).is_none()
    }

    /// Whether `key` identifies a node.
    pub(crate) fn resolves(&self, key: &Key) -> bool {
        self.keys.get(key) == Some(&true)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Takes in what another child of the same element passed up. A key they
    /// share identifies neither node.
    pub(crate) fn merge(&mut self, mut other: Self) {
        // The smaller into the larger, so a key is moved at most as many times
        // as its table can double. It comes to the same either way round.
        if other.keys.len() > self.keys.len() {
            std::mem::swap(self, &mut other);
        }
        for (key, identifies) in other.keys {
            match self.keys.entry(key) {
                Entry::Occupied(mut e) => {
                    if e.insert(false) {
                        self.clashes += 1;
                    }
                }
                Entry::Vacant(e) => {
                    e.insert(identifies);
                    self.clashes += usize::from(!identifies);
                }
            }
        }
    }

    /// The table of an element that selected `self` and whose children passed
    /// up `children`: its own keys win over any of theirs.
    pub(crate) fn over(mut self, mut children: Self) -> Self {
        // What the children left identifying nothing goes no further.
        if children.clashes > 0 {
            children.keys.retain(|_, identifies| *identifies);
            children.clashes = 0;
        }
        if children.keys.len() > self.keys.len() {
            std::mem::swap(&mut self, &mut children);
        }
        self.keys.extend(children.keys);
        self
    }
}

/// A key table on its way up from the element that built it.
///
/// A `keyref` is checked against the table its key has *at the `keyref`'s own
/// element*, and that table holds what descendants built as well as what the
/// key selected there. So a finished table is handed to the parent, one level
/// at a time — a level at a time because two children may each hold the same
/// key, and where they meet it stops identifying either node.
pub(crate) struct Inherited {
    pub constraint: IdcId,
    /// Path length at the element this table now belongs to.
    pub depth: usize,
    pub keys: KeyTable,
}

/// A node the selector matched, whose fields are still filling in.
pub(crate) struct Target {
    /// Which open scope selected it.
    pub scope: usize,
    /// Path length at the node itself.
    pub depth: usize,
    pub fields: Fields,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datatypes::Builtin;

    /// Whether two field values are the same key component, asked pairwise.
    /// What [`KeyValue`] has to agree with.
    fn value_eq(a: &Value, b: &Value) -> bool {
        use Value::List;
        match (a, b) {
            (List(x), List(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(p, q)| value_eq(p, q))
            }
            (List(x), y) if x.len() == 1 => value_eq(&x[0], y),
            (x, List(y)) if y.len() == 1 => value_eq(x, &y[0]),
            _ => match a.partial_cmp_value(b) {
                Some(o) => o == std::cmp::Ordering::Equal,
                None => a == b,
            },
        }
    }

    /// Every way of writing the values below, in every datatype that will
    /// have it, on its own and in lists.
    fn values() -> Vec<Value> {
        let numbers = "0 -0 0.0 1 1.0 1.00 +1 01 10 100 1e2 1e0 -1 0.1 .1 0.10 INF -INF \
                       170141183460469231731687303715884105727 16777216 16777217";
        let times = "2020-01-01T00:00:00 2020-01-01T00:00:00Z 2020-01-01T05:00:00+05:00 \
                     2019-12-31T24:00:00Z 2020-01-01T00:00:00.0Z 2020-01-01T00:00:00.5Z \
                     2020-01-01T00:00:00.50Z 2020-01-01T14:00:00 6044555555555-06-06T22:13:00 \
                     00:00:00 00:00:00Z 05:00:00+05:00 24:00:00 12:00:00.10 12:00:00.1 \
                     2020-01-01 2020-01-01Z 2020-01-01+05:00 2020-01-01+14:00 2019-12-31-10:00 \
                     2020 2020Z 2020+00:00 -0001 2020-01 2020-01Z --01-01 --01-01Z --01 --01Z \
                     ---01 ---01Z ---31+14:00 ---02-10:00 --02-29 --03-01";
        let durations = "P1Y P12M P365D P366D P1M P30D P31D P400Y P4800M P146097D P0D PT0S P0M \
                         PT24H P1D PT86400S PT1.5S PT1.50S -P1D -PT24H P1M1D P1DT1M \
                         PT424206887777785H P768614336404564650Y";
        let other = "a b true false 0A 0a AA== a:b";
        let mut out = Vec::new();
        for b in Builtin::all() {
            for lex in [numbers, times, durations, other]
                .iter()
                .flat_map(|s| s.split_whitespace())
            {
                out.extend(crate::values::parse(*b, lex).ok());
            }
        }
        // One of each spelling per variant is plenty for the lists.
        let step = (out.len() / 60).max(1);
        let some: Vec<Value> = out.iter().step_by(step).cloned().collect();
        out.push(Value::List(Vec::new()));
        for v in &some {
            out.push(Value::List(vec![v.clone()]));
            out.push(Value::List(vec![v.clone(), v.clone()]));
        }
        out
    }

    #[test]
    fn a_reduced_value_is_equal_exactly_when_the_value_is() {
        let values = values();
        let keys: Vec<KeyValue> = values.iter().map(KeyValue::of).collect();
        let (mut same, mut kinds) = (0, std::collections::HashSet::new());
        for (i, a) in values.iter().enumerate() {
            kinds.insert(std::mem::discriminant(a));
            for (j, b) in values.iter().enumerate() {
                assert_eq!(keys[i] == keys[j], value_eq(a, b), "{a:?} and {b:?}");
                same += usize::from(i < j && keys[i] == keys[j]);
            }
        }
        assert!(same > 1000, "only {same} pairs were equal");
        // Every datatype but QName, which needs bindings to parse.
        assert!(kinds.len() >= 21, "only {} kinds of value", kinds.len());
    }

    /// `NaN` compares equal to nothing, itself included, but it *is* itself,
    /// and a key goes by either.
    #[test]
    fn nan_is_the_same_key_as_nan() {
        for b in [Builtin::Float, Builtin::Double, Builtin::PrecisionDecimal] {
            let nan = || KeyValue::of(&crate::values::parse(b, "NaN").unwrap());
            assert_eq!(nan(), nan(), "{b}");
        }
    }

    fn table(keys: &[i128]) -> KeyTable {
        let mut t = KeyTable::default();
        for k in keys {
            assert!(t.insert(vec![KeyValue::of(&Value::Integer(*k))]));
        }
        t
    }

    fn resolved(t: &KeyTable) -> Vec<i128> {
        (0..10)
            .filter(|k| t.resolves(&vec![KeyValue::of(&Value::Integer(*k))]))
            .collect()
    }

    /// Whichever table is the larger, and however many children there are.
    #[test]
    fn a_key_two_tables_share_identifies_nothing() {
        for (a, b) in [(&[1, 2][..], &[2, 3, 4][..]), (&[2, 3, 4], &[1, 2])] {
            let mut t = table(a);
            t.merge(table(b));
            assert_eq!(resolved(&t), [1, 3, 4]);
            // A third child does not bring it back.
            t.merge(table(&[2, 5]));
            assert_eq!(resolved(&t), [1, 3, 4, 5]);
            // The element's own key does, as its own.
            assert_eq!(resolved(&table(&[2]).over(t)), [1, 2, 3, 4, 5]);
        }
    }

    /// A key that clashed goes no further up, so one of the same value from
    /// elsewhere is not affected by it.
    #[test]
    fn a_clash_is_not_passed_on() {
        let mut t = table(&[1, 2]);
        t.merge(table(&[2]));
        let mut up = KeyTable::default().over(t);
        up.merge(table(&[2]));
        assert_eq!(resolved(&up), [1, 2]);
    }
}

//! XSD regular expressions, translated to the `regex` crate.
//!
//! XSD patterns are **not** PCRE. The differences that matter:
//!
//! | XSD | Meaning | `regex` equivalent |
//! |---|---|---|
//! | whole pattern | implicitly anchored | `^(?:…)$` |
//! | `\i`, `\c` | XML name-start / name characters | explicit classes |
//! | `\p{IsBasicLatin}` | Unicode *block* | an explicit range |
//! | `[a-z-[aeiou]]` | class **subtraction** | difference computed here |
//! | `^`, `$` | ordinary characters, not anchors | escaped |
//! | `.` | every character but `\n` and `\r` | `[^\n\r]` |
//! | `\d`, `\w`, `\s` | XSD's own sets, not the crate's | spelled out |
//! | `&&`, `--`, `~~` in a class | ordinary characters | escaped |
//!
//! The translation is what [`translate`] returns. What is matched with is that
//! pattern rewritten over a smaller alphabet; see `alphabet`.
//!
//! There are no backreferences and no lookaround in XSD, so nothing is lost
//! by targeting `regex` — and its linear-time guarantee removes catastrophic
//! backtracking as a denial-of-service vector, which a hand-written engine
//! would have to solve separately.

use crate::load::Version;
use regex::Regex;
use std::fmt;

/// How deeply a pattern's groups and class subtractions may nest.
///
/// Translating one recurses, and a stack overflow is not an error anyone can
/// catch, so the depth is bounded before the engine sees the pattern. The
/// engine's own limit is the same number, and refuses a little sooner.
const MAX_NESTING: u32 = 250;

mod alphabet;
mod blocks;
use alphabet::Alphabet;
pub(crate) use blocks::UNICODE_VERSION;

/// Why an XSD pattern could not be compiled.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PatternError {
    pub pattern: String,
    pub reason: String,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid XSD pattern `{}`: {}", self.pattern, self.reason)
    }
}

impl std::error::Error for PatternError {}

/// One restriction step's patterns, compiled.
///
/// Alternatives within a step are ORed, which is done by compiling them into
/// a single alternation rather than testing each in turn.
#[derive(Clone, Debug)]
pub struct PatternStep {
    regex: Regex,
    /// What the regex reads the value in, when that is not plain text.
    alphabet: Option<Alphabet>,
    /// The pattern as translated, for showing.
    translated: String,
}

/// Why one restriction step's patterns could not be compiled, told apart by
/// whose limitation it is.
#[derive(Clone, Debug)]
pub(crate) enum StepError {
    /// Not an XSD regular expression at all, so the schema is in error.
    Invalid(PatternError),
    /// A valid XSD pattern that the `regex` crate will not compile — most
    /// often one past its size limit. The schema is fine; this crate cannot
    /// enforce the step.
    Unsupported(PatternError),
}

impl StepError {
    pub(crate) fn into_error(self) -> PatternError {
        match self {
            StepError::Invalid(e) | StepError::Unsupported(e) => e,
        }
    }
}

impl PatternStep {
    /// Compiles the alternatives declared at one restriction step, read as
    /// XSD 1.1 patterns.
    pub fn compile(alternatives: &[String]) -> Result<Self, PatternError> {
        Self::compile_noting(alternatives, Version::Xsd11)
            .map(|(step, _)| step)
            .map_err(StepError::into_error)
    }

    /// [`Self::compile`] for a given XSD version, saying why a step failed
    /// and which block names it used that this build does not recognise.
    ///
    /// In XSD 1.1 an unrecognised block is not a failure: §G.4.2.4 says the
    /// escape matches every character, and that a processor should warn. XSD
    /// 1.0 lists its blocks, so there a name outside the list is an error.
    pub(crate) fn compile_noting(
        alternatives: &[String],
        version: Version,
    ) -> Result<(Self, Vec<String>), StepError> {
        let mut branches = Vec::with_capacity(alternatives.len());
        let mut unknown_blocks = Vec::new();
        for a in alternatives {
            let (translated, unknown) = translate_noting(a, version)?;
            branches.push(format!("(?:{translated})"));
            unknown_blocks.extend(unknown);
        }
        // Implicitly anchored: an XSD pattern matches the *whole* value.
        let joined = format!("^(?:{})$", branches.join("|"));
        // Rewriting nests a little deeper than the original did, so a pattern
        // near the engine's limit may only compile as it stands.
        let compressed = alphabet::compress(&joined).and_then(|(pattern, alphabet)| {
            let regex = Regex::new(&pattern).ok()?;
            Some((regex, Some(alphabet)))
        });
        compressed
            .map_or_else(|| Regex::new(&joined).map(|r| (r, None)), Ok)
            .map(|(regex, alphabet)| {
                let step = PatternStep {
                    regex,
                    alphabet,
                    translated: joined,
                };
                (step, unknown_blocks)
            })
            .map_err(|e| {
                // The engine's own report quotes the translated expression,
                // which is not what the schema wrote; its last line is the
                // reason.
                let full = e.to_string();
                let reason = full
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or(&full)
                    .trim_start_matches("error: ")
                    .to_string();
                StepError::Unsupported(PatternError {
                    pattern: alternatives.join("|"),
                    reason,
                })
            })
    }

    pub fn is_match(&self, value: &str) -> bool {
        match &self.alphabet {
            Some(a) => self.regex.is_match(&a.encode(value)),
            None => self.regex.is_match(value),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.translated
    }
}

/// Every pattern step in force on a type.
///
/// A value must satisfy **every** step — patterns AND across restriction
/// steps, even though they OR within one.
#[derive(Clone, Debug, Default)]
pub struct Patterns(Vec<PatternStep>);

impl Patterns {
    /// Compiles a [`crate::datatypes::FacetSet`]'s `patterns` field.
    pub fn compile(steps: &[Vec<String>]) -> Result<Self, PatternError> {
        steps
            .iter()
            .map(|s| PatternStep::compile(s))
            .collect::<Result<Vec<_>, _>>()
            .map(Patterns)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the value satisfies every step.
    pub fn is_match(&self, value: &str) -> bool {
        self.0.iter().all(|s| s.is_match(value))
    }

    /// The first step the value fails, for diagnostics.
    pub fn first_failure(&self, value: &str) -> Option<&PatternStep> {
        self.0.iter().find(|s| !s.is_match(value))
    }
}

impl FromIterator<PatternStep> for Patterns {
    fn from_iter<T: IntoIterator<Item = PatternStep>>(iter: T) -> Self {
        Patterns(iter.into_iter().collect())
    }
}

/// Translates one XSD 1.1 pattern into `regex` syntax.
pub fn translate(pattern: &str) -> Result<String, PatternError> {
    translate_noting(pattern, Version::Xsd11)
        .map(|(translated, _)| translated)
        .map_err(StepError::into_error)
}

/// [`translate`] for a given XSD version, with the block names used that
/// this build does not know.
fn translate_noting(pattern: &str, version: Version) -> Result<(String, Vec<String>), StepError> {
    let mut t = Translator {
        version,
        chars: pattern.chars().collect(),
        pos: 0,
        out: String::with_capacity(pattern.len() + 8),
        source: pattern,
        unknown_blocks: Vec::new(),
        nesting: 0,
        too_deep: false,
    };
    if let Err(e) = t.regex() {
        return Err(if t.too_deep {
            StepError::Unsupported(e)
        } else {
            StepError::Invalid(e)
        });
    }
    if t.pos != t.chars.len() {
        return Err(StepError::Invalid(t.error("unbalanced `)`")));
    }
    Ok((t.out, t.unknown_blocks))
}

struct Translator<'a> {
    /// The two versions differ on a few points of syntax: where an unescaped
    /// `-` may stand in a class, and whether an unknown block is an error.
    version: Version,
    chars: Vec<char>,
    pos: usize,
    out: String,
    source: &'a str,
    /// `\p{IsX}` names that are not blocks this build knows, in order.
    unknown_blocks: Vec<String>,
    /// How many groups and subtractions are open here.
    nesting: u32,
    /// Whether translation stopped at [`MAX_NESTING`], which is this crate's
    /// limit and not a mistake in the pattern.
    too_deep: bool,
}

impl Translator<'_> {
    fn error(&self, reason: &str) -> PatternError {
        PatternError {
            pattern: self.source.to_string(),
            reason: format!("{reason} at offset {}", self.pos),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    /// Counts one more open group or subtraction; its closer takes it off.
    fn enter(&mut self) -> Result<(), PatternError> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            self.too_deep = true;
            return Err(self.error(&format!(
                "groups and class subtractions nest deeper than {MAX_NESTING} levels"
            )));
        }
        Ok(())
    }

    /// `regExp ::= branch ( '|' branch )*`
    fn regex(&mut self) -> Result<(), PatternError> {
        loop {
            self.branch()?;
            match self.peek() {
                Some('|') => {
                    self.pos += 1;
                    self.out.push('|');
                }
                _ => return Ok(()),
            }
        }
    }

    fn branch(&mut self) -> Result<(), PatternError> {
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            self.piece()?;
        }
        Ok(())
    }

    /// `piece ::= atom quantifier?`
    fn piece(&mut self) -> Result<(), PatternError> {
        self.atom()?;
        match self.peek() {
            Some(c @ ('?' | '*' | '+')) => {
                self.pos += 1;
                self.out.push(c);
            }
            Some('{') => self.quantity()?,
            _ => {}
        }
        Ok(())
    }

    /// `quantity ::= '{' n (',' m?)? '}'`
    fn quantity(&mut self) -> Result<(), PatternError> {
        self.pos += 1; // '{'
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c == '}' {
                break;
            }
            if !c.is_ascii_digit() && c != ',' {
                return Err(self.error("a quantifier takes digits and at most one comma"));
            }
            self.pos += 1;
        }
        if self.peek() != Some('}') {
            return Err(self.error("unterminated `{`"));
        }
        let body: String = self.chars[start..self.pos].iter().collect();
        self.pos += 1; // '}'
        if body.is_empty() || body.matches(',').count() > 1 || body.starts_with(',') {
            return Err(self.error("malformed quantifier"));
        }
        // `{3,1}` is not a quantifier at all. Left to the `regex` crate, it
        // came back as a pattern the crate could not enforce rather than one
        // the schema got wrong.
        // Compared as digit strings, since either may be past any integer.
        if let Some((min, max)) = body.split_once(',').filter(|(_, max)| !max.is_empty()) {
            let (min, max) = (min.trim_start_matches('0'), max.trim_start_matches('0'));
            if (min.len(), min) > (max.len(), max) {
                return Err(self.error("a quantifier's minimum exceeds its maximum"));
            }
        }
        self.out.push('{');
        self.out.push_str(&body);
        self.out.push('}');
        Ok(())
    }

    fn atom(&mut self) -> Result<(), PatternError> {
        let Some(c) = self.next() else {
            return Err(self.error("unexpected end of pattern"));
        };
        match c {
            '(' => {
                // Non-capturing: XSD has no backreferences, so groups exist
                // only for precedence.
                self.out.push_str("(?:");
                self.enter()?;
                self.regex()?;
                self.nesting -= 1;
                if self.next() != Some(')') {
                    return Err(self.error("unterminated `(`"));
                }
                self.out.push(')');
            }
            '[' => {
                let class = self.char_class()?;
                self.out.push_str(&class);
            }
            // Every character but the two line ends, where the `regex` crate's
            // `.` leaves out only `\n`.
            '.' => self.out.push_str("[^\\n\\r]"),
            '\\' => match self.escape()? {
                Atom::Char(c, _) => self.out.push_str(&literal(c)),
                Atom::Set(set) => self.out.push_str(&set),
            },
            // `^` and `$` are ordinary characters in XSD, which anchors the
            // whole pattern instead. Escaping them keeps that true.
            '^' | '$' => {
                self.out.push('\\');
                self.out.push(c);
            }
            ')' => return Err(self.error("unbalanced `)`")),
            // Not `NormalChar`s. Read as literals, as they used to be, the
            // PCRE a schema author reaches for without noticing changed
            // meaning instead of being refused: `.*?` required a literal `?`,
            // and `(?:a)` the text `?:a`.
            '?' | '*' | '+' | '{' => {
                return Err(self.error(&format!(
                    "`{c}` has nothing to repeat; XSD has no lazy or possessive quantifiers, \
                     no `(?…)` groups, and a quantifier may not follow another"
                )));
            }
            '}' | ']' => return Err(self.error(&format!("`{c}` must be escaped as `\\{c}`"))),
            other => {
                if regex_syntax::is_meta_character(other) {
                    self.out.push('\\');
                }
                self.out.push(other);
            }
        }
        Ok(())
    }

    /// A character class, whose `[` is already consumed, read to its `]`.
    ///
    /// `charGroup ::= (posCharGroup | negCharGroup) ('-' charClassExpr)?`
    ///
    /// Every part is emitted in a form that means the same to the `regex`
    /// crate wherever it lands, so the parts are only ever concatenated: a
    /// literal is escaped when the crate gives it a meaning (`&&`, `--` and
    /// `~~` are set operations there), and an escape that names a set is a
    /// bracketed class of its own, which a class may nest.
    fn char_class(&mut self) -> Result<String, PatternError> {
        let negated = self.peek() == Some('^');
        if negated {
            self.pos += 1;
        }
        let mut parts = String::new();
        let mut subtraction = None;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated `[`")),
                // `[]` and `[^]` are not regular expressions: a group has at
                // least one part.
                Some(']') if parts.is_empty() => {
                    return Err(self.error("an empty character class matches nothing"));
                }
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                // `-[` after at least one part is the subtraction operator.
                Some('-') if !parts.is_empty() && self.chars.get(self.pos + 1) == Some(&'[') => {
                    self.pos += 2;
                    self.enter()?;
                    subtraction = Some(self.char_class()?);
                    self.nesting -= 1;
                    if self.peek() != Some(']') {
                        return Err(self.error("a subtraction must close its outer `[`"));
                    }
                    self.pos += 1;
                    break;
                }
                Some('[') => {
                    return Err(self.error(
                        "`[` inside a class is either escaped or opens a subtraction after `-`",
                    ));
                }
                Some(_) => {
                    let first = parts.is_empty();
                    self.char_group_part(&mut parts, first)?;
                }
            }
        }

        let group = format!("[{}{parts}]", if negated { "^" } else { "" });
        // `G-[C]` is what is in G and not in C. Nesting both whole keeps each
        // negation on its own set: `[^a-z-[aeiou]]` is "not a-z, and not a
        // vowel", where writing it `[^a-z&&[^aeiou]]` negated the
        // intersection and let the vowels back in.
        Ok(match subtraction {
            Some(sub) => format!("[{group}&&[^{sub}]]"),
            None => group,
        })
    }

    /// One `charGroupPart`: a single character, a range, or a class escape.
    ///
    /// A hyphen after a single character follows XSD 1.1 §G.4.1: before `[`
    /// it is the subtraction operator and is left for the caller; before `]`
    /// or `-[` it is a character of its own; otherwise it makes a range, whose
    /// far end must be a single character that is not an unescaped hyphen.
    ///
    /// XSD 1.0 is stricter about a hyphen standing for itself: it may only
    /// open or close the group, so `[a-k-z]` is valid in 1.1 and not in 1.0.
    fn char_group_part(&mut self, out: &mut String, first: bool) -> Result<(), PatternError> {
        let (start, start_escaped) = match self.class_atom()? {
            Atom::Char(c, escaped) => (c, escaped),
            // A class escape is never an endpoint, so a hyphen after one is
            // the next part's business.
            Atom::Set(set) => {
                out.push_str(&set);
                return Ok(());
            }
        };
        let bare_hyphen = start == '-' && !start_escaped;
        if self.peek() != Some('-') {
            if bare_hyphen && !first && self.peek() != Some(']') {
                self.hyphen_in_the_middle()?;
            }
            out.push_str(&literal(start));
            return Ok(());
        }
        match (self.chars.get(self.pos + 1), self.chars.get(self.pos + 2)) {
            (Some('['), _) => {
                out.push_str(&literal(start));
                return Ok(());
            }
            (Some(']'), _) | (Some('-'), Some('[')) => {
                if bare_hyphen && !first {
                    self.hyphen_in_the_middle()?;
                }
                self.pos += 1;
                out.push_str(&literal(start));
                out.push_str(&literal('-'));
                return Ok(());
            }
            _ => {}
        }
        if bare_hyphen {
            return Err(self.error("a range may not start at an unescaped `-`"));
        }
        self.pos += 1; // '-'
        let end = match self.class_atom()? {
            Atom::Char('-', false) => {
                return Err(self.error("a range may not end at an unescaped `-`"));
            }
            Atom::Char(c, _) => c,
            Atom::Set(_) => {
                return Err(self.error("a range ends at a character, not a class escape"));
            }
        };
        if end < start {
            return Err(self.error(&format!(
                "the range `{}-{}` ends before it starts",
                start.escape_debug(),
                end.escape_debug()
            )));
        }
        out.push_str(&literal(start));
        out.push('-');
        out.push_str(&literal(end));
        Ok(())
    }

    /// XSD 1.0 §F.1.1: "The - character is a valid character range only at
    /// the beginning or end of a positive character group."
    fn hyphen_in_the_middle(&self) -> Result<(), PatternError> {
        if self.version == Version::Xsd10 {
            return Err(
                self.error("in XSD 1.0 an unescaped `-` may only open or close a character group")
            );
        }
        Ok(())
    }

    /// One character inside a class, or an escape standing for several.
    fn class_atom(&mut self) -> Result<Atom, PatternError> {
        match self.next() {
            None => Err(self.error("unterminated `[`")),
            Some('\\') => self.escape(),
            Some(c @ ('[' | ']')) => Err(self.error(&format!("`{c}` must be escaped here"))),
            Some(c) => Ok(Atom::Char(c, false)),
        }
    }

    /// What follows a `\`, inside a class or out of one: the same escapes
    /// mean the same thing in both places.
    fn escape(&mut self) -> Result<Atom, PatternError> {
        let Some(c) = self.next() else {
            return Err(self.error("pattern ends with `\\`"));
        };
        Ok(match c {
            'n' => Atom::Char('\n', true),
            'r' => Atom::Char('\r', true),
            't' => Atom::Char('\t', true),
            '\\' | '|' | '.' | '-' | '^' | '?' | '*' | '+' | '{' | '}' | '(' | ')' | '[' | ']' => {
                Atom::Char(c, true)
            }
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'i' | 'I' | 'c' | 'C' => {
                Atom::Set(multi_char_escape(c))
            }
            'p' | 'P' => Atom::Set(self.unicode_property(c == 'P')?),
            other => return Err(self.error(&format!("unknown escape `\\{other}`"))),
        })
    }

    /// `\p{...}` — either a Unicode general category, which `regex` shares,
    /// or an XSD Unicode *block* (`IsBasicLatin`), which it does not.
    fn unicode_property(&mut self, negated: bool) -> Result<String, PatternError> {
        if self.next() != Some('{') {
            return Err(self.error("`\\p` must be followed by `{`"));
        }
        let start = self.pos;
        while self.peek().is_some_and(|c| c != '}') {
            self.pos += 1;
        }
        if self.peek() != Some('}') {
            return Err(self.error("unterminated `\\p{`"));
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        self.pos += 1;

        if let Some(block) = name.strip_prefix("Is") {
            // `IsBlock ::= 'Is' [a-zA-Z0-9#x2D]+`. Anything else is not a
            // block escape, and so not a regular expression.
            if block.is_empty() || !block.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(self.error(&format!("`Is{block}` is not a block name")));
            }
            return self.block_class(block, negated);
        }
        // The categories are a fixed grammar, not whatever the `regex` crate
        // happens to accept: `\p{Greek}` is a script there and nothing here,
        // and `\p{Cs}` is excluded because no XML character is a surrogate.
        if !is_xsd_category(&name) {
            return Err(self.error(&format!(
                "`{name}` is neither a Unicode category nor an `Is` block name"
            )));
        }
        Ok(format!("\\{}{{{}}}", if negated { 'P' } else { 'p' }, name))
    }

    /// `\p{IsX}` or `\P{IsX}`, as a bracketed class that reads the same on its
    /// own and nested inside another class.
    ///
    /// Two sets need spelling out, since the `regex` crate has no syntax for
    /// either: every character, and none.
    fn block_class(&mut self, name: &str, negated: bool) -> Result<String, PatternError> {
        const EVERY: &str = "[\\u{0}-\\u{10FFFF}]";
        const NONE: &str = "[^\\u{0}-\\u{10FFFF}]";
        let Ok(at) = blocks::BLOCKS.binary_search_by(|(n, _)| (*n).cmp(name)) else {
            // XSD 1.0 names its blocks, and a name it does not name is not a
            // block escape.
            if self.version == Version::Xsd10 {
                return Err(self.error(&format!("`Is{name}` is not a Unicode block")));
            }
            // XSD 1.1 §G.4.2.4: an unrecognised block name is not an error by
            // default. `\p{IsX}` and `\P{IsX}` both denote every character, so
            // the constraint goes unenforced, and the processor should warn.
            self.unknown_blocks.push(name.to_string());
            return Ok(EVERY.to_string());
        };
        let ranges: String = scalar_ranges(blocks::BLOCKS[at].1)
            .map(|(lo, hi)| format!("\\u{{{lo:X}}}-\\u{{{hi:X}}}"))
            .collect();
        // The surrogate blocks hold no character a document can contain, so
        // the block is empty and its complement is everything.
        Ok(match (ranges.is_empty(), negated) {
            (true, false) => NONE.to_string(),
            (true, true) => EVERY.to_string(),
            (false, false) => format!("[{ranges}]"),
            (false, true) => format!("[^{ranges}]"),
        })
    }
}

/// A block's ranges with the surrogates cut out, which the `regex` crate
/// refuses to name because they are not Unicode scalar values.
fn scalar_ranges(ranges: &[(u32, u32)]) -> impl Iterator<Item = (u32, u32)> + '_ {
    ranges.iter().flat_map(|&(lo, hi)| {
        [(lo, hi.min(0xD7FF)), (lo.max(0xE000), hi)]
            .into_iter()
            .filter(|(a, b)| a <= b)
    })
}

/// `IsCategory` in XSD: a general category or one of its groups. `Cs` is
/// absent on purpose.
fn is_xsd_category(name: &str) -> bool {
    let mut chars = name.chars();
    let (Some(group), rest) = (chars.next(), chars.as_str()) else {
        return false;
    };
    let members = match group {
        'L' => "ultmo",
        'M' => "nce",
        'N' => "dlo",
        'P' => "cdseifo",
        'Z' => "slp",
        'S' => "mcko",
        'C' => "cfon",
        _ => return false,
    };
    rest.is_empty() || (rest.len() == 1 && members.contains(rest))
}

/// A character, or an escape that stands for a set of them.
enum Atom {
    /// The character, and whether it was written as an escape — which is
    /// what lets `\-` end a range where `-` may not.
    Char(char, bool),
    /// A set, as a bracketed class or a `\p{…}`: either reads the same on its
    /// own and nested in another class.
    Set(String),
}

/// The multi-character escapes, as XSD 1.1 §G.4.2.5 defines them.
///
/// `\d` is every decimal digit, not just ASCII ones, and `\w` is everything
/// but punctuation, separators and "other": symbols are in and `_` is out.
/// The `regex` crate's own `\d` and `\w` are both different sets.
fn multi_char_escape(c: char) -> String {
    match c {
        'd' => "\\p{Nd}".into(),
        'D' => "\\P{Nd}".into(),
        'w' => "[^\\p{P}\\p{Z}\\p{C}]".into(),
        'W' => "[\\p{P}\\p{Z}\\p{C}]".into(),
        // XSD's \s is exactly these four, not Unicode whitespace.
        's' => "[ \\t\\n\\r]".into(),
        'S' => "[^ \\t\\n\\r]".into(),
        // XML name characters, which have no PCRE equivalent at all.
        'i' => format!("[{NAME_START}]"),
        'I' => format!("[^{NAME_START}]"),
        'c' => format!("[{NAME_CHAR}]"),
        'C' => format!("[^{NAME_CHAR}]"),
        _ => unreachable!("not a multi-character escape: {c}"),
    }
}

/// One character, written so the `regex` crate reads it as itself inside a
/// class or out of one.
fn literal(c: char) -> String {
    if regex_syntax::is_meta_character(c) {
        format!("\\{c}")
    } else if c.is_control() {
        format!("\\u{{{:X}}}", c as u32)
    } else {
        c.to_string()
    }
}

/// XML `NameStartChar`, as character-class contents.
const NAME_START: &str = ":A-Z_a-z\\u{C0}-\\u{D6}\\u{D8}-\\u{F6}\\u{F8}-\\u{2FF}\
\\u{370}-\\u{37D}\\u{37F}-\\u{1FFF}\\u{200C}-\\u{200D}\\u{2070}-\\u{218F}\
\\u{2C00}-\\u{2FEF}\\u{3001}-\\u{D7FF}\\u{F900}-\\u{FDCF}\\u{FDF0}-\\u{FFFD}\
\\u{10000}-\\u{EFFFF}";

/// XML `NameChar`, as character-class contents.
const NAME_CHAR: &str = ":A-Z_a-z\\u{C0}-\\u{D6}\\u{D8}-\\u{F6}\\u{F8}-\\u{2FF}\
\\u{370}-\\u{37D}\\u{37F}-\\u{1FFF}\\u{200C}-\\u{200D}\\u{2070}-\\u{218F}\
\\u{2C00}-\\u{2FEF}\\u{3001}-\\u{D7FF}\\u{F900}-\\u{FDCF}\\u{FDF0}-\\u{FFFD}\
\\u{10000}-\\u{EFFFF}\\-.0-9\\u{B7}\\u{300}-\\u{36F}\\u{203F}-\\u{2040}";

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, value: &str) -> bool {
        PatternStep::compile(&[pattern.to_string()])
            .unwrap_or_else(|e| panic!("{e}"))
            .is_match(value)
    }

    /// An XSD pattern matches the whole value, always.
    #[test]
    fn patterns_are_implicitly_anchored() {
        assert!(matches("[a-z]+", "abc"));
        assert!(!matches("[a-z]+", "abc1"), "a partial match is not a match");
        assert!(!matches("b", "abc"));
    }

    /// `^` and `$` are ordinary characters in XSD, not anchors — but they are
    /// not symmetrical. `SingleCharEsc` admits `\^` and does **not** admit
    /// `\$`, so escaping a dollar is an invalid pattern rather than a
    /// redundant one.
    #[test]
    fn caret_and_dollar_are_literals() {
        assert!(matches("\\^a", "^a"));
        assert!(matches("^a", "^a"), "an unescaped ^ is still a literal");
        assert!(!matches("^a", "a"));

        assert!(matches("a$", "a$"), "an unescaped $ is a literal");
        assert!(!matches("a$", "a"));
        assert!(
            PatternStep::compile(&["a\\$".into()]).is_err(),
            "`\\$` is not one of XSD's SingleCharEsc characters"
        );
    }

    #[test]
    fn alternatives_within_a_step_are_ored() {
        let step = PatternStep::compile(&["[A-Z]+".into(), "[0-9]+".into()]).unwrap();
        assert!(step.is_match("ABC"));
        assert!(step.is_match("123"));
        assert!(!step.is_match("A1"));
    }

    /// Patterns AND across restriction steps even though they OR within one.
    #[test]
    fn steps_are_anded() {
        let p = Patterns::compile(&[
            vec!["[A-Za-z]+".into(), "[0-9]+".into()],
            vec![".{3}".into()],
        ])
        .unwrap();
        assert!(p.is_match("abc"), "letters and exactly three characters");
        assert!(p.is_match("123"));
        assert!(!p.is_match("ab"), "fails the second step");
        assert!(!p.is_match("ab1"), "fails the first");
    }

    /// The headline difference from PCRE.
    #[test]
    fn character_class_subtraction() {
        assert!(matches("[a-z-[aeiou]]+", "bcdfg"));
        assert!(!matches("[a-z-[aeiou]]+", "abc"));
        assert!(matches("[a-z-[aeiou]]", "z"));
    }

    #[test]
    fn xml_name_escapes() {
        assert!(matches("\\i\\c*", "well_1"));
        assert!(matches("\\i\\c*", "ns:well"));
        assert!(
            !matches("\\i\\c*", "1well"),
            "a name cannot start with a digit"
        );
        assert!(matches("\\c+", "1well"), "\\c admits digits");
        assert!(!matches("\\i", "-"));
    }

    #[test]
    fn unicode_blocks_become_ranges() {
        assert!(matches("\\p{IsBasicLatin}+", "hello"));
        assert!(!matches("\\p{IsBasicLatin}+", "héllo"));
        assert!(matches("\\p{IsGreek}+", "αβγ"));
        assert!(matches("\\P{IsBasicLatin}+", "αβγ"));
    }

    #[test]
    fn unicode_categories_pass_through() {
        assert!(matches("\\p{Lu}+", "ABC"));
        assert!(!matches("\\p{Lu}+", "abc"));
        assert!(matches("\\p{Nd}+", "123"));
    }

    /// XSD's `\s` is exactly space, tab, newline and carriage return — not
    /// Unicode whitespace.
    #[test]
    fn whitespace_escape_is_the_xsd_set() {
        assert!(matches("\\s+", " \t\n\r"));
        assert!(!matches("\\s", "\u{A0}"), "no-break space is not XSD \\s");
        assert!(matches("\\S+", "abc"));
    }

    #[test]
    fn quantifiers_and_groups() {
        assert!(matches("(ab)+", "ababab"));
        assert!(matches("a{2,3}", "aa"));
        assert!(matches("a{2,3}", "aaa"));
        assert!(!matches("a{2,3}", "a"));
        assert!(!matches("a{2,3}", "aaaa"));
        assert!(matches("a{3}", "aaa"));
        assert!(matches("(a|b)c", "bc"));
    }

    #[test]
    fn metacharacters_are_escaped_not_interpreted() {
        // A literal `#` and `%` must survive translation untouched.
        assert!(matches("[0-9]{4}#[0-9]{2}", "2024#12"));
        assert!(matches("a\\.b", "a.b"));
        assert!(!matches("a\\.b", "axb"));
    }

    #[test]
    fn real_world_patterns() {
        // A UUID, as many schemas spell it.
        let uuid = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";
        assert!(matches(uuid, "123e4567-e89b-12d3-a456-426614174000"));
        assert!(!matches(uuid, "123e4567-e89b-12d3-a456"));

        // An ISO currency code.
        assert!(matches("[A-Z]{3}", "EUR"));
        // A WITSML-style unit symbol.
        assert!(matches("[^\\s]+", "kg/m3"));
    }

    #[test]
    fn malformed_patterns_are_reported_not_panicked() {
        for bad in [
            "[a-z",
            "(abc",
            "abc)",
            "a{",
            "a{1,2,3}",
            "\\q",
            "[]",
            "\\p{Nope}",
            "\\",
        ] {
            let e = PatternStep::compile(&[bad.to_string()]);
            assert!(e.is_err(), "`{bad}` should not compile");
        }
    }

    /// XSD 1.1 §G.4.2.4: a name that fits `IsBlock` but names no block this
    /// processor knows is not an error. `\p{IsX}` and `\P{IsX}` both denote
    /// every character, and the name is handed back so a warning can say so.
    #[test]
    fn an_unknown_block_matches_every_character_and_is_named() {
        for escape in ["\\p{IsKlingon}", "\\P{IsKlingon}", "[\\p{IsKlingon}]"] {
            let (step, unknown) =
                PatternStep::compile_noting(&[format!("{escape}+")], Version::Xsd11)
                    .unwrap_or_else(|e| panic!("{escape}: {:?}", e));
            assert_eq!(unknown, vec!["Klingon".to_string()], "{escape}");
            for value in ["a", "é", "日本", "\n\r"] {
                assert!(step.is_match(value), "{escape} on {value:?}");
            }
        }
    }

    /// Every block Unicode defines, not the few that used to be listed — a
    /// name outside the old table failed to translate, and the whole pattern
    /// was then dropped without a word.
    #[test]
    fn every_unicode_block_is_recognised() {
        assert!(matches("\\p{IsCJKCompatibility}", "\u{3300}"));
        assert!(!matches("\\p{IsCJKCompatibility}", "a"));
        assert!(matches("\\p{IsLatin-1Supplement}+", "éü"));
        assert!(matches(
            "\\p{IsMathematicalAlphanumericSymbols}",
            "\u{1D400}"
        ));
        // Hyphens and case are part of the name; nothing is normalised.
        let (_, unknown) =
            PatternStep::compile_noting(&["\\p{Islatin-1supplement}".into()], Version::Xsd11)
                .expect("an unknown name still compiles");
        assert_eq!(unknown, vec!["latin-1supplement".to_string()]);
        assert_eq!(blocks::UNICODE_VERSION, "16.0.0");
        assert!(
            blocks::BLOCKS.windows(2).all(|w| w[0].0 < w[1].0),
            "the table must be sorted and unique for its binary search"
        );
    }

    /// XSD 1.1 asks for the Unicode 3.1 names that XSD 1.0 schemas use and
    /// later versions of Unicode renamed.
    #[test]
    fn the_superseded_unicode_3_1_names_still_work() {
        assert!(matches("\\p{IsGreek}+", "αβγ"));
        assert!(matches("\\p{IsCombiningMarksforSymbols}", "\u{20D0}"));
        for c in ["\u{E000}", "\u{F0000}", "\u{10FFFD}"] {
            assert!(matches("\\p{IsPrivateUse}", c), "{c:?}");
        }
    }

    /// No XML character is a surrogate, so the surrogate blocks are empty —
    /// and the `regex` crate refuses to name those code points at all.
    #[test]
    fn a_surrogate_block_is_empty() {
        assert!(!matches("\\p{IsHighSurrogates}", "a"));
        assert!(matches("\\P{IsHighSurrogates}", "a"));
        assert!(matches("[a\\p{IsLowSurrogates}]", "a"));
    }

    /// A block inside a class is a class of its own. Its contents used to be
    /// spliced in, which made `\P{IsX}` a literal `^` beside the block.
    #[test]
    fn a_negated_block_inside_a_class() {
        assert!(matches("[a\\P{IsBasicLatin}]", "a"));
        assert!(matches("[a\\P{IsBasicLatin}]", "é"));
        assert!(!matches("[a\\P{IsBasicLatin}]", "b"));
        assert!(!matches("[a\\P{IsBasicLatin}]", "^"));
        assert!(matches("[\\p{IsBasicLatin}-[a-z]]", "Q"));
        assert!(!matches("[\\p{IsBasicLatin}-[a-z]]", "q"));
    }

    /// The categories are XSD's grammar, not whatever the `regex` crate
    /// accepts: it knows scripts and binary properties that XSD does not, and
    /// XSD leaves out `Cs`.
    #[test]
    fn only_xsd_categories_are_categories() {
        for ok in ["L", "Lu", "Nd", "P", "Pi", "Zs", "So", "C", "Cn"] {
            assert!(
                PatternStep::compile(&[format!("\\p{{{ok}}}")]).is_ok(),
                "\\p{{{ok}}}"
            );
        }
        for bad in [
            "Greek",
            "Alphabetic",
            "Cs",
            "Lx",
            "Lul",
            "",
            "Is",
            "Is Greek",
        ] {
            let e = PatternStep::compile_noting(&[format!("\\p{{{bad}}}")], Version::Xsd11);
            assert!(
                matches!(e, Err(StepError::Invalid(_))),
                "\\p{{{bad}}} must be an invalid pattern, got {e:?}"
            );
        }
    }

    /// Whether the pattern is not an XSD regular expression at all, as
    /// opposed to one the engine refused.
    fn invalid(pattern: &str) -> bool {
        matches!(
            PatternStep::compile_noting(&[pattern.to_string()], Version::Xsd11),
            Err(StepError::Invalid(_))
        )
    }

    /// `.` is every character but `\n` and `\r`, where the `regex` crate's
    /// leaves out only `\n`.
    #[test]
    fn the_wildcard_excludes_both_line_ends() {
        assert!(matches(".", "a"));
        assert!(matches(".", "\u{10000}"));
        assert!(!matches(".", "\n"));
        assert!(!matches(".", "\r"));
    }

    /// `\d` is `\p{Nd}`, every decimal digit, and `\w` is everything but
    /// punctuation, separators and "other": symbols are in, `_` is out.
    #[test]
    fn digits_and_word_characters_are_the_xsd_sets() {
        assert!(matches("\\d", "\u{663}"), "ARABIC-INDIC DIGIT THREE");
        assert!(!matches("\\D", "\u{663}"));
        assert!(
            !matches("\\d", "\u{2163}"),
            "ROMAN NUMERAL FOUR is Nl, not Nd"
        );

        for c in ["a", "Z", "5", "+", "$", "\u{A9}", "\u{2163}", "\u{300}"] {
            assert!(matches("\\w", c), "{c:?} is a word character");
            assert!(!matches("\\W", c), "{c:?} is a word character");
        }
        for c in ["_", "-", ".", " ", "\u{A0}", "\t", "\u{AD}"] {
            assert!(!matches("\\w", c), "{c:?} is not a word character");
            assert!(matches("\\W", c), "{c:?} is not a word character");
        }
    }

    /// A negated escape inside a positive class adds its complement. Spliced
    /// in as `^0-9`, the `^` was a literal and `0-9` was added instead.
    #[test]
    fn a_negated_escape_inside_a_class_adds_its_complement() {
        for (pattern, inside, outside) in [
            ("[a\\D]", "x", "5"),
            ("[a\\S]", "x", " "),
            ("[a\\I]", "1", "b"),
            ("[a\\C]", " ", "b"),
            ("[a\\W]", "_", "b"),
            ("[a\\P{L}]", "1", "b"),
        ] {
            assert!(
                matches(pattern, inside),
                "{pattern} should match {inside:?}"
            );
            assert!(matches(pattern, "a"), "{pattern} should match `a`");
            assert!(
                !matches(pattern, outside),
                "{pattern} should not match {outside:?}"
            );
        }
    }

    /// `&&`, `--` and `~~` are set operations inside a `regex` class and
    /// ordinary characters inside an XSD one.
    #[test]
    fn set_operators_of_the_engine_are_literals() {
        assert!(matches("[a&&b]", "&"));
        assert!(matches("[a&&b]", "a"));
        assert!(matches("[a~~b]", "~"));
        assert!(matches("[&]+", "&&"));
        assert!(matches("a&&b", "a&&b"));
    }

    /// `G-[C]` is what is in G and not in C, whichever of them is negated.
    #[test]
    fn a_subtraction_keeps_each_negation_on_its_own_set() {
        // Not a-z, and not a vowel. Negating the intersection instead let the
        // vowels back in.
        assert!(!matches("[^a-z-[aeiou]]", "a"));
        assert!(!matches("[^a-z-[aeiou]]", "b"));
        assert!(matches("[^a-z-[aeiou]]", "1"));
        // a-z, less everything that is not a vowel: the vowels.
        assert!(matches("[a-z-[^aeiou]]", "a"));
        assert!(!matches("[a-z-[^aeiou]]", "b"));
        // Nested: a-z, less the vowels other than `e`.
        assert!(matches("[a-z-[aeiou-[e]]]", "e"));
        assert!(!matches("[a-z-[aeiou-[e]]]", "a"));
        assert!(matches("[a-z-[aeiou-[e]]]", "b"));
        // A block, less a range.
        assert!(!matches("[\\p{IsBasicLatin}-[a-z]]", "a"));
        assert!(matches("[\\p{IsBasicLatin}-[a-z]]", "A"));
    }

    /// XSD 1.1 §G.4.1: after a character, `-` is a range unless `[`, `]` or
    /// `-[` follows it, and neither end of a range is an unescaped `-`.
    #[test]
    fn hyphens_follow_the_character_group_rules() {
        // A character of its own before `]`, first, after a range, or after
        // a class escape.
        assert!(matches("[a-]", "-"));
        assert!(matches("[-a]", "-"));
        assert!(matches("[--]", "-"));
        assert!(matches("[a-d-z]", "-"));
        assert!(matches("[a-d-z]", "z"));
        assert!(!matches("[a-d-z]", "e"));
        assert!(matches("[\\d-z]", "-"));
        // Before `-[`, a character, and then the subtraction.
        assert!(matches("[a--[b]]", "-"));
        assert!(!matches("[a--[b]]", "b"));
        // An escaped hyphen may end a range, or start one.
        assert!(matches("[\\--z]", "a"));
        assert!(matches("[!-\\-]", ","));

        // The W3C suite's simple041 and simple042, among others.
        for bad in ["[--z]", "[!--]", "[+--]", "[a-\\d]"] {
            assert!(invalid(bad), "`{bad}` is not a regular expression");
        }
        assert!(matches("[\\d-]", "-"), "a class escape then `-` before `]`");
    }

    /// Mistakes in the pattern are the schema's, not the engine's limits: a
    /// range that runs backwards, a bare `[` in a class, and a quantifier
    /// whose bounds cross all came back as patterns this crate "could not
    /// enforce".
    #[test]
    fn malformed_ranges_and_quantifiers_are_invalid() {
        for bad in [
            "[z-a]", "[a[b]", "[]", "[^]", "a{3,1}", "a{5,0}", "a{,3}", "a{010,9}", "a{1,2,3}",
        ] {
            assert!(invalid(bad), "`{bad}` is not a regular expression");
        }
        assert!(matches("a{0,0}", ""));
        assert!(matches("a{2,}", "aaaa"));
        assert!(matches("a{09,10}", "aaaaaaaaa"));
        assert!(matches("[^^a]", "b"));
        assert!(!matches("[^^a]", "^"));
        assert!(matches("[a^]", "^"));
        assert!(matches("[\\n-\\r]", "\u{B}"));
    }

    /// Whether the pattern compiles when read as the given XSD version.
    fn compiles_as(version: Version, pattern: &str) -> bool {
        PatternStep::compile_noting(&[pattern.to_string()], version).is_ok()
    }

    /// PCRE constructs are not XSD, and are refused rather than read as
    /// literals. `ab*?bc` used to require a `?` between the `b`s, and
    /// `(?:a)` the text `?:a`, so a schema written with them compiled and
    /// then rejected the values its author meant to allow.
    #[test]
    fn pcre_constructs_are_not_patterns() {
        for bad in [
            "*a",
            "+a",
            "?a",
            "{2}a",
            "a**",
            "a+*",
            "ab*?bc",
            "ab+?c",
            "ab??c",
            "a{1,3}?b",
            "[ab]{0,16}*",
            "(*)b",
            "(?:a)b",
            "(?i)a",
            "(?=a)a",
            "(?!a)b",
            "(?#note)a",
            "a]",
            "a}",
            "a|*b",
        ] {
            assert!(invalid(bad), "`{bad}` is not a regular expression");
        }
        // What XSD does write.
        assert!(matches("a\\*\\?", "a*?"));
        assert!(matches("a{2}b?", "aa"));
        assert!(matches("\\{\\}\\]", "{}]"));
    }

    /// XSD 1.0 lets an unescaped `-` only open or close a group, and names
    /// its blocks; XSD 1.1 allows the hyphen elsewhere and matches every
    /// character for a block it does not know. Both from the W3C suite's
    /// `reF20`, `reG26`, `reH19` and `reK88`, whose expectations differ by
    /// version.
    #[test]
    fn the_versions_differ_on_hyphens_and_unknown_blocks() {
        use Version::{Xsd10, Xsd11};
        for pattern in [
            "[^a-d-b-c]",
            "[a-c-1-4x-z-7-9]*",
            "[a-a-x-x]+",
            "[a-k-z]",
            "\\p{IsaA0-a9}",
        ] {
            assert!(
                !compiles_as(Xsd10, pattern),
                "`{pattern}` is not an XSD 1.0 pattern"
            );
            assert!(
                compiles_as(Xsd11, pattern),
                "`{pattern}` is an XSD 1.1 pattern"
            );
        }
        // Where both allow a bare hyphen: first, last, before a subtraction,
        // and after the `^` that negates the group.
        for pattern in [
            "[-a]",
            "[a-]",
            "[--]",
            "[a--[b]]",
            "[^-a]",
            "[a\\-z]",
            "\\p{IsBasicLatin}",
        ] {
            assert!(
                compiles_as(Xsd10, pattern),
                "`{pattern}` is an XSD 1.0 pattern"
            );
            assert!(
                compiles_as(Xsd11, pattern),
                "`{pattern}` is an XSD 1.1 pattern"
            );
        }
    }

    /// A valid pattern the engine refuses is told apart from an invalid one:
    /// the first is this crate's limit, the second the schema's mistake.
    #[test]
    fn the_engine_refusing_a_pattern_is_not_the_pattern_being_invalid() {
        let e = PatternStep::compile_noting(&["(a{1000}){1000}".into()], Version::Xsd11);
        let Err(StepError::Unsupported(e)) = e else {
            panic!("expected the engine to refuse it, got {e:?}");
        };
        assert!(e.reason.contains("size limit"), "{}", e.reason);
        assert!(
            !e.reason.contains('\n'),
            "the reason is one line, not the engine's quoted expression: {}",
            e.reason
        );
        assert!(matches!(
            PatternStep::compile_noting(&["[^]".into()], Version::Xsd11),
            Err(StepError::Invalid(_))
        ));
    }

    /// Rewriting a pattern in a smaller alphabet must not change what it
    /// matches, whatever its classes overlap with.
    #[test]
    fn a_compressed_pattern_matches_what_the_plain_one_does() {
        const PATTERNS: [&str; 19] = [
            r"\w{1,3}",
            r"\W+",
            r"[\w\s]*",
            r"\i\c*",
            r"[\w-[a-f]]+",
            r"[^\w-[é]]+",
            r"\p{L}\d?",
            r"(é|e)*x",
            r".{2}",
            r"[à-ÿ]a[^à-ÿ]",
            r"(\d|\p{Lu})+",
            r"[a-[a]]|é",
            r"\p{IsGreek}+|[αa]b",
            r"𐀀|\p{Nd}{2,}",
            r"(a|é){2,4}-?",
            r"\S\s\S",
            r"(\w+)?\s",
            r"((\d{2})*)?é",
            r"(\w?|(x|é)+){0,2}",
        ];
        const CHARS: [char; 24] = [
            'a',
            'b',
            'f',
            'x',
            'Z',
            '0',
            '9',
            '_',
            '-',
            ' ',
            '\n',
            '\r',
            '\u{85}',
            'é',
            'ÿ',
            'à',
            'α',
            '٣',
            'ǅ',
            '\u{a0}',
            '\u{d7ff}',
            '\u{e000}',
            '𐀀',
            '\u{10ffff}',
        ];
        for p in PATTERNS {
            let step = PatternStep::compile(&[p.to_string()]).unwrap();
            assert!(step.alphabet.is_some(), "`{p}` was not compressed");
            let plain = Regex::new(step.as_str()).unwrap();
            // Every string of up to two of them.
            let mut values = vec![String::new()];
            for from in [0, 1] {
                for i in from..values.len() {
                    for c in CHARS {
                        values.push(format!("{}{c}", values[i]));
                    }
                }
                values.dedup();
            }
            for v in &values {
                assert_eq!(step.is_match(v), plain.is_match(v), "`{p}` on {v:?}");
            }
        }
    }

    /// What a bounded name costs is its bound, not its bound times the size
    /// of Unicode. `\w{1,255}` needed 16 MiB and was refused.
    #[test]
    fn a_long_bound_on_a_unicode_class_compiles() {
        for p in [
            r"\w{1,255}",
            r"[\w\-. ]{1,512}",
            r"\p{L}{1,1000}",
            r"\d{1,4000}",
            r".{0,10000}",
        ] {
            let step = PatternStep::compile(&[p.to_string()]);
            assert!(step.is_ok(), "`{p}`: {step:?}");
        }
        assert!(matches(r"\w{1,255}", &"é".repeat(255)));
        assert!(!matches(r"\w{1,255}", &"é".repeat(256)));
    }

    /// Nesting is bounded before anything recurses over it, and says so as
    /// this crate's limit. The innermost level is what used to overflow.
    #[test]
    fn a_pattern_nested_past_the_limit_is_refused_rather_than_overflowing() {
        let groups = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        let classes = |n: usize| format!("{}a{}", "[a-".repeat(n), "]".repeat(n));
        assert!(matches(&groups(200), "a"));
        for p in [
            groups(100_000),
            classes(100_000),
            "(".repeat(100_000),
            "[a-".repeat(100_000),
        ] {
            let e = PatternStep::compile_noting(&[p], Version::Xsd11);
            let Err(StepError::Unsupported(e)) = e else {
                panic!("expected a limit, got {e:?}");
            };
            assert!(e.reason.contains("nest deeper"), "{}", e.reason);
        }
    }
}

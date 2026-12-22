//! Compiling a pattern over a compressed alphabet.
//!
//! A pattern can only tell characters apart where one of its classes does.
//! `\w{1,255}` asks one question of a character, so for matching it there are
//! two characters in the world: one in `\w` and one outside. Spelled out for
//! the engine, though, each of the 255 copies carries the UTF-8 encoding of
//! some seven hundred ranges, and an ordinary length-limited name needed
//! 16 MiB of program — past the engine's limit, so a valid schema was refused.
//!
//! So the characters are sorted into the blocks the pattern distinguishes,
//! each block gets one symbol, and both the pattern and the value are
//! rewritten in symbols. The language is the same and the program is a few
//! bytes a copy.

use regex_syntax::hir::{Class, Hir, HirKind, Look};
use std::collections::HashMap;
use std::fmt::Write;

/// Which symbol stands for each character.
#[derive(Clone, Debug)]
pub(super) struct Alphabet {
    /// The first character of each run sharing a symbol, in order, with the
    /// symbol. The first run starts at zero, so every character is in one.
    runs: Vec<(u32, char)>,
    /// The same answer for ASCII, which is most of most values.
    ascii: [char; 128],
}

/// The inclusive ranges of one class, sorted and apart.
type Set = Vec<(u32, u32)>;

/// Rewrites a pattern in the `regex` crate's syntax over the smallest
/// alphabet that distinguishes what it does.
///
/// `None` when there is nothing to gain — the pattern names only ASCII, which
/// the engine already encodes in a byte — or when it holds something this
/// does not rewrite. The caller compiles the pattern as it stands.
pub(super) fn compress(pattern: &str) -> Option<(String, Alphabet)> {
    let hir = regex_syntax::parse(pattern).ok()?;
    let mut sets = Vec::new();
    collect(&hir, &mut sets)?;
    if sets.iter().flatten().all(|&(_, end)| end < 0x80) {
        return None;
    }
    sets.sort_unstable();
    sets.dedup();
    let alphabet = Alphabet::distinguishing(&sets);
    let mut rewritten = String::new();
    alphabet.rewrite(&hir, &mut rewritten)?;
    Some((rewritten, alphabet))
}

/// Every set of characters the pattern asks about, a literal being a set of
/// one. The tree is no deeper than the parser's own nesting limit.
fn collect(hir: &Hir, out: &mut Vec<Set>) -> Option<()> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(l) => {
            for c in std::str::from_utf8(&l.0).ok()?.chars() {
                out.push(vec![(c.into(), c.into())]);
            }
        }
        HirKind::Class(c) => out.push(ranges(c)?),
        HirKind::Repetition(r) => collect(&r.sub, out)?,
        HirKind::Capture(c) => collect(&c.sub, out)?,
        HirKind::Concat(hs) | HirKind::Alternation(hs) => {
            for h in hs {
                collect(h, out)?;
            }
        }
    }
    Some(())
}

fn ranges(class: &Class) -> Option<Set> {
    match class {
        Class::Unicode(c) => Some(
            c.ranges()
                .iter()
                .map(|r| (r.start().into(), r.end().into()))
                .collect(),
        ),
        // A class of bytes is one of characters while it stays in ASCII.
        Class::Bytes(c) if c.is_ascii() => Some(
            c.ranges()
                .iter()
                .map(|r| (r.start().into(), r.end().into()))
                .collect(),
        ),
        Class::Bytes(_) => None,
    }
}

impl Alphabet {
    /// The coarsest alphabet in which every one of `sets` is still exact.
    fn distinguishing(sets: &[Set]) -> Self {
        // Cutting at every edge gives runs no set divides.
        let mut starts: Vec<u32> = vec![0];
        for &(start, end) in sets.iter().flatten() {
            starts.push(start);
            starts.push(end + 1);
        }
        starts.sort_unstable();
        starts.dedup();

        // Then runs that every set treats alike share a block: one set at a
        // time, each block it touches is split into the part inside it, which
        // takes a new number, and the part outside, which keeps the old one.
        let mut block = vec![0u32; starts.len()];
        let mut blocks = 1u32;
        let mut split: HashMap<u32, u32> = HashMap::new();
        for set in sets {
            split.clear();
            for &(start, end) in set {
                let from = starts.partition_point(|s| *s < start);
                let to = starts.partition_point(|s| *s <= end);
                for b in &mut block[from..to] {
                    *b = *split.entry(*b).or_insert_with(|| {
                        blocks += 1;
                        blocks - 1
                    });
                }
            }
        }

        // Numbered from zero as they appear, so a pattern distinguishing few
        // blocks has symbols of one byte.
        let mut symbols: HashMap<u32, char> = HashMap::new();
        let runs: Vec<(u32, char)> = starts
            .into_iter()
            .zip(block)
            .map(|(start, b)| {
                let next = symbols.len() as u32;
                (start, *symbols.entry(b).or_insert_with(|| symbol(next)))
            })
            .collect();
        let mut alphabet = Alphabet {
            runs,
            ascii: ['\0'; 128],
        };
        for c in 0..128u8 {
            alphabet.ascii[c as usize] = alphabet.look_up(c.into());
        }
        alphabet
    }

    fn look_up(&self, c: u32) -> char {
        let after = self.runs.partition_point(|(start, _)| *start <= c);
        self.runs[after - 1].1
    }

    /// A value, written in symbols.
    pub(super) fn encode(&self, value: &str) -> String {
        value
            .chars()
            .map(|c| match self.ascii.get(c as usize) {
                Some(s) => *s,
                None => self.look_up(c.into()),
            })
            .collect()
    }

    /// Writes a pattern out in symbols.
    ///
    /// Not by building an `Hir` and printing that: the printer writes the
    /// optional `(?:a+)?` as `a+?`, which reads back as a lazy `a+`. Whatever
    /// is repeated is grouped here.
    fn rewrite(&self, hir: &Hir, out: &mut String) -> Option<()> {
        match hir.kind() {
            HirKind::Empty => {}
            HirKind::Look(Look::Start) => out.push('^'),
            HirKind::Look(Look::End) => out.push('$'),
            HirKind::Look(_) => return None,
            HirKind::Literal(l) => {
                for s in self.encode(std::str::from_utf8(&l.0).ok()?).chars() {
                    push_symbol(s, out);
                }
            }
            HirKind::Class(c) => {
                // A run is wholly inside the set or wholly outside it.
                let mut symbols: Vec<char> = Vec::new();
                for (start, end) in ranges(c)? {
                    let from = self.runs.partition_point(|(s, _)| *s < start);
                    let to = self.runs.partition_point(|(s, _)| *s <= end);
                    symbols.extend(self.runs[from..to].iter().map(|(_, s)| *s));
                }
                symbols.sort_unstable();
                symbols.dedup();
                if symbols.is_empty() {
                    // Matches nothing, which `[]` is not a way to write.
                    out.push_str(r"[^\x{0}-\x{10FFFF}]");
                } else {
                    out.push('[');
                    symbols.into_iter().for_each(|s| push_symbol(s, out));
                    out.push(']');
                }
            }
            HirKind::Repetition(r) => {
                out.push_str("(?:");
                self.rewrite(&r.sub, out)?;
                // Greed decides where a match ends, not whether there is one.
                let _ = match r.max {
                    Some(max) => write!(out, "){{{},{max}}}", r.min),
                    None => write!(out, "){{{},}}", r.min),
                };
            }
            HirKind::Capture(c) => self.rewrite(&c.sub, out)?,
            HirKind::Concat(hs) => {
                for h in hs {
                    self.rewrite(h, out)?;
                }
            }
            HirKind::Alternation(hs) => {
                out.push_str("(?:");
                for (i, h) in hs.iter().enumerate() {
                    if i > 0 {
                        out.push('|');
                    }
                    self.rewrite(h, out)?;
                }
                out.push(')');
            }
        }
        Some(())
    }
}

fn push_symbol(s: char, out: &mut String) {
    let _ = write!(out, "\\x{{{:X}}}", u32::from(s));
}

/// The `n`th symbol: the `n`th character, stepping over the surrogates.
fn symbol(n: u32) -> char {
    let n = if n < 0xD800 { n } else { n + 0x800 };
    // One symbol a block and no more blocks than characters.
    char::from_u32(n).unwrap_or(char::MAX)
}

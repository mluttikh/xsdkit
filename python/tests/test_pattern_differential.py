"""xsdkit's `xs:pattern` against two other implementations, on generated
patterns.

xsdkit translates XSD regular expressions into the `regex` crate's syntax,
and each place the two languages differ is a place a translation can be
wrong: `.` excluding `\\r`, `\\d` and `\\w` being Unicode sets of XSD's own
choosing, a negated escape inside a class, `&&` being an operator to the
crate and a pair of characters to XSD, class subtraction.

Neither of the others is an oracle, and they are wrong in different places.
libxml2 compiles patterns to an automaton of its own and gets the structure
wrong in several ways: it accepts `a` for `(a(a)+)*`, refuses `bba` for
`\\P{Lu}*a`, ignores `\\P` inside a class, gets a subtraction within a
subtraction wrong, and treats `[\\n-~]` as if only its ends counted.
elementpath, the translator xmlschema uses, hands patterns to Python's `re`,
which is sound on structure. So the test is a vote: where libxml2 and
elementpath agree, xsdkit must agree with them, and where they disagree it is
one of their known mistakes and xsdkit may side with either. The spec's
reading of every case above is pinned by the unit tests in `src/regex.rs`.

Eight things are kept out of the generated subset instead, because the
others do not both get them right, or need not:

- an unescaped hyphen inside a class. XSD 1.1 §G.4.1 gives it exact rules —
  `[a-d-z]` contains `-`, `[\\d-z]` contains `-`, `[+--]` is not a pattern —
  and neither follows all of them. The generator escapes every hyphen in a
  class;
- `\\P{…}` inside a class. libxml2 drops the negation there, and
  elementpath gets unions of them wrong: both refuse `aA` for
  `[\\P{Lu}\\P{N}]*`, a class of every character. `\\P` is generated
  outside classes, and `\\p` in them;
- a range that starts at an escape. Both of the others get `[\\t-\\^]`
  wrong — elementpath reads it as three characters, and refuses `[\\t-Z]`
  outright, taking the `t` for a letter. A generated range starts at a plain
  character, and may end at an escaped one;
- subtraction beyond one positive class. libxml2 gets every negated
  subtrahend wrong — it matches `a` against `[b-[^a]]` — and elementpath some,
  so the two agree on `[\\I-[^a\\P{Lu}]]` matching `a`, which it cannot; and
  both refuse `a` for `[\\t-z-[a-[a]]]`, which takes nothing away. A class is
  subtracted here only if it is positive and subtracts nothing itself;
- `\\s` and `\\S` outside a class, where elementpath gives them Python's
  meaning and counts a no-break space as a space. Inside a class it is right,
  so they are generated there;
- `\\w` and `\\W`. elementpath gives them Python's meaning, so `_` is a word
  character and `+`, `€` and `©` are not, which leaves libxml2 to judge
  every pattern that uses them alone — and its mistakes elsewhere then go
  unchecked: it refuses `a` for `a(a?){2}`;
- `\\i`, `\\I`, `\\c` and `\\C`. Which characters are XML name characters
  depends on the edition of XML, and XSD 1.1 §H.1 leaves the choice to the
  implementation: xsdkit takes the Fifth Edition's, which admits U+10400,
  `٣` and `Ⅳ` as name-start characters; the others take the older ones,
  which do not;
- characters whose general category changed over the years, since libxml2's
  Unicode tables are far older than Python's or the `regex` crate's. Values
  are drawn from characters whose category has not changed since Unicode 4.

CI runs the same examples every time. For a longer search:

    XSDKIT_DIFFERENTIAL=thorough pytest python/tests/test_pattern_differential.py
"""

import os
import re
import sysconfig
from xml.sax.saxutils import escape, quoteattr

import pytest
from hypothesis import HealthCheck, given, settings
from hypothesis import strategies as st

import xsdkit
from conftest import NS

FREE_THREADED = bool(sysconfig.get_config_var("Py_GIL_DISABLED"))
THOROUGH = os.environ.get("XSDKIT_DIFFERENTIAL") == "thorough"

PROFILE = settings(
    # The same examples on every run, so a failure in CI fails the same way
    # on a laptop.
    derandomize=not THOROUGH,
    max_examples=3000 if THOROUGH else 200,
    deadline=None,
    database=None,
    suppress_health_check=[HealthCheck.too_slow, HealthCheck.data_too_large],
)

# Characters values are made of: ASCII, including the ones that are special to
# one engine or another, and one or two of each general category whose
# membership every engine's Unicode tables agree on.
ALPHABET = [
    *"azAZ059 -_.+$&~^[]\\|*?(){},!#\t\n\r",
    "é",  # LATIN SMALL LETTER E WITH ACUTE, Ll
    "Σ",  # GREEK CAPITAL LETTER SIGMA, Lu
    "一",  # a CJK ideograph, Lo
    "٣",  # ARABIC-INDIC DIGIT THREE, Nd
    "Ⅳ",  # ROMAN NUMERAL FOUR, Nl
    "½",  # VULGAR FRACTION ONE HALF, No
    "«",  # LEFT-POINTING DOUBLE ANGLE QUOTATION MARK, Pi
    "—",  # EM DASH, Pd
    "€",  # EURO SIGN, Sc
    "©",  # COPYRIGHT SIGN, So
    " ",  # NO-BREAK SPACE, Zs
    "̀",  # COMBINING GRAVE ACCENT, Mn
    "\U00010400",  # DESERET CAPITAL LETTER LONG I, Lu outside the BMP
]

# Characters written as themselves, outside a class and inside one.
PLAIN = [*"azAZ059 _,!#&~$", "é", "Σ", "٣", "€"]
# Characters XSD requires escaped, outside a class or inside one.
ESCAPED = ["\\" + c for c in ".\\?*+{}()[]|^-"] + ["\\n", "\\r", "\\t"]
# `\\s` and `\\S` only inside a class: see above.
MULTI = ["\\d", "\\D"]
MULTI_IN_CLASS = [*MULTI, "\\s", "\\S"]
PROPERTIES = [
    f"\\{p}{{{name}}}"
    for p in "pP"
    for name in [
        *["L", "Lu", "Ll", "N", "Nd", "P", "Pd", "S", "Sc", "Z", "M"],
        *["IsBasicLatin", "IsLatin-1Supplement", "IsGreek", "IsArabic"],
    ]
]
# Starts and ends of a range, in code point order so any pair drawn low-high
# is valid. A few ranges end at an escape as well; none starts at one.
STARTS = ["0", "5", "9", "A", "Z", "a", "z", "~", "\u00e9", "\u03a3", "\u4e00"]


@st.composite
def classes(draw, depth: int, subtracted: bool = False) -> str:
    part = st.one_of(
        st.sampled_from(PLAIN + ESCAPED + MULTI_IN_CLASS + [p for p in PROPERTIES if p.startswith("\\p")]),
        st.tuples(st.integers(0, len(STARTS) - 1), st.integers(0, len(STARTS) - 1)).map(
            lambda ij: f"{STARTS[min(ij)]}-{STARTS[max(ij)]}"
        ),
        # Up to an escaped end, from a start below it.
        st.sampled_from(["0-\\^", "A-\\^", "!-\\-", "0-\\]", "A-\\]"]),
    )
    parts = "".join(draw(st.lists(part, min_size=1, max_size=4)))
    negated = not subtracted and draw(st.booleans())
    sub = ""
    if depth > 0 and not subtracted and draw(st.integers(0, 3)) == 0:
        sub = "-" + draw(classes(depth - 1, subtracted=True))
    return f"[{'^' if negated else ''}{parts}{sub}]"


@st.composite
def patterns(draw, depth: int = 2) -> str:
    atom = st.one_of(
        st.sampled_from(PLAIN + ESCAPED + MULTI + PROPERTIES + ["."]),
        classes(depth),
        *([patterns(depth - 1).map(lambda p: f"({p})")] if depth > 0 else []),
    )
    quantifier = st.sampled_from(["", "", "", "?", "*", "+", "{2}", "{0,2}", "{1,}"])
    branch = st.lists(st.tuples(atom, quantifier).map("".join), min_size=1, max_size=3).map("".join)
    return "|".join(draw(st.lists(branch, min_size=1, max_size=2)))


values = st.lists(st.sampled_from(ALPHABET), max_size=3).map("".join)


def element(value: str) -> bytes:
    # A carriage return is only data when it is a reference.
    return f"<e>{escape(value).replace(chr(13), '&#13;')}</e>".encode()


def libxml2(pattern: str):
    """A matcher from libxml2, or None if it refuses the pattern."""
    from lxml import etree

    restricted = f'<xs:restriction base="xs:string"><xs:pattern value={quoteattr(pattern)}/></xs:restriction>'
    try:
        schema = etree.XMLSchema(
            etree.fromstring(
                '<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">'
                f"<xs:element name='e'><xs:simpleType>{restricted}</xs:simpleType></xs:element></xs:schema>"
            )
        )
    except etree.XMLSchemaParseError:
        return None

    def matches(value: str):
        # On a pattern ambiguous enough, libxml2 gives up with an "internal
        # error" instead of a verdict: `(a|(a?){0,2}(a|a?){0,2})*`.
        try:
            return schema.validate(etree.fromstring(element(value)))
        except etree.XMLSchemaValidateError:
            return None

    return matches


def elementpath(pattern: str):
    """A matcher from elementpath's translation, or None if it refuses it."""
    from elementpath.regex import translate_pattern

    try:
        translated = translate_pattern(
            pattern, xsd_version="1.1", back_references=False, lazy_quantifiers=False, anchors=False
        )
        compiled = re.compile(translated)
    except Exception:  # noqa: BLE001 - any refusal, whatever it raises
        return None
    return lambda value: compiled.fullmatch(value) is not None


@pytest.mark.skipif(FREE_THREADED, reason="importing lxml turns the GIL back on for the whole run")
@PROFILE
@given(patterns(), st.lists(values, min_size=8, max_size=8))
def test_patterns_agree_with_the_other_engines(pattern, tried):
    theirs = libxml2(pattern), elementpath(pattern)
    try:
        ours = xsdkit.SchemaSet.from_string(
            '<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" '
            f'targetNamespace="{NS}"><xs:simpleType name="T"><xs:restriction base="xs:string">'
            f"<xs:pattern value={quoteattr(pattern)}/></xs:restriction></xs:simpleType></xs:schema>"
        ).type(NS, "T")
    except xsdkit.SchemaError as e:
        # Every generated pattern is valid XSD, so refusing one is wrong unless
        # both of the others refuse it too.
        assert theirs == (None, None), f"xsdkit refuses {pattern!r}: {e}"
        return
    if None in theirs:
        return
    lx, ep = theirs
    disagreements = [
        f"  {value!r}: xsdkit {mine}, libxml2 and elementpath {not mine}"
        for value in tried
        if (verdict := lx(value)) is not None
        and verdict == ep(value)
        and (mine := ours.is_valid(value)) != verdict
    ]
    assert not disagreements, f"pattern {pattern!r}\n" + "\n".join(disagreements)

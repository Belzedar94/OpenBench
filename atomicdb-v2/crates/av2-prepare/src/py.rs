//! The few Python string semantics the certificate formats inherit from v1
//! (`str.strip`, `str.split()`, `str.partition`, `int(str)`, `repr(str)`).
//! The parsers are an adversarial input boundary: a certificate that v1
//! rejects must be rejected here with the same message, and one v1 accepts
//! must be accepted.

/// `str.isspace()` for one character: Rust's `White_Space` plus the four
/// ASCII information separators (`\x1c`..`\x1f`) Python also counts.
#[inline]
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `str.strip()`.
#[inline]
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `str.split()` (no argument): runs of whitespace, no empty fields.
pub fn split(s: &str) -> Vec<&str> {
    s.split(is_space).filter(|p| !p.is_empty()).collect()
}

/// `str.partition(' ')`: `(head, rest)`; `rest` is empty when there is no
/// space.
#[inline]
pub fn partition_space(s: &str) -> (&str, &str) {
    match s.split_once(' ') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    }
}

/// Python's limit on the digits `int(str)` converts (3.11+:
/// `sys.int_info.str_digits_check_threshold` default 4300).
const MAX_STR_DIGITS: usize = 4300;

/// The zero of every run of ten decimal digits (Unicode 15.0 category Nd,
/// what Python 3.12's `int()` accepts besides ASCII).
const ND_ZEROS: [u32; 68] = [
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66, 0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090,
    0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950,
    0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0,
    0x1E950, 0x1FBF0,
];

/// The value of a Unicode decimal digit (`unicodedata.decimal`).
fn decimal(c: char) -> Option<u32> {
    let v = c as u32;
    ND_ZEROS.iter().find(|&&z| v >= z && v < z + 10).map(|&z| v - z)
}

/// `int(s)` in base 10: surrounding whitespace, an optional sign, decimal
/// digits (any Unicode `Nd` digit, as Python) with single underscores between
/// digits.  `None` where Python raises `ValueError`.  Values beyond `i128`
/// saturate (no certificate can count that far, so every comparison keeps
/// its answer).
pub fn int(s: &str) -> Option<i128> {
    let t = strip(s);
    let (neg, body) = match t.as_bytes().first() {
        Some(b'+') => (false, &t[1..]),
        Some(b'-') => (true, &t[1..]),
        _ => (false, t),
    };
    if body.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    let mut digits = 0usize;
    let mut last_underscore = true; // a leading underscore is refused
    for c in body.chars() {
        if c == '_' {
            if last_underscore {
                return None;
            }
            last_underscore = true;
            continue;
        }
        let d = decimal(c)?;
        last_underscore = false;
        digits += 1;
        value = value.saturating_mul(10).saturating_add(d as i128);
    }
    if last_underscore || digits > MAX_STR_DIGITS {
        return None;
    }
    Some(if neg { -value } else { value })
}

/// `repr(s)` of a Python `str`.  Printable is approximated as "not a control
/// character and not non-ASCII whitespace" (Python's categories Cc, Zs, Zl,
/// Zp; format characters (Cf) and unassigned code points print here where
/// Python escapes them).
pub fn repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) >= 0x80 && (c.is_control() || (c.is_whitespace())) => {
                let v = c as u32;
                if v < 0x100 {
                    out.push_str(&format!("\\x{v:02x}"));
                } else if v < 0x10000 {
                    out.push_str(&format!("\\u{v:04x}"));
                } else {
                    out.push_str(&format!("\\U{v:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `repr(x)` of an optional string (`None` when absent).
pub fn repr_opt(s: Option<&str>) -> String {
    match s {
        Some(s) => repr(s),
        None => "None".to_string(),
    }
}

/// `str(sorted(list_of_str))`: `['a', 'b']`.
pub fn repr_list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| repr(s)).collect();
    format!("[{}]", inner.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_int() {
        assert_eq!(int("12"), Some(12));
        assert_eq!(int(" -7 "), Some(-7));
        assert_eq!(int("+0"), Some(0));
        assert_eq!(int("1_000"), Some(1000));
        assert_eq!(int("007"), Some(7));
        assert_eq!(int("_1"), None);
        assert_eq!(int("1_"), None);
        assert_eq!(int("1__0"), None);
        assert_eq!(int(""), None);
        assert_eq!(int("-"), None);
        assert_eq!(int("x"), None);
        assert_eq!(int("1.0"), None);
        assert_eq!(int("0x10"), None);
        assert_eq!(int("٣"), Some(3));
        assert_eq!(int("１２"), Some(12));
        assert_eq!(int("²"), None);
        assert_eq!(int(&"9".repeat(4300)).map(|v| v > 0), Some(true));
        assert_eq!(int(&"9".repeat(4301)), None);
    }

    #[test]
    fn python_repr() {
        assert_eq!(repr("abc"), "'abc'");
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(repr("t\tn\nb\\"), "'t\\tn\\nb\\\\'");
        assert_eq!(repr("\x01"), "'\\x01'");
        assert_eq!(repr("é"), "'é'");
        assert_eq!(repr("\u{a0}"), "'\\xa0'");
        assert_eq!(repr_opt(None), "None");
        assert_eq!(repr_list(&["a1a2".into(), "b".into()]), "['a1a2', 'b']");
        assert_eq!(repr_list(&[]), "[]");
    }

    #[test]
    fn python_strip_split_partition() {
        assert_eq!(strip("\x1c a \r\n"), "a");
        assert_eq!(split(" A  3 a b\t"), vec!["A", "3", "a", "b"]);
        assert_eq!(partition_space("O e2e4"), ("O", "e2e4"));
        assert_eq!(partition_space("T"), ("T", ""));
        assert_eq!(partition_space("A  2 x"), ("A", " 2 x"));
    }
}

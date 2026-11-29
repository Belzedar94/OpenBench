//! Python's texts where v1 answers with them: `repr()` of a string, the
//! `int()` and `json.loads` error messages a `malformed: ...` carries, and
//! `round(x, 3)`.

/// Python `repr(s)` for a `str`.
pub fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `str(ValueError)` of `int(raw)` that failed.
pub fn int_error(raw: &str) -> String {
    format!("invalid literal for int() with base 10: {}", repr_str(raw))
}

/// What Python's `int(raw)` makes of a form value: `Ok(Some(v))` for an
/// integer that fits in an i64, `Ok(None)` for a valid integer outside it
/// (Python has no limit), `Err(())` when `int()` raises.
// The caller maps the failure to its fixed answer: no error value to carry.
#[allow(clippy::result_unit_err)]
pub fn py_int_wide(raw: &str) -> Result<Option<i64>, ()> {
    if let Some(v) = av2_queue::protocol::py_int(raw) {
        return Ok(Some(v));
    }
    let s = raw.trim();
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let ok = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if ok { Ok(None) } else { Err(()) }
}

/// Python's `json.loads` message for the most common failures, from
/// serde_json's (`json.JSONDecodeError` text: `Expecting value: line 1
/// column 1 (char 0)`).  A `malformed: ...` answer carries it; the worker
/// only prints it.
pub fn json_error(raw: &str, serde_message: &str) -> String {
    // serde: "<what> at line L column C".
    let (what, line, column) = match serde_message.rsplit_once(" at line ") {
        Some((what, rest)) => {
            let mut it = rest.split(" column ");
            let l = it.next().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1);
            let c = it.next().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1);
            (what, l, c)
        }
        None => return serde_message.to_string(),
    };
    // serde counts columns from 1 at the offending character; Python too.
    let char_index = {
        let mut idx = 0usize;
        for (n, l) in raw.split('\n').enumerate() {
            if n + 1 == line {
                idx += column.saturating_sub(1);
                break;
            }
            idx += l.chars().count() + 1;
        }
        idx
    };
    let py = if what.starts_with("EOF while parsing") || what.starts_with("expected value") || what.starts_with("expected ident") {
        "Expecting value"
    } else if what.starts_with("trailing characters") {
        "Extra data"
    } else if what.starts_with("key must be a string") {
        "Expecting property name enclosed in double quotes"
    } else if what.starts_with("expected `:`") {
        "Expecting ':' delimiter"
    } else if what.starts_with("expected `,` or `]`") || what.starts_with("expected `,` or `}`") {
        "Expecting ',' delimiter"
    } else {
        return serde_message.to_string();
    };
    format!("{py}: line {line} column {column} (char {char_index})")
}

/// Python `round(x, 3)` (as a float: the JSON writer adds the repr).
pub fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// `views._human(n)`: `128M`, `2B`, `10B`, `512K`...
pub fn human(n: u64) -> String {
    let fmt = |v: f64, unit: &str| {
        let s = format!("{v:.1}");
        let s = s.strip_suffix(".0").unwrap_or(&s).to_string();
        format!("{s}{unit}")
    };
    if n >= 1_000_000_000 {
        fmt(n as f64 / 1e9, "B")
    } else if n >= 1_000_000 {
        fmt(n as f64 / 1e6, "M")
    } else if n >= 1_000 {
        fmt(n as f64 / 1e3, "K")
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_texts() {
        assert_eq!(repr_str("abc"), "'abc'");
        assert_eq!(repr_str("it's"), "\"it's\"");
        assert_eq!(int_error("1.5"), "invalid literal for int() with base 10: '1.5'");
        assert_eq!(json_error("not json", "expected ident at line 1 column 2"), "Expecting value: line 1 column 2 (char 1)");
        assert_eq!(json_error("", "EOF while parsing a value at line 1 column 0"), "Expecting value: line 1 column 0 (char 0)");
        assert_eq!(py_int_wide("99999999999999999999999"), Ok(None));
        assert_eq!(py_int_wide("-3"), Ok(Some(-3)));
        assert_eq!(py_int_wide("x"), Err(()));
        assert_eq!(human(128_000_000), "128M");
        assert_eq!(human(2_000_000_000), "2B");
        assert_eq!(human(10_000_000_000), "10B");
    }
}

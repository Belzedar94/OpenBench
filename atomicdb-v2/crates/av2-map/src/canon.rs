//! The map's canonical JSON (`conquest_map._canonical_json`): Python's
//! `json.JSONEncoder(sort_keys=True, separators=(',', ':'),
//! ensure_ascii=False, allow_nan=False)`, UTF-8.  Both the snapshot artifact
//! (and so its content identity) and the `api/map/v1` body are written this
//! way (`docs/api-contract.md` 1.1).

use av2_view::json::{Json, py_float_repr};
use std::io::{self, Write};

/// A string as `json.dumps(..., ensure_ascii=False)` writes it: `"` and `\`
/// escaped, `\n \r \t \b \f` by name, any other control character below
/// U+0020 as `\u00XX`; everything else (non-ASCII included) as is.
pub fn write_str<W: Write + ?Sized>(out: &mut W, s: &str) -> io::Result<()> {
    out.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x08 => Some(b"\\b"),
            0x0c => Some(b"\\f"),
            0x00..=0x1f => None,
            _ => continue,
        };
        out.write_all(&bytes[start..i])?;
        match esc {
            Some(e) => out.write_all(e)?,
            None => write!(out, "\\u{:04x}", b)?,
        }
        start = i + 1;
    }
    out.write_all(&bytes[start..])?;
    out.write_all(b"\"")
}

/// `float.__repr__`, refusing what `allow_nan=False` refuses.
pub fn write_float<W: Write + ?Sized>(out: &mut W, f: f64) -> io::Result<()> {
    if !f.is_finite() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Out of range float values are not JSON compliant"));
    }
    out.write_all(py_float_repr(f).as_bytes())
}

/// A JSON value with its object keys sorted (Python sorts `str` keys by code
/// point, which is the byte order of their UTF-8).
pub fn write_json<W: Write + ?Sized>(out: &mut W, v: &Json) -> io::Result<()> {
    match v {
        Json::Null => out.write_all(b"null"),
        Json::Bool(true) => out.write_all(b"true"),
        Json::Bool(false) => out.write_all(b"false"),
        Json::Int(i) => write!(out, "{i}"),
        Json::Float(f) => write_float(out, *f),
        Json::Num(t) => {
            // A number kept as text: an integer verbatim, a float as repr.
            if !t.contains(['.', 'e', 'E']) {
                out.write_all(t.as_bytes())
            } else {
                let f: f64 = t.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad number"))?;
                write_float(out, f)
            }
        }
        Json::Str(s) => write_str(out, s),
        Json::Arr(items) => {
            out.write_all(b"[")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                write_json(out, item)?;
            }
            out.write_all(b"]")
        }
        Json::Obj(pairs) => {
            let mut order: Vec<&(String, Json)> = pairs.iter().collect();
            order.sort_by(|a, b| a.0.cmp(&b.0));
            out.write_all(b"{")?;
            for (i, (k, item)) in order.into_iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                write_str(out, k)?;
                out.write_all(b":")?;
                write_json(out, item)?;
            }
            out.write_all(b"}")
        }
    }
}

/// `_canonical_json(value)` as bytes.
pub fn to_vec(v: &Json) -> Vec<u8> {
    let mut out = Vec::new();
    write_json(&mut out, v).expect("canonical JSON of a finite value");
    out
}

/// A `Write` that feeds SHA-256 (the snapshot identity is computed while
/// streaming, never over a materialised 300 MB buffer).
pub struct HashWriter(pub sha2::Sha256);

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use sha2::Digest;
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_python_canonical_json() {
        let v = Json::Obj(vec![
            ("z".into(), Json::Float(0.0)),
            ("a".into(), Json::Arr(vec![Json::Int(-3), Json::Null, Json::Bool(true)])),
            ("é".into(), Json::str("x\u{1}\"\\\u{e9}\u{2028}\n")),
            ("B".into(), Json::Float(1453.7099999999998)),
        ]);
        assert_eq!(
            String::from_utf8(to_vec(&v)).unwrap(),
            "{\"B\":1453.7099999999998,\"a\":[-3,null,true],\"z\":0.0,\"é\":\"x\\u0001\\\"\\\\\u{e9}\u{2028}\\n\"}"
        );
        assert!(write_float(&mut Vec::new(), f64::NAN).is_err());
    }
}

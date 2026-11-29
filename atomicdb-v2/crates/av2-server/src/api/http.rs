//! Requests and answers as the handlers see them, independent of axum, and
//! the form parsing Django does for `request.POST` / `request.FILES`.
//!
//! Django semantics that matter for byte compatibility:
//!
//! - `request.POST` is filled only for a `POST`, and only from an
//!   `application/x-www-form-urlencoded` or `multipart/form-data` body; any
//!   other request has an empty `POST`.
//! - `QueryDict.get(name)` is the **last** value of the name.
//! - Form values are decoded as UTF-8 with replacement characters.

use av2_view::json::Json;

/// One HTTP request.
#[derive(Clone, Debug, Default)]
pub struct Req {
    pub method: String,
    pub path: String,
    /// Query string pairs, decoded, in order.
    pub query: Vec<(String, String)>,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The peer address (`REMOTE_ADDR`).
    pub remote: String,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The media type of the body, lower case, without parameters.
    pub fn content_type(&self) -> String {
        self.header("content-type").unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
    }

    /// `request.POST` and `request.FILES`.
    pub fn form(&self) -> Form {
        if self.method != "POST" {
            return Form::default();
        }
        match self.content_type().as_str() {
            "application/x-www-form-urlencoded" => Form::urlencoded(&self.body),
            "multipart/form-data" => {
                let ct = self.header("content-type").unwrap_or("");
                boundary(ct).map(|b| Form::multipart(&self.body, &b)).unwrap_or_default()
            }
            _ => Form::default(),
        }
    }

    /// `request.GET.get(name)`: the last value.
    pub fn query_get(&self, name: &str) -> Option<&str> {
        self.query.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// `_client_ip`: the last `X-Forwarded-For` entry (set by our nginx), else
    /// the peer address.
    pub fn client_ip(&self) -> String {
        let xff = self.header("x-forwarded-for").unwrap_or("");
        let last = xff.rsplit(',').next().unwrap_or("").trim();
        if !last.is_empty() {
            return last.to_string();
        }
        if self.remote.is_empty() { "0.0.0.0".into() } else { self.remote.clone() }
    }

    /// The value of a cookie.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        let header = self.header("cookie")?;
        header.split(';').map(str::trim).find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
    }
}

/// `request.POST` (+ `request.FILES`).
#[derive(Clone, Debug, Default)]
pub struct Form {
    pub fields: Vec<(String, String)>,
    pub files: Vec<(String, Vec<u8>)>,
}

impl Form {
    pub fn urlencoded(body: &[u8]) -> Form {
        Form { fields: form_urlencoded::parse(body).map(|(k, v)| (k.into_owned(), v.into_owned())).collect(), files: Vec::new() }
    }

    /// `multipart/form-data`: fields and files (a part with a `filename`).
    pub fn multipart(body: &[u8], boundary: &str) -> Form {
        let mut form = Form::default();
        let delim = format!("--{boundary}").into_bytes();
        let mut parts = split(body, &delim);
        // Preamble before the first delimiter.
        if !parts.is_empty() {
            parts.remove(0);
        }
        for part in parts {
            if part.starts_with(b"--") {
                break; // closing delimiter
            }
            let part = part.strip_prefix(b"\r\n").unwrap_or(part);
            let Some(split_at) = find(part, b"\r\n\r\n") else { continue };
            let (head, rest) = (&part[..split_at], &part[split_at + 4..]);
            let data = rest.strip_suffix(b"\r\n").unwrap_or(rest);
            let head = String::from_utf8_lossy(head);
            let mut name = None;
            let mut filename = None;
            for line in head.split("\r\n") {
                let (k, v) = line.split_once(':').unwrap_or((line, ""));
                if !k.trim().eq_ignore_ascii_case("content-disposition") {
                    continue;
                }
                for param in v.split(';').skip(1) {
                    let (pk, pv) = param.split_once('=').unwrap_or((param, ""));
                    let pv = pv.trim().trim_matches('"').to_string();
                    match pk.trim() {
                        "name" => name = Some(pv),
                        "filename" => filename = Some(pv),
                        _ => {}
                    }
                }
            }
            let Some(name) = name else { continue };
            if filename.is_some() {
                form.files.push((name, data.to_vec()));
            } else {
                form.fields.push((name, String::from_utf8_lossy(data).into_owned()));
            }
        }
        form
    }

    /// `QueryDict.get(name)`: the last value, `None` when absent.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// `QueryDict.get(name, '')`.
    pub fn str(&self, name: &str) -> &str {
        self.get(name).unwrap_or("")
    }

    /// `QueryDict.getlist(name)`.
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.fields.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect()
    }

    pub fn file(&self, name: &str) -> Option<&[u8]> {
        self.files.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_slice())
    }

    pub fn has(&self, name: &str) -> bool {
        self.fields.iter().any(|(k, _)| k == name)
    }
}

fn boundary(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k.trim().eq_ignore_ascii_case("boundary")).then(|| v.trim().trim_matches('"').to_string())
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn split<'a>(mut hay: &'a [u8], delim: &[u8]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    while let Some(i) = find(hay, delim) {
        out.push(&hay[..i]);
        hay = &hay[i + delim.len()..];
    }
    out.push(hay);
    out
}

/// One HTTP answer.
#[derive(Clone, Debug)]
pub struct Resp {
    pub status: u16,
    pub content_type: String,
    /// Extra headers (`Retry-After`, `Cache-Control`, `Vary`, ...).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Django's `JsonResponse` content type.
pub const JSON: &str = "application/json";

impl Resp {
    /// A `JsonResponse`: Python `json.dumps` defaults.
    pub fn json(status: u16, body: &Json) -> Resp {
        Resp::json_text(status, body.dumps())
    }

    pub fn json_text(status: u16, body: String) -> Resp {
        Resp { status, content_type: JSON.into(), headers: Vec::new(), body: body.into_bytes() }
    }

    /// `JsonResponse({"error": text}, status=status)`.
    pub fn error(status: u16, text: &str) -> Resp {
        Resp::json(status, &obj(vec![("error", Json::str(text))]))
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Resp {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Django's CSRF failure page (403, HTML).  The markup is ours; the
    /// golden comparison judges an HTML error by status and content type.
    pub fn csrf_failure() -> Resp {
        Resp {
            status: 403,
            content_type: "text/html; charset=utf-8".into(),
            headers: Vec::new(),
            body: b"<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>403 Forbidden</title></head>\n<body><h1>Forbidden <span>(403)</span></h1><p>CSRF verification failed. Request aborted.</p></body></html>\n".to_vec(),
        }
    }

    /// Django's 404 for a URL no pattern matches.
    pub fn not_found() -> Resp {
        Resp {
            status: 404,
            content_type: "text/html; charset=utf-8".into(),
            headers: Vec::new(),
            body: b"<!doctype html>\n<html lang=\"en\"><head><title>Not Found</title></head><body><h1>Not Found</h1><p>The requested resource was not found on this server.</p></body></html>\n".to_vec(),
        }
    }
}

/// A JSON object with keys in this order (Python dict insertion order).
pub fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// The security headers of Django's middleware, on every answer
/// (`docs/api-contract.md` 1.1).
pub const SECURITY_HEADERS: [(&str, &str); 4] = [
    ("X-Frame-Options", "DENY"),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "same-origin"),
    ("Cross-Origin-Opener-Policy", "same-origin"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_value_wins_and_only_post_has_a_form() {
        let mut r = Req {
            method: "POST".into(),
            headers: vec![("content-type".into(), "application/x-www-form-urlencoded; charset=utf-8".into())],
            body: b"a=1&b=x+y&a=2&c=%E2%80%A6".to_vec(),
            ..Req::default()
        };
        let f = r.form();
        assert_eq!(f.get("a"), Some("2"));
        assert_eq!(f.get("b"), Some("x y"));
        assert_eq!(f.get("c"), Some("\u{2026}"));
        assert_eq!(f.all("a"), vec!["1", "2"]);
        r.method = "GET".into();
        assert!(r.form().fields.is_empty());
        r.method = "POST".into();
        r.headers = vec![("content-type".into(), "application/json".into())];
        assert!(r.form().fields.is_empty());
    }

    #[test]
    fn multipart_fields_and_files() {
        let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"task_id\"\r\n\r\n7\r\n--XyZ\r\nContent-Disposition: form-data; name=\"certificate\"; filename=\"c.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n\x00\x01\r\x02\r\n--XyZ--\r\n";
        let r = Req {
            method: "POST".into(),
            headers: vec![("content-type".into(), "multipart/form-data; boundary=XyZ".into())],
            body: body.to_vec(),
            ..Req::default()
        };
        let f = r.form();
        assert_eq!(f.get("task_id"), Some("7"));
        assert_eq!(f.file("certificate"), Some(&b"\x00\x01\r\x02"[..]));
    }

    #[test]
    fn client_ip_is_the_last_forwarded_entry() {
        let r = Req { headers: vec![("x-forwarded-for".into(), "1.2.3.4, 5.6.7.8".into())], remote: "127.0.0.1".into(), ..Req::default() };
        assert_eq!(r.client_ip(), "5.6.7.8");
        assert_eq!(Req { remote: "9.9.9.9".into(), ..Req::default() }.client_ip(), "9.9.9.9");
    }
}

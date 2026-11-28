//! v1's `CertificateError` as both verifiers raise it (the survival
//! verifier's carries a stable code).

/// A certificate that is malformed, over the limits, or false.
///
/// `message` is v1's text, byte for byte (it is stored as the task's
/// `reject_reason` and logged in `SOLVE_REJECTED`).  `code` is the survival
/// verifier's stable rejection code (`None` for SOLVE certificates).
/// `py_type` is set when v1 raises something other than `CertificateError`
/// at that point (`apply_solve_result` then stores `"<Type>: <message>"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub message: String,
    pub code: Option<String>,
    pub py_type: Option<&'static str>,
}

impl Rejection {
    pub fn new(message: impl Into<String>) -> Rejection {
        Rejection { message: message.into(), code: None, py_type: None }
    }
    pub fn coded(code: &str, message: impl Into<String>) -> Rejection {
        Rejection { message: message.into(), code: Some(code.to_string()), py_type: None }
    }
    /// An error v1 raises as another exception type.
    pub fn foreign(py_type: &'static str, message: impl Into<String>) -> Rejection {
        Rejection { message: message.into(), code: None, py_type: Some(py_type) }
    }
    /// The rejection reason `apply_solve_result` records:
    /// `str(error)` for a `Rejection`, `"<Type>: <msg>"` otherwise.
    pub fn reason(&self) -> String {
        match self.py_type {
            None => self.message.clone(),
            Some(t) => format!("{t}: {}", self.message),
        }
    }
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Rejection {}

impl From<av2_chess::ChessError> for Rejection {
    /// pyffish raises `ValueError` (an illegal move) or crashes; v1 records
    /// `"ValueError: <msg>"`.  Every move handed to the movegen here was
    /// checked legal first, so this is a guard, not a path.
    fn from(e: av2_chess::ChessError) -> Self {
        Rejection::foreign("ValueError", e.to_string())
    }
}

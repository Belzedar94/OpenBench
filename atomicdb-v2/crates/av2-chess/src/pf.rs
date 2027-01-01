//! One function per pyffish call that v1 makes, with the variant fixed to
//! `atomic` and an empty move list where v1 passes one.  The answers are the
//! library's, unchanged (see `shim/av2fsf.cpp`).

use crate::ffi;
use crate::{ChessError, Result};
use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;

static INIT: OnceLock<()> = OnceLock::new();

/// Initialise the library (once per process; every call does it on demand).
pub fn init() {
    INIT.get_or_init(|| {
        let r = unsafe { ffi::av2fsf_init() };
        assert_eq!(r, 0, "Fairy-Stockfish failed to initialise ({r})");
    });
}

fn cstr(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| ChessError::Nul)
}

thread_local! {
    /// The NUL-terminated copy of the FEN handed to the shim, reused per
    /// thread (one allocation less per call: the heap is shared by every
    /// thread of the process).
    static CBUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `f` with `s` as a C string; `f` must not call back into this module.
fn with_cstr<T>(s: &str, f: impl FnOnce(*const c_char) -> T) -> Result<T> {
    if s.as_bytes().contains(&0) {
        return Err(ChessError::Nul);
    }
    CBUF.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        Ok(f(b.as_ptr() as *const c_char))
    })
}

/// Copy the shim's thread-local output.  The movegen only writes ASCII.
fn take(ptr: *const c_char, len: usize) -> String {
    if len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// `pyffish.info()`: the engine banner ("Fairy-Stockfish 010526 LB ...").
pub fn info() -> String {
    init();
    let mut len = 0usize;
    let p = unsafe { ffi::av2fsf_info(&mut len) };
    take(p, len)
}

/// `pyffish.start_fen('atomic')`, as the variant declares it.
pub fn start_fen() -> String {
    init();
    let mut len = 0usize;
    let p = unsafe { ffi::av2fsf_start_fen(&mut len) };
    take(p, len)
}

/// Returned by [`validate_fen`] for a FEN refused by the Rust pre-check.
pub const FEN_UNSAFE: i32 = -101;

/// The gate for FENs that did not come from the movegen: 1 (`FEN_OK`) when
/// the FEN is safe to hand to every function of this crate, else
/// [`FEN_UNSAFE`].
///
/// It is **not** pyffish's `validate_fen` any more: fuzzing (29-Nov) showed
/// Fairy-Stockfish's own validator corrupts the heap and faults on malformed
/// boards, and still corrupts it on well-formed boards with odd castling
/// rights or king counts (16 seeds of 25,000 inputs: 12 crashed), so it is
/// never called.  The check is [`crate::public::structurally_safe`], in
/// Rust; the movegen itself (Fairy-Stockfish's position parser) was fuzzed
/// on everything that passes it without a fault.  v1 never called pyffish's
/// validator, so no v1 behaviour changes.  For FENs from the public, use
/// [`crate::checked_fen`] (v1's gate, which also canonicalises).
pub fn validate_fen(fen: &str) -> i32 {
    if crate::public::structurally_safe(fen) { 1 } else { FEN_UNSAFE }
}

/// Fairy-Stockfish's validator without the pre-check, for the fuzzer's
/// evidence only (`examples/fuzz_fen.rs --raw-validate`).  Not safe.
#[doc(hidden)]
pub fn validate_fen_unchecked(fen: &str) -> i32 {
    init();
    match cstr(fen) {
        Ok(c) => unsafe { ffi::av2fsf_validate_fen(c.as_ptr()) },
        Err(_) => -100,
    }
}

/// `pyffish.legal_moves('atomic', fen, [])`, movegen order.
pub fn legal_moves(fen: &str) -> Result<Vec<String>> {
    init();
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    let n = with_cstr(fen, |c| unsafe { ffi::av2fsf_legal_moves(c, &mut p, &mut len) })?;
    if n < 0 {
        return Err(ChessError::Engine("legal_moves"));
    }
    if n == 0 {
        return Ok(Vec::new());
    }
    Ok(take(p, len).split(' ').map(str::to_string).collect())
}

/// `len(pyffish.legal_moves('atomic', fen, []))`: the same movegen, without
/// building the move strings.
pub fn legal_move_count(fen: &str) -> Result<usize> {
    init();
    let n = with_cstr(fen, |c| unsafe { ffi::av2fsf_legal_move_count(c) })?;
    if n < 0 {
        return Err(ChessError::Engine("legal_moves"));
    }
    Ok(n as usize)
}

/// `legal_move_count(fen)? != 0`, without looking past the first legal move.
pub fn has_legal_move(fen: &str) -> Result<bool> {
    init();
    match with_cstr(fen, |c| unsafe { ffi::av2fsf_has_legal_move(c) })? {
        n if n < 0 => Err(ChessError::Engine("legal_moves")),
        n => Ok(n != 0),
    }
}

/// `pyffish.get_fen('atomic', fen, moves)`.
pub fn get_fen(fen: &str, moves: &[&str]) -> Result<String> {
    init();
    let c = cstr(fen)?;
    for m in moves {
        if m.is_empty() || m.contains(char::is_whitespace) {
            return Err(ChessError::IllegalMove { index: 0, uci: m.to_string() });
        }
    }
    let ms = cstr(&moves.join(" "))?;
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    let r = unsafe { ffi::av2fsf_get_fen(c.as_ptr(), ms.as_ptr(), &mut p, &mut len) };
    match r {
        0 => Ok(take(p, len)),
        k if k > 0 => {
            let index = (k - 1) as usize;
            Err(ChessError::IllegalMove { index, uci: moves[index].to_string() })
        }
        _ => Err(ChessError::Engine("get_fen")),
    }
}

/// Every legal move with `get_fen(fen, [move])`, movegen order: one call for
/// what v1 asks with `1 + n` calls.
pub fn children(fen: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    children_with(fen, |uci, after| out.push((uci.to_string(), after.to_string())))?;
    Ok(out)
}

/// [`children`] without copying: `f(uci, fen_after)` for every legal move,
/// movegen order, borrowing the shim's buffer.  `f` must not call this
/// module (the buffer is the thread's, valid until its next call).
pub fn children_with(fen: &str, mut f: impl FnMut(&str, &str)) -> Result<usize> {
    init();
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    let n = with_cstr(fen, |c| unsafe { ffi::av2fsf_children(c, &mut p, &mut len) })?;
    if n < 0 {
        return Err(ChessError::Engine("children"));
    }
    if len == 0 {
        return Ok(0);
    }
    // The movegen only writes ASCII.
    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, len) };
    let text = std::str::from_utf8(bytes).map_err(|_| ChessError::Engine("children"))?;
    let mut count = 0;
    for line in text.lines() {
        let (uci, after) = line.split_once(' ').ok_or(ChessError::Engine("children"))?;
        f(uci, after);
        count += 1;
    }
    debug_assert_eq!(count, n as usize);
    Ok(count)
}

/// `pyffish.is_immediate_game_end('atomic', fen, [])`: `(ended, result)`.
pub fn is_immediate_game_end(fen: &str) -> Result<(bool, i32)> {
    init();
    let mut res: c_int = 0;
    let r = with_cstr(fen, |c| unsafe { ffi::av2fsf_is_immediate_game_end(c, &mut res) })?;
    if r < 0 {
        return Err(ChessError::Engine("is_immediate_game_end"));
    }
    Ok((r == 1, res))
}

/// `pyffish.game_result('atomic', fen, [])`, side-to-move POV.  Meant for
/// positions without a legal move, as in pyffish.
pub fn game_result(fen: &str) -> Result<i32> {
    init();
    let mut res: c_int = 0;
    let r = with_cstr(fen, |c| unsafe { ffi::av2fsf_game_result(c, &mut res) })?;
    if r < 0 {
        return Err(ChessError::Engine("game_result"));
    }
    Ok(res)
}

/// `pyffish.get_san('atomic', fen, move)`: the move in SAN (the variant's
/// default notation), as v1's pages print it.
pub fn san(fen: &str, uci: &str) -> Result<String> {
    init();
    let c = cstr(fen)?;
    let u = cstr(uci)?;
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    match unsafe { ffi::av2fsf_san(c.as_ptr(), u.as_ptr(), &mut p, &mut len) } {
        0 => Ok(take(p, len)),
        1 => Err(ChessError::IllegalMove { index: 0, uci: uci.to_string() }),
        _ => Err(ChessError::Engine("san")),
    }
}

/// [`san`] with the atomic check suffix appended, as Lichess and python-chess
/// write atomic SAN: `#` when the game is over after the move (the opponent's
/// king exploded, or it is checkmated), `+` when the opponent's king is
/// attacked and the two kings do not touch, nothing otherwise.  pyffish never
/// writes either in atomic (its check test only knows a royal KING).
pub fn san_plus(fen: &str, uci: &str) -> Result<String> {
    init();
    let c = cstr(fen)?;
    let u = cstr(uci)?;
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    match unsafe { ffi::av2fsf_san_plus(c.as_ptr(), u.as_ptr(), &mut p, &mut len) } {
        0 => Ok(take(p, len)),
        1 => Err(ChessError::IllegalMove { index: 0, uci: uci.to_string() }),
        _ => Err(ChessError::Engine("san_plus")),
    }
}

/// The atomic check suffix of a legal move alone (`""`, `"+"` or `"#"`, as in
/// [`san_plus`]), for SAN written by other means.
pub fn check_suffix(fen: &str, uci: &str) -> Result<&'static str> {
    init();
    let c = cstr(fen)?;
    let u = cstr(uci)?;
    match unsafe { ffi::av2fsf_check_suffix(c.as_ptr(), u.as_ptr()) } {
        0 => Ok(""),
        43 => Ok("+"),
        35 => Ok("#"),
        1 => Err(ChessError::IllegalMove { index: 0, uci: uci.to_string() }),
        _ => Err(ChessError::Engine("check_suffix")),
    }
}

/// [`check_suffix`] for several moves of one position, set up once (an
/// explorer page names every move of a position): `None` for a move that is
/// not legal there.
pub fn check_suffixes(fen: &str, ucis: &[&str]) -> Result<Vec<Option<&'static str>>> {
    init();
    if ucis.iter().any(|u| u.is_empty() || u.contains(char::is_whitespace)) {
        return Err(ChessError::Engine("check_suffixes"));
    }
    let c = cstr(fen)?;
    let m = cstr(&ucis.join(" "))?;
    let mut p: *const c_char = std::ptr::null();
    let mut len = 0usize;
    let n = unsafe { ffi::av2fsf_check_suffixes(c.as_ptr(), m.as_ptr(), &mut p, &mut len) };
    if n < 0 || n as usize != ucis.len() {
        return Err(ChessError::Engine("check_suffixes"));
    }
    Ok(take(p, len)
        .bytes()
        .map(|b| match b {
            b'+' => Some("+"),
            b'#' => Some("#"),
            b'-' => Some(""),
            _ => None,
        })
        .collect())
}

//! SOL-1.1: the certificate container (gzip, size limits).
//!
//! `solve.compress` / `solve.decompress` (survival certificates use the same
//! pair).  The gzip reader follows Python's `gzip.GzipFile.read(max + 1)`
//! member by member (header, raw deflate, CRC and length trailer, zero
//! padding, further members) so that the same blobs are refused with the same
//! messages; a blob whose text passes the limit is refused for the limit even
//! when it is corrupt further on, as Python stops reading there too.

use crate::rejection::Rejection;
use flate2::{Compression, Decompress, FlushDecompress, Status as ZStatus};
use std::io::Write;

/// `solve.MAX_COMPRESSED_BYTES` (also the submit view's 413 limit).
pub const MAX_COMPRESSED_BYTES: usize = 4 * 1024 * 1024;
/// `solve.MAX_TEXT_BYTES`.
pub const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;

/// `solve.compress`: gzip, level 6.  v1 stamps the current time in the
/// header (`gzip.compress`); v2 writes mtime 0, so the bytes are a function
/// of the text.  Nothing reads the stamp.
pub fn compress(text: &[u8]) -> Vec<u8> {
    let mut e = flate2::GzBuilder::new().mtime(0).write(Vec::new(), Compression::new(6));
    e.write_all(text).expect("writing to a Vec");
    e.finish().expect("writing to a Vec")
}

const EOF_MSG: &str = "Compressed file ended before the end-of-stream marker was reached";

fn gzip_err(msg: impl std::fmt::Display) -> Rejection {
    Rejection::new(format!("certificate is not valid gzip: {msg}"))
}

/// Python's `repr(bytes)` for the two-byte magic in `Not a gzipped file`.
fn bytes_repr(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') { b'"' } else { b'\'' };
    let mut s = format!("b{}", quote as char);
    for &c in b {
        match c {
            b'\\' => s.push_str("\\\\"),
            c if c == quote => {
                s.push('\\');
                s.push(c as char);
            }
            b'\t' => s.push_str("\\t"),
            b'\n' => s.push_str("\\n"),
            b'\r' => s.push_str("\\r"),
            0x20..=0x7e => s.push(c as char),
            _ => s.push_str(&format!("\\x{c:02x}")),
        }
    }
    s.push(quote as char);
    s
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], Rejection> {
        if self.b.len() - self.at < n {
            return Err(gzip_err(EOF_MSG));
        }
        let s = &self.b[self.at..self.at + n];
        self.at += n;
        Ok(s)
    }
    fn rest(&self) -> &'a [u8] {
        &self.b[self.at..]
    }
}

/// `_read_gzip_header`: `Ok(false)` at a clean end of input.
fn read_header(r: &mut Reader) -> Result<bool, Rejection> {
    let magic = &r.rest()[..r.rest().len().min(2)];
    if magic.is_empty() {
        return Ok(false);
    }
    r.at += magic.len();
    if magic != b"\x1f\x8b" {
        return Err(gzip_err(format!("Not a gzipped file ({})", bytes_repr(magic))));
    }
    let h = r.read_exact(8)?;
    let (method, flag) = (h[0], h[1]);
    if method != 8 {
        return Err(gzip_err("Unknown compression method"));
    }
    if flag & 4 != 0 {
        let x = r.read_exact(2)?;
        let n = u16::from_le_bytes([x[0], x[1]]) as usize;
        r.read_exact(n)?;
    }
    for bit in [8u8, 16u8] {
        if flag & bit != 0 {
            loop {
                match r.rest().first() {
                    None => break,
                    Some(&c) => {
                        r.at += 1;
                        if c == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
    if flag & 2 != 0 {
        r.read_exact(2)?;
    }
    Ok(true)
}

/// `solve.decompress(blob, max_bytes)`: bounded gunzip, then UTF-8.
pub fn decompress(blob: Option<&[u8]>, max_bytes: usize) -> Result<String, Rejection> {
    let Some(blob) = blob else { return Err(Rejection::new("certificate is empty")) };
    if blob.len() > MAX_COMPRESSED_BYTES {
        return Err(Rejection::new("certificate exceeds the compressed size limit"));
    }
    let data = gunzip_bounded(blob, max_bytes)?;
    if data.len() > max_bytes {
        return Err(Rejection::new("certificate exceeds the uncompressed limit"));
    }
    String::from_utf8(data).map_err(|e| Rejection::new(format!("certificate is not valid UTF-8: {}", utf8_message(&e))))
}

/// Up to `max + 1` bytes of the members of `blob`, or the first error met
/// before that many.
fn gunzip_bounded(blob: &[u8], max: usize) -> Result<Vec<u8>, Rejection> {
    let want = max.saturating_add(1);
    let mut out: Vec<u8> = Vec::new();
    let mut r = Reader { b: blob, at: 0 };
    while out.len() < want {
        if !read_header(&mut r)? {
            break;
        }
        let mut z = Decompress::new(false);
        let mut crc = flate2::Crc::new();
        let mut size: u64 = 0;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let input = r.rest();
            let before_in = z.total_in();
            let before_out = z.total_out();
            let room = (want - out.len()).min(chunk.len());
            let st = z
                .decompress(input, &mut chunk[..room], FlushDecompress::None)
                .map_err(|_| Rejection::foreign("error", "Error -3 while decompressing data: invalid deflate data"))?;
            let used = (z.total_in() - before_in) as usize;
            let made = (z.total_out() - before_out) as usize;
            r.at += used;
            crc.update(&chunk[..made]);
            size += made as u64;
            out.extend_from_slice(&chunk[..made]);
            if st == ZStatus::StreamEnd {
                break;
            }
            if out.len() >= want {
                return Ok(out);
            }
            if used == 0 && made == 0 {
                // No progress: the input ran out before the end of the stream.
                return Err(gzip_err(EOF_MSG));
            }
        }
        // `_read_eof`: CRC32 and ISIZE, then zero padding.
        let t = r.read_exact(8)?;
        let want_crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        let isize = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
        if want_crc != crc.sum() {
            return Err(gzip_err(format!("CRC check failed {:#x} != {:#x}", want_crc, crc.sum())));
        }
        if isize != (size & 0xffff_ffff) as u32 {
            return Err(gzip_err("Incorrect length of data produced"));
        }
        while r.rest().first() == Some(&0) {
            r.at += 1;
        }
    }
    Ok(out)
}

/// The message of Python's `UnicodeDecodeError` for strict UTF-8.
fn utf8_message(e: &std::string::FromUtf8Error) -> String {
    let bytes = e.as_bytes();
    let u = e.utf8_error();
    let start = u.valid_up_to();
    let (end, reason) = match u.error_len() {
        None => (bytes.len(), "unexpected end of data"),
        Some(n) => {
            let lead = bytes[start];
            let reason = if (0xc2..=0xf4).contains(&lead) { "invalid continuation byte" } else { "invalid start byte" };
            (start + n, reason)
        }
    };
    if end - start == 1 {
        format!("'utf-8' codec can't decode byte {:#04x} in position {start}: {reason}", bytes[start])
    } else {
        format!("'utf-8' codec can't decode bytes in position {start}-{}: {reason}", end - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_limits() {
        let text = "# atomicdb-proof/1\nhello\n";
        assert_eq!(decompress(Some(&compress(text.as_bytes())), MAX_TEXT_BYTES).unwrap(), text);
        assert_eq!(decompress(None, 10).unwrap_err().message, "certificate is empty");
        let big = vec![b'x'; MAX_COMPRESSED_BYTES + 1];
        assert_eq!(decompress(Some(&big), 10).unwrap_err().message, "certificate exceeds the compressed size limit");
    }

    #[test]
    fn python_messages() {
        // test_solve.py::CertificateVerifierTests::test_garbage_is_not_gzip
        let e = decompress(Some(b"not actually gzip at all"), MAX_TEXT_BYTES).unwrap_err();
        assert_eq!(e.message, "certificate is not valid gzip: Not a gzipped file (b'no')");
        let mut two = compress(b"ab");
        two.extend_from_slice(&compress(b"cd"));
        assert_eq!(decompress(Some(&two), 100).unwrap(), "abcd");
        let mut padded = compress(b"ab");
        padded.extend_from_slice(&[0, 0, 0]);
        assert_eq!(decompress(Some(&padded), 100).unwrap(), "ab");
        let mut junk = compress(b"ab");
        junk.extend_from_slice(b"zz");
        assert_eq!(decompress(Some(&junk), 100).unwrap_err().message, "certificate is not valid gzip: Not a gzipped file (b'zz')");
        let full = compress(b"hello world");
        let cut = &full[..full.len() - 3];
        assert_eq!(
            decompress(Some(cut), 100).unwrap_err().message,
            "certificate is not valid gzip: Compressed file ended before the end-of-stream marker was reached"
        );
        let mut bad_crc = compress(b"hello");
        let n = bad_crc.len();
        bad_crc[n - 8] ^= 1;
        assert!(decompress(Some(&bad_crc), 100).unwrap_err().message.starts_with("certificate is not valid gzip: CRC check failed 0x"));
        let e = decompress(Some(&compress(b"a\xffb")), 100).unwrap_err();
        assert_eq!(e.message, "certificate is not valid UTF-8: 'utf-8' codec can't decode byte 0xff in position 1: invalid start byte");
        let e = decompress(Some(&compress(b"ab\xe2\x82")), 100).unwrap_err();
        assert_eq!(e.message, "certificate is not valid UTF-8: 'utf-8' codec can't decode bytes in position 2-3: unexpected end of data");
    }

    #[test]
    fn a_decompression_bomb_is_refused() {
        // test_solve.py::CertificateVerifierTests::test_a_decompression_bomb_is_refused
        let bomb = compress(&vec![b'A'; 16 * 1024 * 1024]);
        let e = decompress(Some(&bomb), 1024).unwrap_err();
        assert!(e.message.contains("uncompressed limit"), "{}", e.message);
    }
}

//! Reader for pg_dump's custom archive format (`pg_dump -Fc`), enough to
//! stream the rows of a table's data block without restoring Postgres.
//!
//! Layout (archive versions 1.14 to 1.16, Postgres 12 to 17; see
//! `pg_backup_archiver.c` and `pg_backup_custom.c`):
//!
//! - header: `PGDMP`, version bytes, int size, offset size, format (1 =
//!   custom), compression, creation time, names;
//! - table of contents: one entry per object with its tag, kind, `COPY`
//!   statement and the offset of its data block (often unset when the dump
//!   was written to a pipe, so the blocks are found by walking them);
//! - data blocks: `[type byte][dump id]` then chunks `[len][bytes]` up to a
//!   zero length; the chunks of a block form one zlib stream (or raw bytes)
//!   of `COPY ... TO STDOUT` text: tab-separated, `\N` for NULL,
//!   backslash escapes.
//!
//! Integers are a sign byte followed by `int size` little-endian bytes.

use crate::export::Cols;
use csv::StringRecord;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

const BLK_DATA: u8 = 1;
const BLK_BLOBS: u8 = 3;
const OFFSET_SET: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Zlib,
}

#[derive(Clone, Debug)]
pub struct TocEntry {
    pub dump_id: i64,
    pub tag: String,
    pub desc: String,
    pub copy_stmt: Option<String>,
    /// Offset of the data block, from the TOC or from `locate`.
    pub offset: Option<u64>,
}

impl TocEntry {
    /// Column names of the `COPY` statement.
    pub fn columns(&self) -> Vec<String> {
        let s = self.copy_stmt.as_deref().unwrap_or("");
        match (s.find('('), s.find(')')) {
            (Some(a), Some(b)) if a < b => s[a + 1..b].split(',').map(|c| c.trim().trim_matches('"').to_string()).collect(),
            _ => Vec::new(),
        }
    }
}

pub struct Archive {
    pub path: PathBuf,
    pub version: (u8, u8, u8),
    int_size: usize,
    pub compression: Compression,
    pub entries: Vec<TocEntry>,
    /// First byte after the table of contents.
    pub data_start: u64,
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn byte(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_int(r: &mut impl Read, int_size: usize) -> io::Result<i64> {
    let sign = byte(r)?;
    let mut b = [0u8; 8];
    r.read_exact(&mut b[..int_size])?;
    let v = u64::from_le_bytes(b) as i64;
    Ok(if sign != 0 { -v } else { v })
}

fn read_str(r: &mut impl Read, int_size: usize) -> io::Result<Option<String>> {
    let n = read_int(r, int_size)?;
    if n < 0 {
        return Ok(None);
    }
    if n > 1 << 30 {
        return Err(bad(format!("string of {n} bytes in the archive header")));
    }
    let mut v = vec![0u8; n as usize];
    r.read_exact(&mut v)?;
    Ok(Some(String::from_utf8_lossy(&v).into_owned()))
}

/// Counts the bytes read through it (the TOC parser needs its end offset).
struct Counted<R> {
    r: R,
    n: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = self.r.read(buf)?;
        self.n += k as u64;
        Ok(k)
    }
}

impl Archive {
    pub fn open(path: &Path) -> io::Result<Archive> {
        let f = File::open(path)?;
        let mut r = Counted { r: BufReader::with_capacity(1 << 20, f), n: 0 };
        let mut magic = [0u8; 5];
        r.read_exact(&mut magic)?;
        if &magic != b"PGDMP" {
            return Err(bad("not a pg_dump custom archive (no PGDMP magic)"));
        }
        let version = (byte(&mut r)?, byte(&mut r)?, byte(&mut r)?);
        let v = |a: u8, b: u8| (version.0, version.1) >= (a, b);
        if !v(1, 14) || v(1, 17) {
            return Err(bad(format!("archive version {}.{}.{} is not supported (1.14 to 1.16)", version.0, version.1, version.2)));
        }
        let int_size = byte(&mut r)? as usize;
        let off_size = byte(&mut r)? as usize;
        if !(1..=8).contains(&int_size) || !(1..=8).contains(&off_size) {
            return Err(bad(format!("int size {int_size}, offset size {off_size}")));
        }
        let format = byte(&mut r)?;
        if format != 1 {
            return Err(bad(format!("archive format {format}, only custom (1) is supported")));
        }
        let compression = if v(1, 15) {
            match byte(&mut r)? {
                0 => Compression::None,
                1 => Compression::Zlib,
                a => return Err(bad(format!("compression algorithm {a} (only none and gzip are supported)"))),
            }
        } else {
            match read_int(&mut r, int_size)? {
                0 => Compression::None,
                _ => Compression::Zlib,
            }
        };
        for _ in 0..7 {
            read_int(&mut r, int_size)?;
        }
        for _ in 0..3 {
            read_str(&mut r, int_size)?;
        }
        let count = read_int(&mut r, int_size)?;
        if !(0..10_000_000).contains(&count) {
            return Err(bad(format!("{count} TOC entries")));
        }
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let dump_id = read_int(&mut r, int_size)?;
            let _had_dumper = read_int(&mut r, int_size)?;
            let _tableoid = read_str(&mut r, int_size)?;
            let _oid = read_str(&mut r, int_size)?;
            let tag = read_str(&mut r, int_size)?.unwrap_or_default();
            let desc = read_str(&mut r, int_size)?.unwrap_or_default();
            let _section = read_int(&mut r, int_size)?;
            let _defn = read_str(&mut r, int_size)?;
            let _drop = read_str(&mut r, int_size)?;
            let copy_stmt = read_str(&mut r, int_size)?;
            let _namespace = read_str(&mut r, int_size)?;
            let _tablespace = read_str(&mut r, int_size)?;
            let _tableam = read_str(&mut r, int_size)?;
            if v(1, 16) {
                let _relkind = read_int(&mut r, int_size)?;
            }
            let _owner = read_str(&mut r, int_size)?;
            let _with_oids = read_str(&mut r, int_size)?;
            while read_str(&mut r, int_size)?.is_some() {}
            let flag = byte(&mut r)?;
            let mut ob = [0u8; 8];
            r.read_exact(&mut ob[..off_size])?;
            let offset = (flag == OFFSET_SET).then(|| u64::from_le_bytes(ob));
            entries.push(TocEntry { dump_id, tag, desc, copy_stmt, offset });
        }
        Ok(Archive { path: path.to_path_buf(), version, int_size, compression, entries, data_start: r.n })
    }

    /// The data entry of table `tag` (e.g. `atomicdb_position`).
    pub fn table(&self, tag: &str) -> Option<&TocEntry> {
        self.entries.iter().find(|e| e.desc == "TABLE DATA" && e.tag == tag)
    }

    /// Fill in missing data offsets by walking the blocks from the end of
    /// the TOC (chunk headers only: the data is skipped, not decompressed).
    /// Stops at the first block that cannot be read (a partial file), so
    /// the tables before it are usable.  Returns the number of blocks found.
    pub fn locate(&mut self) -> io::Result<usize> {
        if self.entries.iter().filter(|e| e.desc == "TABLE DATA").all(|e| e.offset.is_some()) {
            return Ok(self.entries.iter().filter(|e| e.offset.is_some()).count());
        }
        let f = File::open(&self.path)?;
        let len = f.metadata()?.len();
        // A walk of a complete archive is remembered next to it.
        let cache = self.path.with_extension(format!("{}.av2-offsets", self.path.extension().and_then(|e| e.to_str()).unwrap_or("")));
        if let Ok(s) = std::fs::read_to_string(&cache) {
            let mut lines = s.lines();
            if lines.next() == Some(format!("len {len}").as_str()) {
                let mut found = 0usize;
                for l in lines {
                    let mut it = l.split(' ').map(|x| x.parse::<i64>().ok());
                    if let (Some(Some(id)), Some(Some(off))) = (it.next(), it.next())
                        && let Some(e) = self.entries.iter_mut().find(|e| e.dump_id == id)
                    {
                        e.offset = Some(off as u64);
                        found += 1;
                    }
                }
                return Ok(found);
            }
        }
        // Read straight through (skipping by reading, not seeking: a seek per
        // chunk is slow on a spinning disk).
        let mut r = BufReader::with_capacity(8 << 20, f);
        r.seek(SeekFrom::Start(self.data_start))?;
        let mut clean_end = false;
        let mut located: Vec<(i64, u64)> = Vec::new();
        let mut pos = self.data_start;
        let mut found = 0usize;
        let is = self.int_size;
        let walk = |r: &mut BufReader<File>, pos: &mut u64| -> io::Result<()> {
            loop {
                let n = read_int(r, is)?;
                *pos += 1 + is as u64;
                if n == 0 {
                    return Ok(());
                }
                if n < 0 || *pos + n as u64 > len {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk beyond the end of the file"));
                }
                let skipped = io::copy(&mut (&mut *r).take(n as u64), &mut io::sink())?;
                if skipped != n as u64 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk cut short"));
                }
                *pos += n as u64;
            }
        };
        loop {
            let start = pos;
            let t = match byte(&mut r) {
                Ok(t) => t,
                Err(_) => {
                    clean_end = pos == len;
                    break;
                }
            };
            let id = match read_int(&mut r, is) {
                Ok(id) => id,
                Err(_) => break,
            };
            pos += 1 + 1 + is as u64;
            let ok = match t {
                BLK_DATA => walk(&mut r, &mut pos).is_ok(),
                BLK_BLOBS => {
                    let mut ok = true;
                    loop {
                        let oid = match read_int(&mut r, is) {
                            Ok(o) => o,
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        };
                        pos += 1 + is as u64;
                        if oid == 0 {
                            break;
                        }
                        if walk(&mut r, &mut pos).is_err() {
                            ok = false;
                            break;
                        }
                    }
                    ok
                }
                // Not a data block: the end of the data (pg_dump 16 can follow it
                // with a second copy of the TOC, which starts with a zero byte).
                _ if found > 0 => {
                    clean_end = true;
                    break;
                }
                _ => return Err(bad(format!("unknown block type {t} at offset {start}"))),
            };
            if let Some(e) = self.entries.iter_mut().find(|e| e.dump_id == id) {
                e.offset = Some(start);
            }
            if !ok {
                break;
            }
            located.push((id, start));
            found += 1;
        }
        if clean_end {
            let mut s = format!("len {len}\n");
            for (id, off) in &located {
                s.push_str(&format!("{id} {off}\n"));
            }
            let _ = std::fs::write(&cache, s);
        }
        Ok(found)
    }

    /// Stream the rows of table `tag`.  `locate` must have found its block.
    /// Decompression runs on a thread of its own.
    pub fn rows(&self, tag: &str) -> io::Result<TableRows> {
        let e = self.table(tag).ok_or_else(|| bad(format!("no data for table {tag} in the archive")))?;
        let off = e.offset.ok_or_else(|| bad(format!("data block of {tag} not located (partial file?)")))?;
        let mut f = BufReader::with_capacity(4 << 20, File::open(&self.path)?);
        f.seek(SeekFrom::Start(off))?;
        let t = byte(&mut f)?;
        let id = read_int(&mut f, self.int_size)?;
        if t != BLK_DATA || id != e.dump_id {
            return Err(bad(format!("block at {off}: type {t}, id {id}; expected data of {}", e.dump_id)));
        }
        let chunks = Chunks { r: f, left: 0, done: false, int_size: self.int_size };
        let comp = self.compression;
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(4);
        let th = std::thread::spawn(move || {
            let mut src: Box<dyn Read> = match comp {
                Compression::Zlib => Box::new(flate2::read::ZlibDecoder::new(chunks)),
                Compression::None => Box::new(chunks),
            };
            loop {
                let mut buf = vec![0u8; 4 << 20];
                let mut n = 0;
                while n < buf.len() {
                    match src.read(&mut buf[n..]) {
                        Ok(0) => break,
                        Ok(k) => n += k,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    }
                }
                if n == 0 {
                    return;
                }
                buf.truncate(n);
                if tx.send(Ok(buf)).is_err() {
                    return;
                }
            }
        });
        Ok(TableRows {
            cols: e.columns(),
            rx,
            th: Some(th),
            buf: Vec::new(),
            pos: 0,
            eof: false,
            scratch: Vec::new(),
            rows: 0,
            blank: 0,
            bytes: 0,
        })
    }
}

/// The compressed bytes of one data block: its chunks, concatenated.
struct Chunks {
    r: BufReader<File>,
    left: u64,
    done: bool,
    int_size: usize,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.left == 0 {
            if self.done {
                return Ok(0);
            }
            let n = read_int(&mut self.r, self.int_size)?;
            if n < 0 {
                return Err(bad(format!("negative chunk length {n}")));
            }
            if n == 0 {
                self.done = true;
                return Ok(0);
            }
            self.left = n as u64;
        }
        let k = (buf.len() as u64).min(self.left) as usize;
        let got = self.r.read(&mut buf[..k])?;
        if got == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "data block cut short"));
        }
        self.left -= got as u64;
        Ok(got)
    }
}

/// Rows of one table, as raw `COPY` text lines or as decoded records.
pub struct TableRows {
    cols: Vec<String>,
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    th: Option<JoinHandle<()>>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    scratch: Vec<u8>,
    pub rows: u64,
    /// Blank lines skipped.
    pub blank: u64,
    /// Decompressed bytes consumed.
    pub bytes: u64,
}

impl TableRows {
    pub fn columns(&self) -> &[String] {
        &self.cols
    }

    /// A column map in the shape of the CSV export's header.
    pub fn cols(&self) -> Cols {
        Cols::new(&StringRecord::from(self.cols.clone()))
    }

    /// The next line, without its newline; `None` at the end of the data.
    pub fn next_line(&mut self) -> io::Result<Option<&[u8]>> {
        Ok(self.next_range()?.map(|(s, e)| &self.buf[s..e]))
    }

    fn next_range(&mut self) -> io::Result<Option<(usize, usize)>> {
        loop {
            if let Some(i) = memchr(b'\n', &self.buf[self.pos..]) {
                let s = self.pos;
                self.pos += i + 1;
                if &self.buf[s..s + i] == b"\\." {
                    continue;
                }
                if i == 0 {
                    // A blank line is no row of a multi-column table.
                    self.blank += 1;
                    continue;
                }
                self.rows += 1;
                self.bytes += i as u64 + 1;
                return Ok(Some((s, s + i)));
            }
            if self.eof {
                if self.pos < self.buf.len() {
                    // A last line without a newline.
                    let (s, e) = (self.pos, self.buf.len());
                    self.pos = e;
                    if &self.buf[s..e] == b"\\." {
                        return Ok(None);
                    }
                    self.rows += 1;
                    self.bytes += (e - s) as u64;
                    return Ok(Some((s, e)));
                }
                return Ok(None);
            }
            match self.rx.recv() {
                Ok(Ok(next)) => {
                    self.buf.drain(..self.pos);
                    self.pos = 0;
                    if self.buf.is_empty() {
                        self.buf = next;
                    } else {
                        self.buf.extend_from_slice(&next);
                    }
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    self.eof = true;
                    if let Some(t) = self.th.take() {
                        t.join().map_err(|_| bad("decompression thread panicked"))?;
                    }
                }
            }
        }
    }

    /// The next row decoded into `rec` (NULL becomes an empty field, as in
    /// the CSV export).  Returns false at the end of the data.
    pub fn next_record(&mut self, rec: &mut StringRecord) -> io::Result<bool> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let r = match self.next_line()? {
            None => Ok(false),
            Some(line) => decode_line(line, rec, &mut scratch).map(|_| true),
        };
        self.scratch = scratch;
        r
    }
}

impl Drop for TableRows {
    fn drop(&mut self) {
        // Unblock and stop the decompression thread.
        let (_tx, rx) = mpsc::sync_channel(1);
        drop(std::mem::replace(&mut self.rx, rx));
        if let Some(t) = self.th.take() {
            let _ = t.join();
        }
    }
}

#[inline]
fn memchr(b: u8, s: &[u8]) -> Option<usize> {
    s.iter().position(|&c| c == b)
}

/// The first field of a `COPY` line, raw (keys need no unescaping).
#[inline]
pub fn first_field(line: &[u8]) -> &[u8] {
    match memchr(b'\t', line) {
        Some(i) => &line[..i],
        None => line,
    }
}

/// Decode one `COPY` text line into `rec`.
pub fn decode_line(line: &[u8], rec: &mut StringRecord, scratch: &mut Vec<u8>) -> io::Result<()> {
    rec.clear();
    for f in line.split(|&c| c == b'\t') {
        if f == b"\\N" {
            rec.push_field("");
            continue;
        }
        let bytes: &[u8] = if memchr(b'\\', f).is_none() {
            f
        } else {
            unescape(f, scratch)?;
            scratch
        };
        rec.push_field(std::str::from_utf8(bytes).map_err(|e| bad(format!("field not UTF-8: {e}")))?);
    }
    Ok(())
}

/// `COPY` text escapes: `\b \f \n \r \t \v \\`, octal `\NNN`, hex `\xHH`;
/// any other escaped character stands for itself.
pub fn unescape(f: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
    out.clear();
    let mut i = 0;
    while i < f.len() {
        let c = f[i];
        if c != b'\\' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&e) = f.get(i) else { return Err(bad("trailing backslash in COPY data")) };
        i += 1;
        match e {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut v = (e - b'0') as u32;
                for _ in 0..2 {
                    match f.get(i) {
                        Some(&d @ b'0'..=b'7') => {
                            v = v * 8 + (d - b'0') as u32;
                            i += 1;
                        }
                        _ => break,
                    }
                }
                out.push(v as u8);
            }
            b'x' => {
                let hex = |d: u8| (d as char).to_digit(16);
                match f.get(i).and_then(|&d| hex(d)) {
                    Some(h) => {
                        i += 1;
                        let mut v = h;
                        if let Some(l) = f.get(i).and_then(|&d| hex(d)) {
                            v = v * 16 + l;
                            i += 1;
                        }
                        out.push(v as u8);
                    }
                    None => out.push(b'x'),
                }
            }
            other => out.push(other),
        }
    }
    Ok(())
}

fn put_int(v: i64, out: &mut Vec<u8>) {
    out.push((v < 0) as u8);
    out.extend_from_slice(&(v.unsigned_abs() as u32).to_le_bytes());
}
fn put_str(v: Option<&str>, out: &mut Vec<u8>) {
    match v {
        None => put_int(-1, out),
        Some(t) => {
            put_int(t.len() as i64, out);
            out.extend_from_slice(t.as_bytes());
        }
    }
}

/// Write a minimal archive in the layout pg_dump 16 uses when it writes to a
/// pipe (no data offsets, 7-byte chunks): one data block per
/// (table, comma-separated columns, COPY text).  For fixtures and tests.
pub fn write_archive(tables: &[(&str, &str, &str)], compress: bool) -> Vec<u8> {
    use std::io::Write;
    let mut b = b"PGDMP".to_vec();
    b.extend_from_slice(&[1, 15, 0, 4, 8, 1, compress as u8]);
    for v in [0, 0, 12, 28, 10, 126, 0] {
        put_int(v, &mut b);
    }
    for t in ["atomicdb", "16.15", "16.15"] {
        put_str(Some(t), &mut b);
    }
    put_int(tables.len() as i64 + 1, &mut b);
    // A schema entry without data, then one data entry per table.
    let entry = |b: &mut Vec<u8>, id: i64, tag: &str, desc: &str, copy: Option<&str>| {
        put_int(id, b);
        put_int(1, b);
        put_str(Some("0"), b);
        put_str(Some("0"), b);
        put_str(Some(tag), b);
        put_str(Some(desc), b);
        put_int(2, b);
        put_str(Some(""), b);
        put_str(Some(""), b);
        put_str(copy, b);
        put_str(Some("public"), b);
        put_str(Some(""), b);
        put_str(Some(""), b);
        put_str(Some("owner"), b);
        put_str(Some("false"), b);
        put_str(Some("1"), b);
        put_str(None, b);
        b.push(1);
        b.extend_from_slice(&[0u8; 8]);
    };
    entry(&mut b, 1, "public", "SCHEMA", None);
    for (i, (tag, cols, _)) in tables.iter().enumerate() {
        let copy = format!("COPY public.{tag} ({cols}) FROM stdin;\n");
        entry(&mut b, 10 + i as i64, tag, "TABLE DATA", Some(&copy));
    }
    for (i, (_, _, data)) in tables.iter().enumerate() {
        b.push(BLK_DATA);
        put_int(10 + i as i64, &mut b);
        let payload = if compress {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(data.as_bytes()).unwrap();
            z.finish().unwrap()
        } else {
            data.as_bytes().to_vec()
        };
        for c in payload.chunks(7) {
            put_int(c.len() as i64, &mut b);
            b.extend_from_slice(c);
        }
        put_int(0, &mut b);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tables_from_an_archive() {
        for compress in [false, true] {
            let bytes = write_archive(
                &[
                    ("atomicdb_edge", "id, move_uci, child_id, parent_id", "1\te2e4\tcc\tpp\n2\td2d4\tdd\tpp\n"),
                    ("atomicdb_position", "key, fen, won_line", "pp\tf1\t\\N\ncc\ttab\\there\tx\\\\y\n"),
                ],
                compress,
            );
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("a.dump");
            std::fs::write(&p, &bytes).unwrap();
            let mut a = Archive::open(&p).unwrap();
            assert_eq!(a.compression, if compress { Compression::Zlib } else { Compression::None });
            assert_eq!(a.locate().unwrap(), 2);
            let mut t = a.rows("atomicdb_position").unwrap();
            assert_eq!(t.columns(), ["key", "fen", "won_line"]);
            let c = t.cols();
            let mut rec = StringRecord::new();
            assert!(t.next_record(&mut rec).unwrap());
            assert_eq!((c.get(&rec, "key"), c.get(&rec, "won_line")), (Some("pp"), Some("")));
            assert!(t.next_record(&mut rec).unwrap());
            assert_eq!((c.get(&rec, "fen"), c.get(&rec, "won_line")), (Some("tab\there"), Some("x\\y")));
            assert!(!t.next_record(&mut rec).unwrap());
            let mut e = a.rows("atomicdb_edge").unwrap();
            let mut keys = Vec::new();
            while let Some(l) = e.next_line().unwrap() {
                keys.push(String::from_utf8(first_field(l).to_vec()).unwrap());
            }
            assert_eq!(keys, ["1", "2"]);
            // A file cut inside the second block: the first stays readable.
            std::fs::write(&p, &bytes[..bytes.len() - 10]).unwrap();
            let mut a = Archive::open(&p).unwrap();
            assert_eq!(a.locate().unwrap(), 1);
            assert!(a.rows("atomicdb_edge").is_ok());
        }
    }

    #[test]
    fn unescapes_copy_text() {
        let mut out = Vec::new();
        unescape(b"a\\tb\\nc\\\\d\\101\\x41\\q", &mut out).unwrap();
        assert_eq!(out, b"a\tb\nc\\dAAq");
        assert!(unescape(b"bad\\", &mut out).is_err());
    }
}

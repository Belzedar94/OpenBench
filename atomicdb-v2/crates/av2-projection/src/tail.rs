//! Reading the log from a sequence number on, while the writer appends to it
//! and the checkpointer moves closed segments into `archive/`.
//!
//! `<store>/log/<first>.seg` holds the live segments, `<store>/archive/
//! <first>.seg.zst` the released ones (same frames, facts only).  The tail
//! keeps a cursor (segment, byte offset, next sequence number) so that
//! polling the active segment reads only what was appended since the last
//! poll.  When the cursor's file goes away (archived, recycled) it falls
//! back to a fresh scan of both directories from the next sequence number.
//!
//! A frame that is cut short or fails its CRC at the end of the active
//! segment is "not written yet": the tail stops there and retries at the
//! next poll.  Frames are delivered strictly in sequence; a hole (a frame
//! the projection needs that neither directory holds any more, e.g. a store
//! configured to delete released segments) is an error: rebuild.

use av2_store::log::{self, FRAME_HEADER, MAX_FRAME};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum TailError {
    Io(io::Error),
    /// The next frame the projection needs is not in the log any more.
    Gap {
        want: u64,
        oldest: Option<u64>,
    },
    /// Sequence numbers jump inside the log.
    OutOfOrder {
        want: u64,
        got: u64,
        path: PathBuf,
    },
    Corrupt(String),
}

impl std::fmt::Display for TailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TailError::Io(e) => write!(f, "I/O: {e}"),
            TailError::Gap { want, oldest } => {
                write!(f, "frame {want} is not in log/ or archive/ any more (oldest held: {oldest:?}): rebuild the projection")
            }
            TailError::OutOfOrder { want, got, path } => write!(f, "expected frame {want}, found {got} in {}", path.display()),
            TailError::Corrupt(s) => write!(f, "corrupt log: {s}"),
        }
    }
}
impl std::error::Error for TailError {}
impl From<io::Error> for TailError {
    fn from(e: io::Error) -> Self {
        TailError::Io(e)
    }
}

#[derive(Clone, Debug)]
struct Cursor {
    path: PathBuf,
    offset: u64,
    next_seq: u64,
}

/// A segment file in `log/` or `archive/`.
#[derive(Clone, Debug)]
struct SegFile {
    first: u64,
    path: PathBuf,
    archived: bool,
}

pub struct LogTail {
    store: PathBuf,
    archive: PathBuf,
    cursor: Option<Cursor>,
    /// Deliver the redo records instead of the facts.
    redo: bool,
    /// Bytes of segment data read (for the benchmark).
    pub bytes_read: u64,
}

impl LogTail {
    /// Tail `<store>/log` and `<store>/archive` (the store's default,
    /// `Archive::Facts`).
    pub fn new(store_dir: &Path) -> LogTail {
        LogTail::with_archive(store_dir, &store_dir.join("archive"))
    }

    /// A store configured with `Archive::FactsIn(dir)`.
    pub fn with_archive(store_dir: &Path, archive_dir: &Path) -> LogTail {
        LogTail { store: store_dir.to_path_buf(), archive: archive_dir.to_path_buf(), cursor: None, redo: false, bytes_read: 0 }
    }

    /// The redo records of the live segments (the archive keeps none): the
    /// callback gets them in place of the facts.
    pub fn redo(store_dir: &Path) -> LogTail {
        LogTail { redo: true, ..LogTail::with_archive(store_dir, &store_dir.join("no-archive")) }
    }

    fn segments(&self) -> io::Result<Vec<SegFile>> {
        let mut all: Vec<SegFile> = Vec::new();
        for (dir, archived) in [(self.archive.clone(), true), (self.store.join("log"), false)] {
            if !dir.is_dir() {
                continue;
            }
            for s in log::scan(&dir)? {
                all.push(SegFile { first: s.first, path: s.path, archived });
            }
        }
        // The same segment in both places (archived, not yet removed from
        // log/): keep the live copy, which may hold more frames.
        all.sort_by_key(|s| (s.first, s.archived));
        all.dedup_by_key(|s| s.first);
        Ok(all)
    }

    /// Deliver every frame with a sequence number in `(after, upto]`, in
    /// order, at most `max` of them: `f(seq, facts)`.  Returns how many were
    /// delivered.  `f` returning an error stops the read (the cursor is not
    /// advanced past the frame that failed).
    pub fn read<E: From<TailError>>(
        &mut self,
        after: u64,
        upto: u64,
        max: usize,
        mut f: impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<usize, E> {
        if upto <= after || max == 0 {
            return Ok(0);
        }
        let mut delivered = 0usize;
        let mut want = after + 1;
        // Fast path: continue the active segment where the last poll stopped.
        if let Some(c) = self.cursor.clone()
            && c.next_seq == want
        {
            match self.read_plain(&c.path, c.offset, &mut want, upto, max, &mut delivered, &mut f) {
                Ok(true) => return Ok(delivered),
                Ok(false) => {}
                Err(ReadErr::Gone) => self.cursor = None,
                Err(ReadErr::Tail(e)) => return Err(e.into()),
                Err(ReadErr::Cb(e)) => return Err(e),
            }
        }
        // Slow path: scan, then read from the segment that holds `want` on.
        for _attempt in 0..3 {
            let segs = self.segments().map_err(TailError::from)?;
            let Some(start) = segs.iter().rposition(|s| s.first <= want) else {
                if segs.is_empty() || delivered > 0 {
                    return Ok(delivered);
                }
                return Err(TailError::Gap { want, oldest: segs.first().map(|s| s.first) }.into());
            };
            let mut restart = false;
            for (i, s) in segs.iter().enumerate().skip(start) {
                if delivered >= max || want > upto {
                    return Ok(delivered);
                }
                // A later segment starting after `want` means a hole.
                if i > start && s.first > want {
                    return Err(TailError::Gap { want, oldest: segs.first().map(|s| s.first) }.into());
                }
                let r = if s.archived {
                    self.read_archived(&s.path, &mut want, upto, max, &mut delivered, &mut f)
                } else {
                    self.read_plain(&s.path, 0, &mut want, upto, max, &mut delivered, &mut f)
                };
                match r {
                    Ok(true) => return Ok(delivered),
                    Ok(false) => {}
                    Err(ReadErr::Gone) => {
                        restart = true;
                        break;
                    }
                    Err(ReadErr::Tail(e)) => return Err(e.into()),
                    Err(ReadErr::Cb(e)) => return Err(e),
                }
            }
            if !restart {
                return Ok(delivered);
            }
        }
        Ok(delivered)
    }

    /// Frames of a live segment from byte `offset`.  `Ok(true)`: stopped
    /// because `max`/`upto` was reached or the written part ended in this
    /// (active) segment; `Ok(false)`: this segment is complete, go on.
    #[allow(clippy::too_many_arguments)]
    fn read_plain<E>(
        &mut self,
        path: &Path,
        offset: u64,
        want: &mut u64,
        upto: u64,
        max: usize,
        delivered: &mut usize,
        f: &mut impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<bool, ReadErr<E>> {
        let mut file = match File::open(path) {
            Ok(x) => x,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ReadErr::Gone),
            Err(e) => return Err(ReadErr::Tail(e.into())),
        };
        let flen = file.metadata().map_err(|e| ReadErr::Tail(e.into()))?.len();
        let mut pos = offset;
        file.seek(SeekFrom::Start(pos)).map_err(|e| ReadErr::Tail(e.into()))?;
        let mut rd = io::BufReader::with_capacity(1 << 20, file);
        let mut hdr = [0u8; FRAME_HEADER];
        let mut body = Vec::new();
        loop {
            if *delivered >= max || *want > upto {
                self.cursor = Some(Cursor { path: path.to_path_buf(), offset: pos, next_seq: *want });
                return Ok(true);
            }
            if pos + FRAME_HEADER as u64 > flen || read_full(&mut rd, &mut hdr).map_err(|e| ReadErr::Tail(e.into()))? < FRAME_HEADER {
                // End of the file as written so far.
                self.cursor = Some(Cursor { path: path.to_path_buf(), offset: pos, next_seq: *want });
                return Ok(self.is_last_live(path));
            }
            let len = u32::from_le_bytes(hdr[..4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(hdr[4..].try_into().unwrap());
            if len == 0 && crc == 0 {
                self.cursor = Some(Cursor { path: path.to_path_buf(), offset: pos, next_seq: *want });
                return Ok(self.is_last_live(path));
            }
            if !(12..=MAX_FRAME).contains(&len) {
                self.cursor = Some(Cursor { path: path.to_path_buf(), offset: pos, next_seq: *want });
                return Ok(true);
            }
            body.resize(len, 0);
            if read_full(&mut rd, &mut body).map_err(|e| ReadErr::Tail(e.into()))? < len || crc32(&body) != crc {
                // Being written (or torn): retry at the next poll.
                self.cursor = Some(Cursor { path: path.to_path_buf(), offset: pos, next_seq: *want });
                return Ok(true);
            }
            self.bytes_read += (FRAME_HEADER + len) as u64;
            let fr =
                log::parse_body(&body).ok_or_else(|| ReadErr::Tail(TailError::Corrupt(format!("bad frame body in {}", path.display()))))?;
            let next_pos = pos + (FRAME_HEADER + len) as u64;
            if fr.seq < *want {
                pos = next_pos;
                continue;
            }
            if fr.seq != *want {
                return Err(ReadErr::Tail(TailError::OutOfOrder { want: *want, got: fr.seq, path: path.to_path_buf() }));
            }
            f(fr.seq, if self.redo { fr.redo } else { fr.facts }).map_err(ReadErr::Cb)?;
            *delivered += 1;
            *want += 1;
            pos = next_pos;
        }
    }

    /// Is `path` the newest live segment (the one the writer appends to)?
    fn is_last_live(&self, path: &Path) -> bool {
        let dir = self.store.join("log");
        match log::scan(&dir) {
            Ok(v) => v.last().map(|s| s.path == path).unwrap_or(true),
            Err(_) => true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read_archived<E>(
        &mut self,
        path: &Path,
        want: &mut u64,
        upto: u64,
        max: usize,
        delivered: &mut usize,
        f: &mut impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<bool, ReadErr<E>> {
        let r = match log::read_segment(path) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ReadErr::Gone),
            Err(e) => return Err(ReadErr::Tail(e.into())),
        };
        self.bytes_read += r.end as u64;
        for &(at, len) in &r.frames {
            if *delivered >= max || *want > upto {
                return Ok(true);
            }
            let fr = log::parse_body(&r.data[at..at + len])
                .ok_or_else(|| ReadErr::Tail(TailError::Corrupt(format!("bad frame body in {}", path.display()))))?;
            if fr.seq < *want {
                continue;
            }
            if fr.seq != *want {
                return Err(ReadErr::Tail(TailError::OutOfOrder { want: *want, got: fr.seq, path: path.to_path_buf() }));
            }
            f(fr.seq, fr.facts).map_err(ReadErr::Cb)?;
            *delivered += 1;
            *want += 1;
        }
        self.cursor = None;
        Ok(false)
    }
}

enum ReadErr<E> {
    Gone,
    Tail(TailError),
    Cb(E),
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn crc32(b: &[u8]) -> u32 {
    crc32fast::hash(b)
}

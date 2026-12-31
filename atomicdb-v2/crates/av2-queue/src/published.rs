//! A value one thread replaces and many threads read.
//!
//! The writer thread publishes the queue copy after its commits.  While the
//! copy was behind a plain `RwLock`, a page kept the lock for as long as it
//! read positions from the disk, up to several seconds, and the writer, and
//! behind it every other page, waited for that page (30-Dec-2026: 5 of 80
//! seconds, 2.3 s at once).  Here a reader takes a handle to the value and
//! lets the lock go; the value is freed with its last handle.

use std::sync::{Arc, PoisonError, RwLock};

#[derive(Default)]
pub struct Published<T>(RwLock<Arc<T>>);

impl<T> Published<T> {
    pub fn new(value: T) -> Published<T> {
        Published(RwLock::new(Arc::new(value)))
    }

    /// The value now.  A result like `RwLock::read`'s.
    pub fn read(&self) -> Result<Arc<T>, PoisonError<Arc<T>>> {
        match self.0.read() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(PoisonError::new(e.into_inner().clone())),
        }
    }

    /// Put `value` in its place, for the readers that come next.
    pub fn set(&self, value: T) {
        let next = Arc::new(value);
        let mut now = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let before = std::mem::replace(&mut *now, next);
        // The lock first: freeing the old value takes longer than the swap.
        drop(now);
        drop(before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that keeps its value does not stop the next one: `set` would
    /// wait here for ever with the value itself behind the lock.
    #[test]
    fn a_slow_reader_stops_nobody() {
        let p = Published::new(1);
        let slow = p.read().unwrap();
        p.set(2);
        assert_eq!((*slow, *p.read().unwrap()), (1, 2));
        let old = Arc::downgrade(&slow);
        drop(slow);
        assert!(old.upgrade().is_none(), "freed with its last reader");
    }
}

//! Copy-on-write containers for the queue's large collections.
//!
//! The writer publishes a read copy of [`QueueState`](crate::QueueState)
//! after commits (the API's and the website's `QueueCopy`).  With millions of
//! retained COMPLETED rows, a plain `BTreeMap` clone of the rows and their
//! indexes cost the writer about a second per copy (perf, 8-Dec-2026).
//!
//! These containers split a collection into shards held behind `Arc`: a
//! clone copies the shard handles only, and the first write to a shard after
//! a clone copies that one shard (`Arc::make_mut`).  Lookups, iteration
//! order and every answer stay those of the `BTreeMap` / `HashMap` they
//! replace:
//!
//! - [`ShardedMap`] / [`ShardedSet`]: ordered, sharded by a monotone function
//!   of the key ([`ShardKey`]), so walking the shards in order and each
//!   shard in order is the key order (`iter`, `values`, `range`).
//! - [`BucketMap`]: unordered (a `HashMap` replacement, no iteration),
//!   sharded by a hash of the key, for keys that are not dense.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::ops::{Bound, Index, RangeBounds};
use std::sync::Arc;

/// Shard of an ordered key: must be monotone (`a <= b` implies
/// `a.shard(s) <= b.shard(s)`), so the shard order is the key order.
pub trait ShardKey: Ord + Clone {
    fn shard(&self, shift: u32) -> u64;
}

impl ShardKey for u64 {
    fn shard(&self, shift: u32) -> u64 {
        self >> shift
    }
}

/// `(Ms, id)` (the `served` index): sharded by time.  The arithmetic shift
/// is monotone on `i64`, and flipping the sign bit maps `i64` order onto
/// `u64` order.
impl ShardKey for (i64, u64) {
    fn shard(&self, shift: u32) -> u64 {
        ((self.0 >> shift) as u64) ^ (1 << 63)
    }
}

/// An ordered map split into `Arc` shards of `2^SHIFT` consecutive shard
/// keys: same answers as a `BTreeMap<K, V>`, O(shards) clone.
pub struct ShardedMap<K, V, const SHIFT: u32> {
    shards: BTreeMap<u64, Arc<BTreeMap<K, V>>>,
    len: usize,
}

impl<K, V, const SHIFT: u32> Clone for ShardedMap<K, V, SHIFT> {
    fn clone(&self) -> Self {
        ShardedMap { shards: self.shards.clone(), len: self.len }
    }
}

impl<K, V, const SHIFT: u32> Default for ShardedMap<K, V, SHIFT> {
    fn default() -> Self {
        ShardedMap { shards: BTreeMap::new(), len: 0 }
    }
}

impl<K: fmt::Debug, V: fmt::Debug, const SHIFT: u32> fmt::Debug for ShardedMap<K, V, SHIFT> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.shards.values().flat_map(|m| m.iter())).finish()
    }
}

impl<K: ShardKey, V: Clone, const SHIFT: u32> ShardedMap<K, V, SHIFT> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        self.shards.get(&k.shard(SHIFT)).and_then(|m| m.get(k))
    }

    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }

    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        let m = Arc::make_mut(self.shards.entry(k.shard(SHIFT)).or_default());
        let old = m.insert(k, v);
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    pub fn remove(&mut self, k: &K) -> Option<V> {
        let s = k.shard(SHIFT);
        let shard = self.shards.get_mut(&s)?;
        // A miss must not copy a shared shard.
        if !shard.contains_key(k) {
            return None;
        }
        let m = Arc::make_mut(shard);
        let v = m.remove(k);
        if m.is_empty() {
            self.shards.remove(&s);
        }
        self.len -= 1;
        v
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&K, &V)> + '_ {
        self.shards.values().flat_map(|m| m.iter())
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> + '_ {
        self.shards.values().flat_map(|m| m.keys())
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> + '_ {
        self.shards.values().flat_map(|m| m.values())
    }

    /// `BTreeMap::range`: the entries inside `r`, in key order.
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl DoubleEndedIterator<Item = (&K, &V)> + '_ {
        let (start, end) = (r.start_bound().cloned(), r.end_bound().cloned());
        let lo = match &start {
            Bound::Included(k) | Bound::Excluded(k) => k.shard(SHIFT),
            Bound::Unbounded => 0,
        };
        let hi = match &end {
            Bound::Included(k) | Bound::Excluded(k) => k.shard(SHIFT),
            Bound::Unbounded => u64::MAX,
        };
        // Only the shards the range can touch (an inverted range panics, as
        // in `BTreeMap::range`).
        self.shards.range(lo..=hi).flat_map(move |(_, m)| m.range((start.clone(), end.clone())))
    }

    /// Number of shards (tests and benchmarks).
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Shards held by both maps (tests and benchmarks: how much a clone
    /// still shares after writes).
    pub fn shared_shards(&self, other: &Self) -> usize {
        self.shards.iter().filter(|(s, m)| other.shards.get(s).is_some_and(|o| Arc::ptr_eq(m, o))).count()
    }
}

/// Equal contents (the shard layout is a function of the keys).
impl<K: ShardKey, V: Clone + PartialEq, const SHIFT: u32> PartialEq for ShardedMap<K, V, SHIFT> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl<K: ShardKey, V: Clone, const SHIFT: u32> Index<&K> for ShardedMap<K, V, SHIFT> {
    type Output = V;
    fn index(&self, k: &K) -> &V {
        self.get(k).expect("key not found")
    }
}

impl<K: ShardKey, V: Clone, const SHIFT: u32> FromIterator<(K, V)> for ShardedMap<K, V, SHIFT> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(it: I) -> Self {
        let mut m = ShardedMap::default();
        for (k, v) in it {
            m.insert(k, v);
        }
        m
    }
}

/// An ordered set over [`ShardedMap`]: same answers as a `BTreeSet<K>`.
pub struct ShardedSet<K, const SHIFT: u32>(ShardedMap<K, (), SHIFT>);

impl<K, const SHIFT: u32> Clone for ShardedSet<K, SHIFT> {
    fn clone(&self) -> Self {
        ShardedSet(self.0.clone())
    }
}

impl<K, const SHIFT: u32> Default for ShardedSet<K, SHIFT> {
    fn default() -> Self {
        ShardedSet(ShardedMap::default())
    }
}

impl<K: fmt::Debug, const SHIFT: u32> fmt::Debug for ShardedSet<K, SHIFT> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.shards.values().flat_map(|m| m.keys())).finish()
    }
}

impl<K: ShardKey, const SHIFT: u32> PartialEq for ShardedSet<K, SHIFT> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: ShardKey, const SHIFT: u32> ShardedSet<K, SHIFT> {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn contains(&self, k: &K) -> bool {
        self.0.contains_key(k)
    }
    /// `BTreeSet::insert`: true when the value was not there.
    pub fn insert(&mut self, k: K) -> bool {
        self.0.insert(k, ()).is_none()
    }
    /// `BTreeSet::remove`: true when the value was there.
    pub fn remove(&mut self, k: &K) -> bool {
        self.0.remove(k).is_some()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &K> + '_ {
        self.0.keys()
    }
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl DoubleEndedIterator<Item = &K> + '_ {
        self.0.range(r).map(|(k, _)| k)
    }
    pub fn shard_count(&self) -> usize {
        self.0.shard_count()
    }
    pub fn shared_shards(&self, other: &Self) -> usize {
        self.0.shared_shards(&other.0)
    }
}

/// Bucket of a key for [`BucketMap`]: any fixed function (a hash).
pub trait BucketKey: Hash + Eq + Clone {
    fn bucket(&self, bits: u32) -> u32;
}

fn mix(x: u64, bits: u32) -> u32 {
    (x.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as u32
}

impl BucketKey for u64 {
    fn bucket(&self, bits: u32) -> u32 {
        mix(*self, bits)
    }
}

/// `(pos, generation)` (the slot index): every generation of a position in
/// the position's bucket.
impl BucketKey for (u64, i32) {
    fn bucket(&self, bits: u32) -> u32 {
        mix(self.0, bits)
    }
}

/// `(backlog, position)` (the lists' unique key): by position.
impl BucketKey for (String, u64) {
    fn bucket(&self, bits: u32) -> u32 {
        mix(self.1, bits)
    }
}

/// The hasher inside a bucket: the keys are the server's own integers
/// (positions, generations), so a multiply-fold mix is enough and much
/// cheaper than SipHash (the bucket's extra indirection is paid back).
/// Nothing iterates a bucket, so the hasher changes no answer.
#[derive(Default, Clone, Copy)]
pub struct MixHasher(u64);

impl MixHasher {
    fn add(&mut self, v: u64) {
        let r = ((self.0 ^ v) as u128).wrapping_mul(0xA076_1D64_78BD_642F);
        self.0 = (r as u64) ^ ((r >> 64) as u64);
    }
}

impl Hasher for MixHasher {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut b = [0u8; 8];
            b[..c.len()].copy_from_slice(c);
            self.add(u64::from_le_bytes(b));
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
    fn write_u32(&mut self, v: u32) {
        self.add(v as u64);
    }
    fn write_usize(&mut self, v: usize) {
        self.add(v as u64);
    }
    fn finish(&self) -> u64 {
        let r = (self.0 as u128).wrapping_mul(0xE703_7ED1_A0B4_28DB);
        (r as u64) ^ ((r >> 64) as u64)
    }
}

type Bucket<K, V> = HashMap<K, V, BuildHasherDefault<MixHasher>>;

/// A `HashMap<K, V>` split into `Arc` buckets by a hash of the key,
/// indexed directly: O(buckets) clone, one extra indirection per lookup.
/// The bucket count doubles with the map (about `GROW_AT` entries per
/// bucket) up to `2^BITS`.  No iteration (its users never iterate).
pub struct BucketMap<K, V, const BITS: u32> {
    /// Empty, or `2^bits` slots.
    buckets: Vec<Option<Arc<Bucket<K, V>>>>,
    bits: u32,
    len: usize,
}

/// Entries per bucket before the bucket count doubles.
const GROW_AT: usize = 128;
/// Bucket bits of a map's first insert.
const FIRST_BITS: u32 = 4;

impl<K, V, const BITS: u32> Clone for BucketMap<K, V, BITS> {
    fn clone(&self) -> Self {
        BucketMap { buckets: self.buckets.clone(), bits: self.bits, len: self.len }
    }
}

impl<K, V, const BITS: u32> Default for BucketMap<K, V, BITS> {
    fn default() -> Self {
        BucketMap { buckets: Vec::new(), bits: 0, len: 0 }
    }
}

impl<K: fmt::Debug, V: fmt::Debug, const BITS: u32> fmt::Debug for BucketMap<K, V, BITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.buckets.iter().flatten().flat_map(|m| m.iter())).finish()
    }
}

/// Equal contents, as for `HashMap`.
impl<K: BucketKey, V: Clone + PartialEq, const BITS: u32> PartialEq for BucketMap<K, V, BITS> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.buckets.iter().flatten().flat_map(|m| m.iter()).all(|(k, v)| other.get(k) == Some(v))
    }
}

impl<K: BucketKey, V: Clone, const BITS: u32> BucketMap<K, V, BITS> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn slot(&self, k: &K) -> Option<&Arc<Bucket<K, V>>> {
        if self.bits == 0 {
            return None;
        }
        self.buckets[k.bucket(self.bits) as usize].as_ref()
    }

    /// The bucket of `k` for a write (made unique: copied if shared).
    fn slot_mut(&mut self, k: &K) -> &mut Bucket<K, V> {
        if self.bits == 0 {
            self.bits = FIRST_BITS.min(BITS);
            self.buckets.resize_with(1 << self.bits, || None);
        }
        Arc::make_mut(self.buckets[k.bucket(self.bits) as usize].get_or_insert_with(Default::default))
    }

    /// Double the bucket count once the buckets fill up (an insert just
    /// grew `len`).  Every entry moves: O(len), once per doubling.
    fn grow(&mut self) {
        if self.bits >= BITS || self.len <= GROW_AT << self.bits {
            return;
        }
        let bits = self.bits + 1;
        let mut buckets: Vec<Option<Arc<Bucket<K, V>>>> = Vec::new();
        buckets.resize_with(1 << bits, || None);
        for b in std::mem::take(&mut self.buckets).into_iter().flatten() {
            let b = Arc::try_unwrap(b).unwrap_or_else(|shared| (*shared).clone());
            for (k, v) in b {
                let slot = buckets[k.bucket(bits) as usize].get_or_insert_with(Default::default);
                Arc::get_mut(slot).expect("fresh bucket").insert(k, v);
            }
        }
        self.buckets = buckets;
        self.bits = bits;
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        self.slot(k).and_then(|m| m.get(k))
    }

    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }

    /// `HashMap::get_mut` (a miss copies nothing).
    pub fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        if !self.contains_key(k) {
            return None;
        }
        self.slot_mut(k).get_mut(k)
    }

    /// `entry(k).or_default()`.
    pub fn get_or_default(&mut self, k: K) -> &mut V
    where
        V: Default,
    {
        if !self.contains_key(&k) {
            self.len += 1;
            self.grow();
        }
        self.slot_mut(&k).entry(k).or_default()
    }

    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        let old = self.slot_mut(&k).insert(k, v);
        if old.is_none() {
            self.len += 1;
            self.grow();
        }
        old
    }

    pub fn remove(&mut self, k: &K) -> Option<V> {
        if !self.contains_key(k) {
            return None;
        }
        let b = k.bucket(self.bits) as usize;
        let m = self.slot_mut(k);
        let v = m.remove(k);
        if m.is_empty() {
            self.buckets[b] = None;
        }
        self.len -= 1;
        v
    }

    /// Non-empty buckets (tests and benchmarks).
    pub fn bucket_count(&self) -> usize {
        self.buckets.iter().flatten().count()
    }

    /// Buckets held by both maps (tests and benchmarks).
    pub fn shared_buckets(&self, other: &Self) -> usize {
        self.buckets
            .iter()
            .zip(other.buckets.iter())
            .take(if self.bits == other.bits { usize::MAX } else { 0 })
            .filter(|(a, b)| matches!((a, b), (Some(a), Some(b)) if Arc::ptr_eq(a, b)))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    /// A small deterministic generator (no rand dependency).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    #[test]
    fn sharded_map_answers_like_btreemap() {
        let mut r = Lcg(7);
        let mut a: ShardedMap<u64, u64, 4> = ShardedMap::default();
        let mut b: BTreeMap<u64, u64> = BTreeMap::new();
        let mut snaps = Vec::new();
        for step in 0..20_000 {
            let k = r.next() % 2_000;
            match r.next() % 3 {
                0 | 1 => assert_eq!(a.insert(k, step), b.insert(k, step)),
                _ => assert_eq!(a.remove(&k), b.remove(&k)),
            }
            if step % 997 == 0 {
                // Clones taken along the way must keep their own contents.
                snaps.push((a.clone(), b.clone()));
            }
        }
        snaps.push((a, b));
        for (a, b) in &snaps {
            assert_eq!(a.len(), b.len());
            assert!(a.iter().eq(b.iter()));
            assert!(a.values().rev().eq(b.values().rev()));
            for _ in 0..200 {
                let (x, y) = (r.next() % 2_100, r.next() % 2_100);
                let (lo, hi) = (x.min(y), x.max(y));
                assert!(a.range(lo..hi).eq(b.range(lo..hi)));
                assert!(a.range(lo..=hi).eq(b.range(lo..=hi)));
                assert!(a.range(lo..).eq(b.range(lo..)));
                assert!(a.range(..hi).eq(b.range(..hi)));
                assert_eq!(a.get(&lo), b.get(&lo));
            }
        }
    }

    #[test]
    fn sharded_set_on_signed_time_keeps_order() {
        let mut r = Lcg(11);
        let mut a: ShardedSet<(i64, u64), 3> = ShardedSet::default();
        let mut b: BTreeSet<(i64, u64)> = BTreeSet::new();
        for _ in 0..5_000 {
            let k = ((r.next() % 400) as i64 - 200, r.next() % 5);
            if r.next().is_multiple_of(4) {
                assert_eq!(a.remove(&k), b.remove(&k));
            } else {
                assert_eq!(a.insert(k), b.insert(k));
            }
        }
        assert!(a.iter().eq(b.iter()));
        for c in -210..210 {
            assert!(a.range((c, 0)..).eq(b.range((c, 0)..)));
        }
    }

    #[test]
    fn bucket_map_answers_like_hashmap() {
        let mut r = Lcg(3);
        let mut a: BucketMap<u64, BTreeSet<u64>, 6> = BucketMap::default();
        let mut b: HashMap<u64, BTreeSet<u64>> = HashMap::new();
        for _ in 0..20_000 {
            let k = r.next();
            let k = k % 500 + (k % 3) * (1 << 40);
            let v = r.next() % 10;
            match r.next() % 3 {
                0 => {
                    a.get_or_default(k).insert(v);
                    b.entry(k).or_default().insert(v);
                }
                1 => {
                    if let Some(s) = a.get_mut(&k) {
                        s.remove(&v);
                    }
                    if let Some(s) = b.get_mut(&k) {
                        s.remove(&v);
                    }
                }
                _ => assert_eq!(a.remove(&k), b.remove(&k)),
            }
            assert_eq!(a.len(), b.len());
        }
        for k in b.keys() {
            assert_eq!(a.get(k), b.get(k));
        }
    }

    /// The point of the module: a clone shares every shard, and a write
    /// after it copies one shard, whatever the size of the map.
    #[test]
    fn clone_then_write_copies_one_shard() {
        let mut a: ShardedMap<u64, u64, 9> = (0..1_000_000u64).map(|k| (k, k)).collect();
        let copy = a.clone();
        assert_eq!(a.shared_shards(&copy), a.shard_count());
        a.insert(123_456, 0);
        a.remove(&999_999);
        assert_eq!(a.shared_shards(&copy), a.shard_count() - 2);
        assert_eq!(copy.get(&123_456), Some(&123_456));
        assert_eq!(copy.get(&999_999), Some(&999_999));
        // A miss copies nothing.
        let before = a.shared_shards(&copy);
        assert_eq!(a.remove(&5_000_000), None);
        assert_eq!(a.shared_shards(&copy), before);

        let mut m: BucketMap<u64, u64, 10> = BucketMap::default();
        for k in 0..100_000u64 {
            m.insert(k, k);
        }
        let mc = m.clone();
        assert_eq!(m.shared_buckets(&mc), m.bucket_count());
        assert!(m.get_mut(&1_000_000).is_none());
        assert_eq!(m.shared_buckets(&mc), m.bucket_count());
        *m.get_mut(&5).unwrap() = 0;
        assert_eq!(m.shared_buckets(&mc), m.bucket_count() - 1);
        assert_eq!(mc.get(&5), Some(&5));

        // Growing past a clone leaves the clone whole.
        let mut small: BucketMap<u64, u64, 16> = BucketMap::default();
        for k in 0..1_000u64 {
            small.insert(k, k);
        }
        let snap = small.clone();
        for k in 1_000..200_000u64 {
            small.insert(k, k + 1);
        }
        assert_eq!(snap.len(), 1_000);
        assert!((0..1_000u64).all(|k| snap.get(&k) == Some(&k) && small.get(&k) == Some(&k)));
        assert_eq!(snap.get(&1_000), None);
        assert!((1_000..200_000u64).all(|k| small.get(&k) == Some(&(k + 1))));
    }
}

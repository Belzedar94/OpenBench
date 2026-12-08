//! What a read copy of the queue costs the writer (`QueueCopy`, published
//! after commits by the API and the website), against the number of retained
//! COMPLETED rows.
//!
//! ```text
//! cargo run --release -p av2-queue --example queue_clone_bench -- 1000000 2000000
//! ```
//!
//! Per size:
//! - `clone`: one copy of the whole state; `drop`: dropping a copy;
//! - `round_open`: a writer round between two publishes (500 changes to open
//!   rows and 100 new rows), then the publish (clone) and the drop of the
//!   copy it replaces;
//! - `round_spread`: the same with the 500 changes spread over every row
//!   (the worst case for the copy-on-write shards);
//! - the read paths the writer walks: lookups by id, by position, a scan.

use av2_queue::*;
use std::time::Instant;

const T0: Ms = 1_765_000_000_000;

fn pos_of(id: u64) -> u64 {
    // Positions spread over a large graph, as in production.
    id.wrapping_mul(0x9E37_79B9_7F4A_7C15) % 80_000_000
}

fn row(id: u64, completed: bool) -> Task {
    let mut t = Task::new(id, pos_of(id), 0, 128_000_000, T0 - 10_000_000 + id as i64);
    if completed {
        t.state = TState::Completed;
        t.machine = format!("box{}#1", id % 50);
        t.leased_at = Some(T0 - 9_000_000 + id as i64);
        t.completed = Some(T0 - 8_000_000 + id as i64);
        t.nodes_searched = 128_000_000;
        t.delivered_by = format!("user{}", id % 300);
    } else {
        t.source = Source::User;
        t.requested_by = format!("user{}", id % 300);
        t.queue_seq = id as i64;
    }
    t
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// Mean ms of `rounds` writer rounds: `changes` row updates picked by
/// `pick`, `fresh` new rows, then publish (clone) and drop the old copy.
fn rounds(q: &mut QueueState, copy: &mut QueueState, next_id: &mut u64, fresh: u64, mut pick: impl FnMut() -> u64) -> f64 {
    let rounds = 5;
    let t = Instant::now();
    for _ in 0..rounds {
        for _ in 0..500 {
            let mut r = q.task(pick()).unwrap().clone();
            r.elapsed += 1.0;
            q.import_task(r);
        }
        for _ in 0..fresh {
            q.import_task(row(*next_id, false));
            *next_id += 1;
        }
        let next = q.clone();
        drop(std::mem::replace(copy, next));
    }
    ms(t) / rounds as f64
}

fn main() {
    let sizes: Vec<u64> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let sizes = if sizes.is_empty() { vec![200_000, 1_000_000] } else { sizes };
    let open = 20_000;
    for n in sizes {
        let mut q = QueueState::new(QueueConfig::default());
        for id in 1..=n + open {
            q.import_task(row(id, id <= n));
        }

        let t = Instant::now();
        let mut copy = q.clone();
        let clone_ms = ms(t);

        let mut next_id = n + open + 1;
        let mut r = Lcg(12345);
        let round_open = rounds(&mut q, &mut copy, &mut next_id, 100, || n + 1 + r.next(open));
        let total = n + open;
        let round_spread = rounds(&mut q, &mut copy, &mut next_id, 0, || 1 + r.next(total));

        let t = Instant::now();
        let mut hit = 0u64;
        for i in 0..1_000_000u64 {
            let id = 1 + i.wrapping_mul(2_654_435_761) % total;
            hit += q.task(id).map(|t| t.budget & 1).unwrap_or(0);
        }
        let by_id = ms(t);
        let t = Instant::now();
        for i in 0..1_000_000u64 {
            let id = 1 + i.wrapping_mul(2_654_435_761) % total;
            hit += q.live_tasks_of(pos_of(id)).len() as u64;
        }
        let by_pos = ms(t);

        let t = Instant::now();
        let scanned = q.tasks().filter(|t| t.state == TState::Completed).count();
        let scan = ms(t);

        let t = Instant::now();
        drop(copy);
        let drop_ms = ms(t);

        println!(
            "completed={n:>8} clone={clone_ms:>8.2}ms drop={drop_ms:>8.2}ms round_open={round_open:>8.2}ms \
             round_spread={round_spread:>8.2}ms 1M_by_id={by_id:>5.0}ms 1M_by_pos={by_pos:>5.0}ms scan={scan:>4.0}ms ({scanned}/{hit})"
        );
    }
}

//! The positions a batch changes in ways the display-only entropy reads but
//! the proof numbers' refresh is not told about.
//!
//! The proof refresh is driven by the cascades' seeds (statuses, evals,
//! edges).  Since #507 the entropy also reads each position's backed value
//! (the score the explorer shows), the defender's MultiPV analysis (the
//! fallback for unvalued replies) and the claims on edges.  The batch writes
//! those after the cascade (the ascent, the backup) without seeding a
//! refresh, so a node's stored entropy could stay below the rows its page
//! shows (jean, 2-Dec: 22.78 over rows from 24.06).  [`Touch`] wraps the
//! batch's graph and records every such write; after the commit the writer
//! hands the list to `Proofs::touch_entropy`.

use av2_model::graph::GraphError;
use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, Move, PosId};

/// A pass-through [`GraphWrite`] that records the positions whose entropy
/// inputs changed: a backed value, an eval, a status or the expanded flag
/// (`put_core`), an analysis, the own-search weight that decides whether a
/// claim stands in for the eval, or the backed search weight (`put_ext`), the claims on its out-edges (`put_claim`) or its
/// out-edges (`set_children`).
pub struct Touch<'a> {
    pub inner: &'a mut dyn GraphWrite,
    pub touched: Vec<PosId>,
}

impl<'a> Touch<'a> {
    pub fn new(inner: &'a mut dyn GraphWrite) -> Self {
        Touch { inner, touched: Vec::new() }
    }
}

impl GraphRead for Touch<'_> {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn core(&self, id: PosId) -> Core {
        self.inner.core(id)
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.inner.ext(id)
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        self.inner.children(id, out)
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.inner.parents(id, out)
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.inner.lookup(fp)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.inner.fen(id)
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.inner.blob(r)
    }
    fn claims_on_edges(&self) -> bool {
        self.inner.claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<Claim>) {
        self.inner.claims(parent, out)
    }
    fn claim(&self, parent: PosId, mv: Move) -> Option<i16> {
        self.inner.claim(parent, mv)
    }
    fn edge_core(&self, parent: PosId, e: &Edge) -> Core {
        self.inner.edge_core(parent, e)
    }
}

impl GraphWrite for Touch<'_> {
    fn create(&mut self, fp: Fingerprint, fen: Option<&str>, core: Core) -> Result<PosId, GraphError> {
        self.inner.create(fp, fen, core)
    }
    fn put_core(&mut self, id: PosId, core: Core) -> Result<(), GraphError> {
        let old = self.inner.core(id);
        // The expanded flag decides whether a defender's missing replies
        // count at the fallback (`combine_value`).
        if old.backed_eval != core.backed_eval
            || old.eval_cp != core.eval_cp
            || old.status() != core.status()
            || old.expanded() != core.expanded()
        {
            self.touched.push(id);
        }
        self.inner.put_core(id, core)
    }
    fn put_ext(&mut self, id: PosId, ext: Ext) -> Result<(), GraphError> {
        let old = self.inner.ext(id);
        // `backed_nodes`: a searched descendant lets an attacker with no
        // search of its own be priced as a leaf (`has_search`).
        if old.map(|o| (o.analysis, o.nodes_invested, o.backed_nodes)) != Some((ext.analysis, ext.nodes_invested, ext.backed_nodes)) {
            self.touched.push(id);
        }
        self.inner.put_ext(id, ext)
    }
    fn set_children(&mut self, parent: PosId, edges: &[Edge]) -> Result<(), GraphError> {
        self.touched.push(parent);
        self.inner.set_children(parent, edges)
    }
    fn put_blob(&mut self, bytes: &[u8]) -> Result<BlobRef, GraphError> {
        self.inner.put_blob(bytes)
    }
    fn put_claim(&mut self, parent: PosId, mv: Move, eval_cp: i16) -> Result<(), GraphError> {
        self.touched.push(parent);
        self.inner.put_claim(parent, mv, eval_cp)
    }
    fn set_claims_on_edges(&mut self, on: bool) -> Result<(), GraphError> {
        self.inner.set_claims_on_edges(on)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_store::mem::MemGraph;

    #[test]
    fn records_what_the_entropy_reads() {
        let mut g = MemGraph::new();
        let a = g.create(Fingerprint([1; 12]), None, Core::default()).unwrap();
        let b = g.create(Fingerprint([2; 12]), None, Core::default()).unwrap();
        let mut t = Touch::new(&mut g);
        let mut c = t.core(a);
        t.put_core(a, c).unwrap();
        assert!(t.touched.is_empty(), "an unchanged record is not a change");
        c.backed_eval = -20;
        t.put_core(a, c).unwrap();
        t.set_children(b, &[Edge { child: a, mv: Move::parse("e2e4").unwrap() }]).unwrap();
        assert_eq!(t.touched, vec![a, b]);
    }

    #[test]
    fn records_the_expanded_flag_and_the_backed_weight() {
        let mut g = MemGraph::new();
        let a = g.create(Fingerprint([1; 12]), None, Core::default()).unwrap();
        g.put_ext(a, Ext::default()).unwrap();
        let mut t = Touch::new(&mut g);
        let mut c = t.core(a);
        c.set_flag(av2_model::record::F_EXPANDED, true);
        t.put_core(a, c).unwrap();
        assert_eq!(t.touched, vec![a], "the expanded flag");
        let e = Ext { backed_nodes: 1_000, ..t.ext(a).unwrap() };
        t.put_ext(a, e).unwrap();
        assert_eq!(t.touched, vec![a, a], "the backed search weight");
    }
}

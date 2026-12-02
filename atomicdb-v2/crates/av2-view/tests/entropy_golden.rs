//! Investigation: the #509/#511 entropy on production-shaped data (the v1
//! golden fixture copied into a real store).
mod common;

use av2_model::{Edge, GraphRead, PosId};
use common::{load_fixture, to_store};

#[test]
#[ignore]
fn entropy_on_the_golden_fixture() {
    let fx = load_fixture();
    let dir = std::env::temp_dir().join(format!("av2-entropy-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, _) = to_store(&fx, &dir);
    let reader = store.reader();
    reader.read(|v| {
        let root_hex = av2_chess::root_key().to_hex();
        let _ = root_hex;
        // The fixture has no start position: the White-to-move position with
        // the most grandchildren stands in for the campaign root.
        let gkids = |id: PosId| {
            let mut k = Vec::new();
            v.children(id, &mut k);
            k.iter()
                .map(|e| {
                    let mut g = Vec::new();
                    v.children(e.child, &mut g);
                    g.len()
                })
                .sum::<usize>()
        };
        let root = (0..v.len()).map(PosId).filter(|&id| !v.core(id).black_to_move()).max_by_key(|&id| gkids(id));
        eprintln!("root = {root:?} of {} positions; claims_on_edges = {}", v.len(), v.claims_on_edges());
        let Some(root) = root else { return };
        let c = av2_proof::Campaign::default_for(1, root);
        let (table, rep) = av2_proof::rebuild::rebuild(v, &c, Default::default(), av2_proof::rebuild::Scope::Below(root), 0);
        eprintln!("rebuild: {rep:?}, rows {}", table.len());
        let mut p = av2_proof::Proofs::new(vec![c], av2_proof::RefreshConfig::default());
        p.set_table(1, table);
        let core = v.core(root);
        let ext = v.ext(root);
        eprintln!(
            "root core eval {} backed {:?} expanded {} ext {:?}",
            core.eval_cp,
            core.backed(),
            core.expanded(),
            ext.map(|e| (e.nodes_invested, e.backed_nodes, e.visits))
        );
        eprintln!("root entropy {:?} row {:?}", p.entropy_for(v, root), p.table(1).unwrap().get(root));
        let mut kids = Vec::new();
        v.children(root, &mut kids);
        for e in kids.iter().take(25) {
            let cc = v.core(e.child);
            let ce = v.ext(e.child);
            let mut gk = Vec::new();
            v.children(e.child, &mut gk);
            let searched_replies = gk
                .iter()
                .filter(|g| v.ext(g.child).is_some_and(|x| x.nodes_invested > 0) || v.core(g.child).eval_cp != av2_model::record::NO_CP)
                .count();
            eprintln!(
                "  {} eval {} backed {:?} expanded {} ni {:?} replies {} searched {} row {:?} -> row_entropy {:?} own {:?}",
                e.mv.to_uci(),
                cc.eval_cp,
                cc.backed(),
                cc.expanded(),
                ce.map(|x| x.nodes_invested),
                gk.len(),
                searched_replies,
                p.table(1).unwrap().get(e.child).map(|r| (r.expanded, r.h)),
                p.row_entropy(v, root, &Edge { child: e.child, mv: e.mv }),
                p.entropy_for(v, e.child)
            );
        }
        let all: Vec<PosId> = (0..v.len()).map(PosId).collect();
        let some = all.iter().filter(|&&id| p.entropy_for(v, id).is_some_and(f64::is_finite)).count();
        eprintln!("finite entropies: {some} of {}", all.len());
    });
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

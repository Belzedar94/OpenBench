//! `analysis.budget_nodes` for lines stored before they carried a budget tag:
//! the deepest COMPLETED task's budget stands in, the same figure
//! `only_if_missing` checks; a tagged line keeps its own budget.

use av2_model::{GraphRead, PosId};
use av2_rules::testkit::Fixture;
use av2_view::json::Json;
use av2_view::query::analysis_block;
use av2_view::source::{Pos, ViewSource};

const FEN: &str = "rnbqkbnr/pp2p1pp/3p1p2/8/4P3/5N2/PPPP1PPP/R1BQKB1R w KQkq - 0 1";

struct Searched<'a> {
    g: &'a dyn GraphRead,
    budget: Option<u64>,
}

impl ViewSource for Searched<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, _id: PosId) -> Option<u64> {
        self.budget
    }
}

fn budget_nodes(lines: &str, searched: Option<u64>) -> Json {
    let mut f = Fixture::new();
    let id = f.pos(&av2_chess::canonical_fen(FEN));
    f.set_analysis(id, lines);
    let src = Searched { g: &f.g, budget: searched };
    let block = analysis_block(&src, &Pos::load(&f.g, id));
    block.get("budget_nodes").cloned().unwrap()
}

#[test]
fn a_legacy_line_without_a_budget_tag_reads_the_deepest_completed_budget() {
    let legacy = r#"[{"move":"f3g5","eval_cp":689,"pv":["f3g5"]}]"#;
    assert_eq!(budget_nodes(legacy, Some(10_000_000_000)), Json::Int(10_000_000_000));
    assert_eq!(budget_nodes(legacy, None), Json::Null);
}

#[test]
fn a_tagged_line_keeps_its_own_budget() {
    let tagged = r#"[{"move":"f3g5","eval_cp":689,"pv":["f3g5"],"_budget":512000000}]"#;
    assert_eq!(budget_nodes(tagged, Some(10_000_000_000)), Json::Int(512_000_000));
}

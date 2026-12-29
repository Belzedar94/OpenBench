//! The website's moderation and campaign doors on the writer side
//! (`av2_web::write::PeopleWrite`, `av2_web::people_doors`): each becomes one
//! `PipelineInput::People` (`people.rs`, `moderation.rs`), with the two
//! things the people door leaves to its caller (`docs/projection.md`
//! section 2):
//!
//! - **The campaign label.** `ProposeCampaign` carries `line_san`, v1
//!   `_campaign_line_san(key)`: the preview of the root's canonical line, 24
//!   plies (`CAMPAIGN_LINE_PLIES`), or `start position`.
//! - **The positions along a declared line.** v1 `opening_routes.set_route`
//!   materialises every ply of the line with its edge
//!   (`views._materialise_child`, from the start position) in the same
//!   transaction as the route row.  Here a `DeclareLine`, or the approval of
//!   a suggestion carrying a line, travels as `PeopleInput::WithLine` with
//!   the line's movegen prepared off the writer (`PreparedLine`); the writer
//!   re-reads the decision's checks inside the step (`line_to_declare`) and,
//!   when they still hold, clicks every ply and decides in the same step.

use crate::Service;
use crate::people::{PeopleInput, PreparedLine, SharedPeople, line_to_declare};
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::{GraphRead, Key};
use av2_web::write::{PeopleAnswer, PeopleWrite, WriteError};

pub type Svc = Service<PipelineInput, PipelineOutput>;
pub type Ms = av2_queue::Ms;

/// v1 `views.CAMPAIGN_LINE_PLIES`: the campaign label's preview.
pub const CAMPAIGN_LINE_PLIES: usize = 24;

fn busy(e: impl std::fmt::Display) -> WriteError {
    WriteError::Busy(e.to_string())
}

/// One moderation or campaign door: one people input, waited for its answer.
pub fn people(svc: &Svc, state: Option<&SharedPeople>, w: PeopleWrite, now: Ms) -> Result<PeopleAnswer, WriteError> {
    let input = match w {
        PeopleWrite::Suggest { key, name, comment, line, account, ip } => {
            PeopleInput::Suggest { now, key, name, comment, line, account, ip }
        }
        PeopleWrite::Moderate { approver, suggestion, action } => {
            with_line(state, PeopleInput::Moderate { now, approver, suggestion, action })
        }
        PeopleWrite::Describe { key, text, link, account, ip } => PeopleInput::Describe { now, key, text, link, account, ip },
        PeopleWrite::ModerateDescription { approver, id, action } => PeopleInput::ModerateDescription { now, approver, id, action },
        PeopleWrite::ReviewFlag { approver, ip, flag, action, name } => PeopleInput::ReviewFlag { now, approver, ip, flag, action, name },
        PeopleWrite::HideName { approver, ip, position, comment, action } => {
            PeopleInput::HideName { now, approver, ip, position, comment, action }
        }
        PeopleWrite::DeclareLine { approver, position, line, clear } => {
            with_line(state, PeopleInput::DeclareLine { now, approver, position, line, clear })
        }
        PeopleWrite::NameVote { key, choice, voter, ip, minted, merge_voter, toggle } => {
            PeopleInput::NameVote { now, key, choice, voter, ip, minted, merge_voter, toggle }
        }
        PeopleWrite::ProposeCampaign { key, title, proposed_by, token, minted, ip } => {
            let line_san = campaign_line_san(svc, &key);
            PeopleInput::ProposeCampaign { now, key, title, line_san, proposed_by, token, minted, ip }
        }
        PeopleWrite::CampaignAction { campaign, action, staff } => PeopleInput::CampaignAction { now, campaign, action, staff },
    };
    let ack = svc.submit_wait(PipelineInput::People(Box::new(input))).map_err(busy)?;
    Ok(match ack.output {
        PipelineOutput::People(o) => PeopleAnswer { status: o.status.to_string(), data: o.data },
        _ => return Err(WriteError::Busy("unexpected writer output".into())),
    })
}

/// `input` with the line it will probably declare prepared (the movegen of
/// every position along it, the costly part, off the writer).  The writer
/// checks again inside the step; a line that does not read sends `input`
/// alone.
fn with_line(state: Option<&SharedPeople>, input: PeopleInput) -> PeopleInput {
    let ucis = state.and_then(|s| s.read().ok().and_then(|s| line_to_declare(&s, &input)));
    match ucis.map(|u| PreparedLine::prepare(&u)) {
        Some(Ok(line)) => PeopleInput::WithLine { line: Box::new(line), then: Box::new(input) },
        _ => input,
    }
}

/// v1 `_campaign_line_san(key)`: the root's canonical line, as the campaign
/// cards show it.
pub fn campaign_line_san(svc: &Svc, key: &str) -> String {
    let key: String = key.trim().chars().take(64).collect();
    let preview = Key::from_hex(&key)
        .ok()
        .and_then(|k| {
            svc.reader().read(|g| g.lookup(&k.fingerprint()).map(|id| av2_view::lineage::line_labels(g, id, CAMPAIGN_LINE_PLIES).0))
        })
        .unwrap_or_default();
    if preview.is_empty() { "start position".to_string() } else { preview }
}

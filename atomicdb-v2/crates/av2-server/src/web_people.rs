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
//!   transaction as the route row, and only once the line is known to be
//!   declared (it replays, ends on the position given, and that position
//!   has a name).  Here the same checks are read from the people state, then
//!   one `Door::Click` per ply is submitted and waited for, then the people
//!   input.  The same happens before approving a suggestion that carries a
//!   line (`resolve_suggestion` -> `_declare_line` -> `set_route`).
//!
//! The clicks and the people input are separate writer steps, so a decision
//! taken between them (another approver at the same second) can leave the
//! line's positions made and the route not written: positions that a click
//! would have made anyway, and nothing else.

use crate::Service;
use crate::landing::Door;
use crate::people::{PeopleInput, PeopleState, SharedPeople};
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::{GraphRead, Key, Move, PosId};
use av2_web::write::{PeopleAnswer, PeopleWrite, WriteError};

pub type Svc = Service<PipelineInput, PipelineOutput>;
pub type Ms = av2_queue::Ms;

/// v1 `views.CAMPAIGN_LINE_PLIES`: the campaign label's preview.
pub const CAMPAIGN_LINE_PLIES: usize = 24;

fn busy(e: impl std::fmt::Display) -> WriteError {
    WriteError::Busy(e.to_string())
}

/// One moderation or campaign door: the clicks it needs, then the people
/// input, waited for its answer.
pub fn people(svc: &Svc, state: Option<&SharedPeople>, w: PeopleWrite, now: Ms) -> Result<PeopleAnswer, WriteError> {
    let read = |f: &dyn Fn(&PeopleState) -> Option<Vec<String>>| state.and_then(|s| s.read().ok().and_then(|s| f(&s)));
    let input = match w {
        PeopleWrite::Suggest { key, name, comment, line, account, ip } => {
            PeopleInput::Suggest { now, key, name, comment, line, account, ip }
        }
        PeopleWrite::Moderate { approver, suggestion, action } => {
            if let Some(ucis) = read(&|s| approval_line(s, suggestion, &action)) {
                click_line(svc, &ucis, now)?;
            }
            PeopleInput::Moderate { now, approver, suggestion, action }
        }
        PeopleWrite::ReviewFlag { approver, ip, flag, action, name } => PeopleInput::ReviewFlag { now, approver, ip, flag, action, name },
        PeopleWrite::HideName { approver, ip, position, comment, action } => {
            PeopleInput::HideName { now, approver, ip, position, comment, action }
        }
        PeopleWrite::DeclareLine { approver, position, line, clear } => {
            if !clear && let Some(ucis) = read(&|s| declared_line(s, &position, &line)) {
                click_line(svc, &ucis, now)?;
            }
            PeopleInput::DeclareLine { now, approver, position, line, clear }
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

/// The line an approval will declare (`resolve_suggestion`): an `approve`
/// of a PENDING row that carries a line, unless the approval turns into a
/// rejection (a NEW name over a visible catalogue name), the row is not a
/// name (HIDE, DEL), or the line no longer replays to the position.
pub fn approval_line(s: &PeopleState, suggestion: Option<u64>, action: &str) -> Option<Vec<String>> {
    if action != "approve" {
        return None;
    }
    let row = s.names.suggestions.get(&suggestion?)?;
    if row.status != "PENDING" || row.line.is_empty() || !matches!(row.kind.as_str(), "NEW" | "EDIT") {
        return None;
    }
    if row.kind == "NEW" && s.names.catalog_name(&row.key).is_some() && !s.names.is_hidden(&row.key) {
        return None;
    }
    let ucis: Vec<String> = row.line.split(',').map(str::to_string).collect();
    av2_view::routes::validate(&ucis, Some(&row.key)).ok()?;
    Some(ucis)
}

/// The line `name_votes.declare_line` will set: it reads, replays, ends on
/// the position given (when one is), and that position has a name.
pub fn declared_line(s: &PeopleState, position: &str, raw_line: &str) -> Option<Vec<String>> {
    let ucis = av2_view::routes::parse(raw_line).ok().filter(|u| !u.is_empty())?;
    let (_fens, keys) = av2_view::routes::validate(&ucis, None).ok()?;
    let last = keys.last()?;
    let key = crate::moderation::position_key_in(position);
    if !key.is_empty() && &key != last {
        return None;
    }
    s.names.current_name(last).0?;
    Some(ucis)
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

/// The position the writer answered for a door.
fn door_pos(svc: &Svc, door: Door) -> Result<Option<PosId>, WriteError> {
    let ack = svc.submit_wait(PipelineInput::Door(Box::new(door))).map_err(busy)?;
    Ok(match ack.output {
        PipelineOutput::Door(s) => s.pos,
        _ => None,
    })
}

/// `set_route`'s walk: the start position (created if missing, as v1's
/// `ingest.get_or_create_position`), then `_materialise_child` for every
/// ply, one `Door::Click` each.  `ucis` has been replayed already.
pub fn click_line(svc: &Svc, ucis: &[String], now: Ms) -> Result<(), WriteError> {
    let unreadable = |what: &str| WriteError::Busy(format!("line: {what} could not be prepared"));
    let prepare = |fen: &str| av2_landing::link::prepare_moves(fen).map_err(|_| unreadable(fen));
    let position = |fen: &str| av2_expand::NewPosition::from_fen(fen).map_err(|_| unreadable(fen));
    let start = position(&av2_chess::start_fen())?;
    let mut fen = start.fen.clone();
    let found = svc.reader().read(|g| g.lookup(&start.key.fingerprint()));
    let mut node = match found {
        Some(id) => id,
        None => {
            let moves = prepare(&start.fen)?;
            door_pos(svc, Door::Create { now, new: start, campaign: None, moves })?
                .ok_or_else(|| WriteError::Busy("line: the start position was not made".into()))?
        }
    };
    for uci in ucis {
        let mv = Move::parse(uci).map_err(|_| unreadable(uci))?;
        let child = position(&av2_chess::apply_move(&fen, uci).map_err(|_| unreadable(uci))?)?;
        let next = child.fen.clone();
        let click = Door::Click {
            now,
            parent: node,
            mv,
            child_moves: prepare(&child.fen)?,
            // `complete_parent=True`, the default of `_materialise_child`.
            parent_moves: Some(prepare(&fen)?),
            child,
        };
        node = door_pos(svc, click)?.ok_or_else(|| WriteError::Busy(format!("line: {uci} was not made")))?;
        fen = next;
    }
    Ok(())
}

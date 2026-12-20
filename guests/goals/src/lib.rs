//! `goals_list` as a native guest.
//!
//! The board is the hosted tool's: the two modules below are its own source
//! files. What is here is only where the facts come from.

use erlkonig_guest::Host;
use triblespace::core::metadata;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/compass.rs"]
mod compass;
#[allow(dead_code)]
#[path = "../../../../faculties/src/goals/read.rs"]
mod read;
/// Where those files expect the schema.
mod schemas {
    pub(crate) use crate::compass;
}

use compass::{board, DEFAULT_SCOPE_ID};

erlkonig_guest::export_faculty! {
    "erlkonig_goals_list" => list,
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["all", "statuses", "tags"])?;
    let all = host.flag("all")?.unwrap_or(false);
    let tags = host.strings("tags")?;
    let statuses = read::board_statuses(host.strings("statuses")?).map_err(|e| format!("{e:#}"))?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let current = host.register(
        DEFAULT_SCOPE_ID,
        board::status_of.id(),
        metadata::created_at.id(),
    );
    let board = read::read_board(&host.texts(), &facts, current, &statuses, &tags, all)
        .map_err(|error| format!("{error:#}"))?;
    for note in &board.notes {
        host.note(note);
    }
    Ok(board.text)
}

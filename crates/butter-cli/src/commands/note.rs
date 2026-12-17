use anyhow::Result;
use butter_core::timeline::{event, person};
use butter_core::working_copy::{Recording, snapshot_with};
use butter_store::EventKind;

use crate::ui;

/// Add a summary to the working-copy change's timeline.
#[derive(clap::Args)]
pub struct NoteArgs {
    text: String,
}

/// Add a marker, such as the end of a step, to the working-copy change's
/// timeline.
#[derive(clap::Args)]
pub struct MarkArgs {
    label: String,
}

pub fn note(global: &ui::Global, args: NoteArgs) -> Result<()> {
    record(global, EventKind::Summary { text: args.text })
}

pub fn mark(global: &ui::Global, args: MarkArgs) -> Result<()> {
    record(global, EventKind::Marker { label: args.label })
}

fn record(global: &ui::Global, kind: EventKind) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let me = person(&repo);
    let mut recording = Recording::edits_by(me.clone());
    recording.after_edit.push(event(repo.scanner(), me, kind));
    snapshot_with(&mut repo, recording)?;
    Ok(())
}

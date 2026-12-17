use std::io::Write;

use anyhow::{Result, bail};
use butter_core::verify::verify;

use crate::ui;

/// Check that every object is intact and nothing the history needs is
/// missing.
#[derive(clap::Args)]
pub struct Args {}

pub fn run(global: &ui::Global, _args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let report = verify(&repo)?;
    let mut out = ui::stdout();
    for problem in &report.problems {
        writeln!(out, "{}", ui::printable(problem))?;
    }
    out.flush()?;
    if !report.problems.is_empty() {
        bail!(
            "found {} problems in {} objects",
            report.problems.len(),
            report.objects
        );
    }
    writeln!(
        out,
        "Checked {} objects; everything is intact.",
        report.objects
    )?;
    out.flush()?;
    Ok(())
}

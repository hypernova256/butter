//! `butter hook`: record what agents do, from their harnesses' hooks.

use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result};
use butter_core::Repo;
use butter_core::config::global_config_path;
use butter_core::timeline::{event, person};
use butter_core::working_copy::{Recording, snapshot_with};
use butter_store::{Actor, Agent, EventKind};
use clap::{Subcommand, ValueEnum};
use serde_json::Value;

use crate::ui;

/// Record an agent's activity in the timeline. Harness hooks run this.
///
/// It always exits successfully, so a problem recording never interrupts
/// the agent. Problems are reported on standard error.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read a Claude Code hook's JSON from standard input.
    ClaudeCode,
    /// Read a Codex hook's JSON from standard input.
    Codex,
    /// Read butter's own event JSON from standard input, as the OpenCode
    /// plugin and Pi extension send it.
    Event,
    /// Print how to set up the hooks for a harness.
    Setup { harness: Harness },
}

#[derive(Clone, Copy, ValueEnum)]
enum Harness {
    ClaudeCode,
    Codex,
    Opencode,
    Pi,
}

/// The most hook input read, so a runaway payload can't exhaust memory.
const MAX_INPUT_LEN: u64 = 16 << 20;

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let format = match args.command {
        Command::Setup { harness } => {
            print!("{}", setup(harness));
            return Ok(());
        }
        Command::ClaudeCode => Format::ClaudeStyle("claude-code"),
        Command::Codex => Format::ClaudeStyle("codex"),
        Command::Event => Format::Butter,
    };
    if let Err(err) = record(global, format) {
        eprintln!("butter: couldn't record agent activity: {err:#}");
    }
    Ok(())
}

enum Format {
    /// The hook JSON Claude Code and Codex share, with the harness's name.
    ClaudeStyle(&'static str),
    Butter,
}

fn record(global: &ui::Global, format: Format) -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_INPUT_LEN)
        .read_to_end(&mut input)
        .context("reading the hook's input")?;
    let payload: Value = serde_json::from_slice(&input).context("the hook's input isn't JSON")?;

    let dir = match payload.get("cwd").and_then(Value::as_str) {
        Some(cwd) if global.repository.is_none() => PathBuf::from(cwd),
        _ => global.dir()?,
    };
    let mut repo = match Repo::open(&dir, global_config_path().as_deref(), &mut || {}) {
        Ok(repo) => repo,
        // Agents also work outside butter repositories.
        Err(butter_core::Error::NotARepository(_)) => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let recording = match format {
        Format::ClaudeStyle(harness) => claude_style(&repo, harness, &payload),
        Format::Butter => butter_event(&repo, &payload)?,
    };
    if let Some(recording) = recording {
        snapshot_with(&mut repo, recording)?;
    }
    Ok(())
}

fn text(payload: &Value, field: &str) -> String {
    payload
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// JSON text for a tool's input, which may be any JSON value.
fn json_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// The agent behind an event. Fields the harness doesn't send come from the
/// workspace's recorded agent, if it has one.
fn agent(repo: &Repo, harness: &str, name: String, model: String, session: String) -> Actor {
    let known = repo
        .view()
        .workspaces
        .get(repo.workspace_name())
        .and_then(|workspace| workspace.agent.clone())
        .unwrap_or_default();
    let pick = |given: String, known: String| if given.is_empty() { known } else { given };
    Actor::Agent(Agent {
        name: pick(name, known.name),
        model: pick(model, known.model),
        harness: harness.to_owned(),
        session: pick(session, known.session),
    })
}

/// Maps a Claude Code or Codex hook event. Events butter doesn't record
/// return `None`.
fn claude_style(repo: &Repo, harness: &str, payload: &Value) -> Option<Recording> {
    let agent = agent(
        repo,
        harness,
        text(payload, "agent_type"),
        text(payload, "model"),
        text(payload, "session_id"),
    );
    let me = person(repo);
    let mut recording = Recording::edits_by(agent.clone());
    match text(payload, "hook_event_name").as_str() {
        "UserPromptSubmit" => {
            // The agent was idle, so files changed since are the person's.
            recording.editor = me.clone();
            recording.after_edit = vec![
                event(
                    agent,
                    EventKind::Marker {
                        label: "turn".to_owned(),
                    },
                ),
                event(
                    me,
                    EventKind::Prompt {
                        text: text(payload, "prompt"),
                    },
                ),
            ];
        }
        "PostToolUse" | "PostToolUseFailure" => {
            // Tool output isn't recorded, only what the agent asked for.
            recording.before_edit = vec![event(
                agent,
                EventKind::ToolCall {
                    tool: text(payload, "tool_name"),
                    input: json_text(payload.get("tool_input")),
                },
            )];
        }
        "Stop" | "SubagentStop" => {
            let reply = text(payload, "last_assistant_message");
            if !reply.is_empty() {
                recording.after_edit = vec![event(agent, EventKind::Reply { text: reply })];
            }
        }
        _ => return None,
    }
    Some(recording)
}

/// Maps butter's own event JSON:
///
/// ```json
/// {"event": "prompt" | "reply" | "tool" | "summary" | "marker",
///  "text": "...", "tool": "...", "input": {...},
///  "harness": "opencode", "agent": "...", "model": "...", "session": "...",
///  "cwd": "..."}
/// ```
fn butter_event(repo: &Repo, payload: &Value) -> Result<Option<Recording>> {
    let harness = text(payload, "harness");
    let agent = agent(
        repo,
        if harness.is_empty() {
            "unknown"
        } else {
            &harness
        },
        text(payload, "agent"),
        text(payload, "model"),
        text(payload, "session"),
    );
    let me = person(repo);
    let mut recording = Recording::edits_by(agent.clone());
    let kind = text(payload, "event");
    match kind.as_str() {
        "prompt" => {
            recording.editor = me.clone();
            recording.after_edit = vec![
                event(
                    agent,
                    EventKind::Marker {
                        label: "turn".to_owned(),
                    },
                ),
                event(
                    me,
                    EventKind::Prompt {
                        text: text(payload, "text"),
                    },
                ),
            ];
        }
        "tool" => {
            recording.before_edit = vec![event(
                agent,
                EventKind::ToolCall {
                    tool: text(payload, "tool"),
                    input: json_text(payload.get("input")),
                },
            )];
        }
        "reply" => {
            recording.after_edit = vec![event(
                agent,
                EventKind::Reply {
                    text: text(payload, "text"),
                },
            )];
        }
        "summary" => {
            recording.after_edit = vec![event(
                agent,
                EventKind::Summary {
                    text: text(payload, "text"),
                },
            )];
        }
        "marker" => {
            recording.after_edit = vec![event(
                agent,
                EventKind::Marker {
                    label: text(payload, "text"),
                },
            )];
        }
        other => anyhow::bail!("unknown event {other:?}"),
    }
    Ok(Some(recording))
}

fn setup(harness: Harness) -> &'static str {
    match harness {
        Harness::ClaudeCode => include_str!("hook/claude-code.md"),
        Harness::Codex => include_str!("hook/codex.md"),
        Harness::Opencode => include_str!("hook/opencode.md"),
        Harness::Pi => include_str!("hook/pi.md"),
    }
}

//! Recording and reading the timeline of events behind each change.

use std::collections::BTreeSet;

use butter_store::{Actor, Agent, ChangeId, Event, EventKind, Store, Timeline, View};

use crate::error::Result;
use crate::repo::{Repo, now};

/// The most text kept from one prompt, reply, or summary. Longer text is
/// cut, so one huge paste can't bloat every timeline it lands in.
pub const MAX_TEXT_LEN: usize = 64 * 1024;

/// The most text kept from one tool call's input.
pub const MAX_TOOL_INPUT_LEN: usize = 16 * 1024;

const TRUNCATED: &str = "… (truncated)";

/// Cuts `text` to at most `max` bytes, on a character boundary, and says so.
pub fn truncate(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max.saturating_sub(TRUNCATED.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(TRUNCATED);
    text
}

/// An event happening now.
pub fn event(actor: Actor, kind: EventKind) -> Event {
    let kind = match kind {
        EventKind::Prompt { text } => EventKind::Prompt {
            text: truncate(text, MAX_TEXT_LEN),
        },
        EventKind::Reply { text } => EventKind::Reply {
            text: truncate(text, MAX_TEXT_LEN),
        },
        EventKind::Summary { text } => EventKind::Summary {
            text: truncate(text, MAX_TEXT_LEN),
        },
        EventKind::ToolCall { tool, input } => EventKind::ToolCall {
            tool: truncate(tool, MAX_TEXT_LEN),
            input: truncate(input, MAX_TOOL_INPUT_LEN),
        },
        EventKind::Marker { label } => EventKind::Marker {
            label: truncate(label, MAX_TEXT_LEN),
        },
        other => other,
    };
    Event {
        time: now(),
        actor,
        kind,
    }
}

/// The configured person, as an actor.
pub fn person(repo: &Repo) -> Actor {
    let signature = repo.signature();
    Actor::Person {
        name: signature.name,
        email: signature.email,
    }
}

/// Appends `events` to a change's timeline in `view`, writing one new
/// segment. Does nothing if there are no events.
pub fn append(view: &mut View, store: &Store, change: ChangeId, events: Vec<Event>) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let segment = Timeline {
        previous: view.timelines.get(&change).copied(),
        events,
    };
    let id = store.write(&segment)?;
    view.timelines.insert(change, id);
    Ok(())
}

/// Every event in a change's timeline, oldest first.
pub fn events(repo: &Repo, change: &ChangeId) -> Result<Vec<Event>> {
    let mut segments = Vec::new();
    let mut next = repo.view().timelines.get(change).copied();
    while let Some(id) = next {
        let segment: Timeline = repo.store().read(&id)?;
        next = segment.previous;
        segments.push(segment.events);
    }
    Ok(segments.into_iter().rev().flatten().collect())
}

/// The people and agents who took part in a timeline.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Contributors {
    /// `(name, email)` pairs.
    pub people: BTreeSet<(String, String)>,
    pub agents: Vec<Agent>,
}

pub fn contributors(events: &[Event]) -> Contributors {
    let mut contributors = Contributors::default();
    for event in events {
        match &event.actor {
            Actor::Person { name, email } => {
                if !name.is_empty() || !email.is_empty() {
                    contributors.people.insert((name.clone(), email.clone()));
                }
            }
            Actor::Agent(agent) => {
                if !contributors.agents.contains(agent) {
                    contributors.agents.push(agent.clone());
                }
            }
        }
    }
    contributors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(truncate("short".to_owned(), 100), "short");
        let long = "é".repeat(100);
        let cut = truncate(long, 50);
        assert!(cut.len() <= 50, "{}", cut.len());
        assert!(cut.ends_with(TRUNCATED));
    }

    #[test]
    fn appends_and_reads_events_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let change = repo
            .read_commit(&repo.working_copy_commit_id().unwrap())
            .unwrap()
            .change_id;
        let agent = Agent {
            name: "Builder".to_owned(),
            ..Agent::default()
        };
        for text in ["one", "two", "three"] {
            let event = event(
                Actor::Agent(agent.clone()),
                EventKind::Summary {
                    text: text.to_owned(),
                },
            );
            repo.transact("record", None, |view, store| {
                append(view, store, change, vec![event])
            })
            .unwrap();
        }
        let texts: Vec<_> = events(&repo, &change)
            .unwrap()
            .into_iter()
            .map(|event| match event.kind {
                EventKind::Summary { text } => text,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(texts, ["one", "two", "three"]);
        assert_eq!(
            contributors(&events(&repo, &change).unwrap()).agents,
            [agent]
        );
    }
}

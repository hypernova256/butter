//! Timelines: the events that produced a change, such as prompts, replies,
//! tool calls, and edits.
//!
//! A timeline is a chain of segments. Each segment holds the events recorded
//! together and points to the segment before it, so recording an event writes
//! only the new events.

use crate::encoding::{DecodeError, Reader, Writer};
use crate::id::ObjectId;
use crate::object::{
    Agent, ObjectKind, StoredObject, Timestamp, read_agent, read_timestamp, write_agent,
    write_timestamp,
};

const FORMAT_VERSION: u8 = 1;

/// One segment of a timeline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Timeline {
    /// The segment recorded before this one, if any.
    pub previous: Option<ObjectId>,
    /// Events in the order they happened.
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub time: Timestamp,
    pub actor: Actor,
    pub kind: EventKind,
}

/// Who caused an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Person { name: String, email: String },
    Agent(Agent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// A message a person sent an agent.
    Prompt { text: String },
    /// An agent's reply or reasoning.
    Reply { text: String },
    /// A tool an agent called, with its input as JSON text. Tool output isn't
    /// recorded.
    ToolCall { tool: String, input: String },
    /// The files changed from one tree to another.
    Edit { before: ObjectId, after: ObjectId },
    /// A boundary in the timeline, such as the start of a turn.
    Marker { label: String },
    /// A summary written by an agent or a person.
    Summary { text: String },
}

impl EventKind {
    fn tag(&self) -> u8 {
        match self {
            Self::Prompt { .. } => 1,
            Self::Reply { .. } => 2,
            Self::ToolCall { .. } => 3,
            Self::Edit { .. } => 4,
            Self::Marker { .. } => 5,
            Self::Summary { .. } => 6,
        }
    }
}

fn write_event(w: &mut Writer, event: &Event) {
    write_timestamp(w, &event.time);
    match &event.actor {
        Actor::Person { name, email } => {
            w.u8(1);
            w.str(name);
            w.str(email);
        }
        Actor::Agent(agent) => {
            w.u8(2);
            write_agent(w, agent);
        }
    }
    w.u8(event.kind.tag());
    match &event.kind {
        EventKind::Prompt { text } | EventKind::Reply { text } | EventKind::Summary { text } => {
            w.str(text)
        }
        EventKind::ToolCall { tool, input } => {
            w.str(tool);
            w.str(input);
        }
        EventKind::Edit { before, after } => {
            w.object_id(before);
            w.object_id(after);
        }
        EventKind::Marker { label } => w.str(label),
    }
}

fn read_event(r: &mut Reader) -> Result<Event, DecodeError> {
    let time = read_timestamp(r)?;
    let actor = match r.u8()? {
        1 => Actor::Person {
            name: r.str()?.to_owned(),
            email: r.str()?.to_owned(),
        },
        2 => Actor::Agent(read_agent(r)?),
        _ => return Err(DecodeError::new("unknown actor kind")),
    };
    let kind = match r.u8()? {
        1 => EventKind::Prompt {
            text: r.str()?.to_owned(),
        },
        2 => EventKind::Reply {
            text: r.str()?.to_owned(),
        },
        3 => EventKind::ToolCall {
            tool: r.str()?.to_owned(),
            input: r.str()?.to_owned(),
        },
        4 => EventKind::Edit {
            before: r.object_id()?,
            after: r.object_id()?,
        },
        5 => EventKind::Marker {
            label: r.str()?.to_owned(),
        },
        6 => EventKind::Summary {
            text: r.str()?.to_owned(),
        },
        _ => return Err(DecodeError::new("unknown event kind")),
    };
    Ok(Event { time, actor, kind })
}

impl StoredObject for Timeline {
    const KIND: ObjectKind = ObjectKind::Timeline;

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        match &self.previous {
            None => w.u8(0),
            Some(previous) => {
                w.u8(1);
                w.object_id(previous);
            }
        }
        w.length(self.events.len());
        for event in &self.events {
            write_event(&mut w, event);
        }
        w.into_bytes()
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        r.version(FORMAT_VERSION)?;
        let previous = match r.u8()? {
            0 => None,
            1 => Some(r.object_id()?),
            _ => return Err(DecodeError::new("invalid previous-segment marker")),
        };
        // A timestamp, actor and event tags, and at least two empty strings.
        let count = r.count(8 + 2 + 2 + 2)?;
        let events = (0..count)
            .map(|_| read_event(&mut r))
            .collect::<Result<_, _>>()?;
        r.finish()?;
        Ok(Self { previous, events })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_round_trips() {
        let time = Timestamp {
            millis: 1_800_000_000_000,
            tz_offset_minutes: -300,
        };
        let agent = Agent {
            name: "Builder".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            harness: "claude-code".to_owned(),
            session: "ses_1".to_owned(),
        };
        let person = Actor::Person {
            name: "Mohammad".to_owned(),
            email: "m@example.com".to_owned(),
        };
        let kinds = [
            EventKind::Marker {
                label: "turn".to_owned(),
            },
            EventKind::Prompt {
                text: "Fix the parser".to_owned(),
            },
            EventKind::ToolCall {
                tool: "Edit".to_owned(),
                input: "{\"file_path\":\"src/lib.rs\"}".to_owned(),
            },
            EventKind::Edit {
                before: ObjectId::from_bytes([1; 32]),
                after: ObjectId::from_bytes([2; 32]),
            },
            EventKind::Reply {
                text: "Done.".to_owned(),
            },
            EventKind::Summary {
                text: "Parser handles empty input".to_owned(),
            },
        ];
        let events = kinds
            .into_iter()
            .enumerate()
            .map(|(index, kind)| Event {
                time,
                actor: if index == 1 {
                    person.clone()
                } else {
                    Actor::Agent(agent.clone())
                },
                kind,
            })
            .collect();
        let timeline = Timeline {
            previous: Some(ObjectId::from_bytes([7; 32])),
            events,
        };
        assert_eq!(Timeline::decode(&timeline.encode()).unwrap(), timeline);

        let first = Timeline::default();
        assert_eq!(Timeline::decode(&first.encode()).unwrap(), first);
    }

    #[test]
    fn rejects_unknown_event_kinds() {
        let mut body = Timeline {
            previous: None,
            events: vec![Event {
                time: Timestamp {
                    millis: 0,
                    tz_offset_minutes: 0,
                },
                actor: Actor::Person {
                    name: String::new(),
                    email: String::new(),
                },
                kind: EventKind::Marker {
                    label: String::new(),
                },
            }],
        }
        .encode();
        // The event kind tag sits after the version, the previous marker, the
        // count, the timestamp, the actor tag, and two empty strings.
        let tag = 1 + 1 + 1 + 10 + 1 + 2;
        assert_eq!(body[tag], 5);
        body[tag] = 99;
        assert!(Timeline::decode(&body).is_err());
    }
}

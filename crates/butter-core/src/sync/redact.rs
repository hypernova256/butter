//! Redacting on a host: removing the text of an event already pushed.
//!
//! A local redaction rewrites only this machine's timeline. For an event
//! that was pushed, a reviewer also signs a statement naming the host, the
//! repository, the change, and where the event is on the host, and sends it
//! to the host's redaction endpoint, as `docs/protocol.md` describes.

use butter_store::{ChangeId, Event, EventKind, ObjectId, Timestamp};

use super::client::{Client, Segment, is_valid_segment_id};
use crate::error::{Error, Result};
use crate::repo::Repo;

/// The SSH signature namespace for redactions, local or on a host. The
/// statements' first lines keep the two kinds apart.
pub const NAMESPACE: &str = crate::redaction::REDACT_NAMESPACE;

const HEADER: &str = "butter host redaction v1";

/// A reviewer's statement asking a host to remove an event's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRedaction {
    /// The host's origin and the repository's path, as for sign-in.
    pub origin: String,
    pub repository: String,
    pub change: ChangeId,
    /// The host's segment, and the event's position in it, from zero.
    pub segment: String,
    pub event: u64,
    pub reviewer: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl HostRedaction {
    pub fn encode(&self) -> String {
        format!(
            "{HEADER}\nhost {}\nrepository {}\nchange {}\nsegment {}\nevent {}\nreviewer {}\ntime {}\n",
            self.origin,
            self.repository,
            self.change.to_letters(),
            self.segment,
            self.event,
            self.reviewer,
            self.time
        )
    }
}

/// What identifies an event on a host, whatever text the host has redacted
/// or scanned away: its time, author, kind, and an edit's trees.
pub(crate) fn event_key(
    event: &Event,
) -> (
    Timestamp,
    butter_store::Actor,
    std::mem::Discriminant<EventKind>,
    Option<(ObjectId, ObjectId)>,
) {
    let edit = match event.kind {
        EventKind::Edit { before, after } => Some((before, after)),
        _ => None,
    };
    (
        event.time,
        event.actor.clone(),
        std::mem::discriminant(&event.kind),
        edit,
    )
}

/// Whether `event` is a redaction or unredaction, which can stay local.
pub(crate) fn is_mark(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::Redaction { .. } | EventKind::Unredaction { .. }
    )
}

/// Where local event `index` of a timeline is on the host: the segment, and
/// its position there. Among `me`'s segments, it's the event with the same
/// key, counting events with that key in order, since several can share one.
pub fn locate(
    local: &[Event],
    index: usize,
    segments: &[Segment],
    me: &str,
) -> Result<(String, u64)> {
    let target = local
        .get(index)
        .ok_or_else(|| Error::Sync(format!("there's no event #{index}")))?;
    if is_mark(target) {
        return Err(Error::Sync(format!(
            "event #{index} is a redaction or unredaction, which has no text to redact"
        )));
    }
    let key = event_key(target);
    let occurrence = local[..index]
        .iter()
        .filter(|event| !is_mark(event) && event_key(event) == key)
        .count();
    let mut seen = 0;
    for segment in segments.iter().filter(|segment| segment.user == me) {
        for (position, event) in segment.events.iter().enumerate() {
            if is_mark(event) || event_key(event) != key {
                continue;
            }
            if seen == occurrence {
                return Ok((segment.id.clone(), position as u64));
            }
            seen += 1;
        }
    }
    Err(Error::Sync(format!(
        "the host doesn't have event #{index} from you, so there's nothing to redact there"
    )))
}

/// The statement for redacting local event `index` of `change` on the host
/// `client` is signed in to, by you, now.
pub fn plan(
    repo: &Repo,
    client: &Client,
    change: &ChangeId,
    index: usize,
) -> Result<HostRedaction> {
    let me = client
        .user()
        .ok_or_else(|| Error::Sync("sign in to the host first".to_owned()))?
        .to_owned();
    let local = crate::timeline::events(repo, change)?;
    let segments = client.timeline(change)?;
    let (segment, event) = locate(&local, index, &segments, &me)?;
    // Checked again here, since the ID goes into a signed statement.
    if !is_valid_segment_id(&segment) {
        return Err(Error::Sync(
            "the host sent an invalid segment ID".to_owned(),
        ));
    }
    let reviewer = repo.signature().name;
    if reviewer.contains(['\n', '\r']) {
        return Err(Error::Review(
            "your name can't contain line breaks".to_owned(),
        ));
    }
    Ok(HostRedaction {
        origin: client.base.origin.clone(),
        repository: client.base.path.clone(),
        change: *change,
        segment,
        event,
        reviewer,
        time: repo.signature().timestamp.millis,
    })
}

/// Sends a signed host redaction.
pub fn send(client: &Client, redaction: &HostRedaction, signature: &str) -> Result<()> {
    client.redact(
        &redaction.change,
        &redaction.segment,
        redaction.event,
        &redaction.encode(),
        signature,
    )
}

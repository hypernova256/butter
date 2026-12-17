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

/// The SSH signature namespace for host redactions, apart from local ones,
/// whose statements are uploaded inside segments and so are public.
pub const NAMESPACE: &str = "butter-host-redact";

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

/// Every place local event `index` of a timeline is on the host, as
/// (segment, position). Each of `me`'s segments holds a run of local
/// events, so it's matched against the local timeline as a whole, by event
/// keys, ignoring redaction marks; a host can hold the same events twice,
/// such as from a push whose answer was lost and its retry. Fails if a
/// segment matches in more than one place and one of them holds the event,
/// rather than guess.
pub fn locate(
    local: &[Event],
    index: usize,
    segments: &[Segment],
    me: &str,
) -> Result<Vec<(String, u64)>> {
    let target = local
        .get(index)
        .ok_or_else(|| Error::Sync(format!("there's no event #{index}")))?;
    if is_mark(target) {
        return Err(Error::Sync(format!(
            "event #{index} is a redaction or unredaction, which has no text to redact"
        )));
    }
    // Local events without marks, with their original indexes.
    let local_runs: Vec<(usize, _)> = local
        .iter()
        .enumerate()
        .filter(|(_, event)| !is_mark(event))
        .map(|(at, event)| (at, event_key(event)))
        .collect();
    let mut places = Vec::new();
    for segment in segments.iter().filter(|segment| segment.user == me) {
        let run: Vec<(usize, _)> = segment
            .events
            .iter()
            .enumerate()
            .filter(|(_, event)| !is_mark(event))
            .map(|(at, event)| (at, event_key(event)))
            .collect();
        if run.is_empty() || run.len() > local_runs.len() {
            continue;
        }
        let offsets: Vec<usize> = (0..=local_runs.len() - run.len())
            .filter(|offset| {
                run.iter()
                    .zip(&local_runs[*offset..])
                    .all(|((_, host), (_, here))| host == here)
            })
            .collect();
        let holds = |offset: &usize| {
            local_runs[*offset..*offset + run.len()]
                .iter()
                .position(|(at, _)| *at == index)
        };
        match offsets.as_slice() {
            [] => {}
            [offset] => {
                if let Some(within) = holds(offset) {
                    places.push((segment.id.clone(), run[within].0 as u64));
                }
            }
            several => {
                if several.iter().any(|offset| holds(offset).is_some()) {
                    return Err(Error::Sync(format!(
                        "segment {} on the host matches your timeline in more than one place, \
                         so it's not clear which event to remove; name it with --segment",
                        segment.id
                    )));
                }
            }
        }
    }
    if places.is_empty() {
        return Err(Error::Sync(format!(
            "the host doesn't have event #{index} from you, so there's nothing to redact there"
        )));
    }
    Ok(places)
}

/// The statements for redacting local event `index` of `change` on the
/// host `client` is signed in to, one per copy the host holds, by you, now.
pub fn plan(
    repo: &Repo,
    client: &Client,
    change: &ChangeId,
    index: usize,
) -> Result<Vec<HostRedaction>> {
    let me = client
        .user()
        .ok_or_else(|| Error::Sync("sign in to the host first".to_owned()))?
        .to_owned();
    let local = crate::timeline::events(repo, change)?;
    let segments = client.timeline(change)?;
    locate(&local, index, &segments, &me)?
        .into_iter()
        .map(|(segment, event)| statement(repo, client, change, segment, event))
        .collect()
}

/// The statement for redacting the event at `position` of `segment` on the
/// host, for when there's no local timeline to find it by. The host must
/// hold such an event, and it can't be a redaction mark.
pub fn plan_at(
    repo: &Repo,
    client: &Client,
    change: &ChangeId,
    segment: &str,
    position: u64,
) -> Result<HostRedaction> {
    let segments = client.timeline(change)?;
    let event = segments
        .iter()
        .find(|found| found.id == segment)
        .and_then(|found| found.events.get(usize::try_from(position).ok()?))
        .ok_or_else(|| {
            Error::Sync(format!(
                "the host has no event {position} in segment {segment}"
            ))
        })?;
    if is_mark(event) {
        return Err(Error::Sync("that event is a redaction mark".to_owned()));
    }
    statement(repo, client, change, segment.to_owned(), position)
}

fn statement(
    repo: &Repo,
    client: &Client,
    change: &ChangeId,
    segment: String,
    event: u64,
) -> Result<HostRedaction> {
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

//! Redactions and unredactions by reviewers.
//!
//! A reviewer can remove an event's text from a timeline, such as a pasted
//! log with private data the scanner didn't catch. The text is removed from
//! the local journal, and a signed redaction is appended in its place, so the
//! timeline shows who removed something and when.
//!
//! A reviewer can also say that an auto-redacted finding isn't a secret, so
//! it's shown again. Both need a reviewer's signature, so an agent can't use
//! them to hide what it did or to reveal a real secret.

use std::collections::HashMap;

use butter_store::{ChangeId, Event, EventKind};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::review::{Reviewer, split_signed, trusted_reviewers, verify_signature};
use crate::timeline::{self, person};

pub const REDACT_NAMESPACE: &str = "butter-redact";
pub const UNREDACT_NAMESPACE: &str = "butter-unredact";

const REDACTION_HEADER: &str = "butter redaction v1";
const UNREDACTION_HEADER: &str = "butter unredaction v1";

/// What a redacted event's text is replaced with.
pub const REDACTED_TEXT: &str = "[redacted]";

/// A reviewer's statement removing an event's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    pub change: ChangeId,
    /// The event's position in the timeline, from zero.
    pub event: u64,
    pub reviewer_name: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

/// A reviewer's statement that a finding isn't a secret. It names the
/// finding by its rule and a hash of the text it matched, not its position,
/// so it can't approve different text swapped into the same place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unredaction {
    pub change: ChangeId,
    pub event: u64,
    /// The rule that found it.
    pub rule: String,
    /// The BLAKE3 hash of the matched text, in hex.
    pub hash: String,
    pub reviewer_name: String,
    pub time: i64,
}

/// The hash an unredaction names for the text a finding matched.
pub fn finding_hash(text: &str) -> String {
    blake3::Hasher::new_derive_key("butter 2026 unredaction v1")
        .update(text.as_bytes())
        .finalize()
        .to_hex()
        .to_string()
}

impl Redaction {
    pub fn encode(&self) -> String {
        format!(
            "{REDACTION_HEADER}\nchange {}\nevent {}\nreviewer {}\ntime {}\n",
            self.change.to_letters(),
            self.event,
            self.reviewer_name,
            self.time
        )
    }

    fn decode(text: &str) -> Option<Redaction> {
        let fields = fields(
            text,
            REDACTION_HEADER,
            &["change", "event", "reviewer", "time"],
        )?;
        let redaction = Redaction {
            change: ChangeId::from_letters(fields[0])?,
            event: fields[1].parse().ok()?,
            reviewer_name: fields[2].to_owned(),
            time: fields[3].parse().ok()?,
        };
        (redaction.encode() == text).then_some(redaction)
    }
}

impl Unredaction {
    pub fn encode(&self) -> String {
        format!(
            "{UNREDACTION_HEADER}\nchange {}\nevent {}\nrule {}\nhash {}\nreviewer {}\ntime {}\n",
            self.change.to_letters(),
            self.event,
            self.rule,
            self.hash,
            self.reviewer_name,
            self.time
        )
    }

    fn decode(text: &str) -> Option<Unredaction> {
        let keys = ["change", "event", "rule", "hash", "reviewer", "time"];
        let fields = fields(text, UNREDACTION_HEADER, &keys)?;
        let unredaction = Unredaction {
            change: ChangeId::from_letters(fields[0])?,
            event: fields[1].parse().ok()?,
            rule: fields[2].to_owned(),
            hash: fields[3].to_owned(),
            reviewer_name: fields[4].to_owned(),
            time: fields[5].parse().ok()?,
        };
        (unredaction.encode() == text).then_some(unredaction)
    }
}

/// The values of a statement's `key value` lines, which must be exactly
/// `keys` in order after `header`.
fn fields<'a>(text: &'a str, header: &str, keys: &[&str]) -> Option<Vec<&'a str>> {
    let mut lines = text.strip_suffix('\n')?.split('\n');
    if lines.next()? != header {
        return None;
    }
    let mut values = Vec::new();
    for key in keys {
        values.push(lines.next()?.strip_prefix(key)?.strip_prefix(' ')?);
    }
    lines.next().is_none().then_some(values)
}

pub(crate) fn reviewer_name(repo: &Repo) -> Result<String> {
    let name = repo.signature().name;
    if name.contains(['\n', '\r']) {
        return Err(Error::Review(
            "your name can't contain line breaks".to_owned(),
        ));
    }
    Ok(name)
}

/// A redaction of event `index` in `change`'s timeline, by you, now.
pub fn redaction(repo: &Repo, change: &ChangeId, index: u64) -> Result<Redaction> {
    let events = timeline::events(repo, change)?;
    let event = usize::try_from(index)
        .ok()
        .and_then(|index| events.get(index))
        .ok_or_else(|| Error::Review(format!("there's no event #{index}")))?;
    match event.kind.text() {
        None => Err(Error::Review(format!(
            "event #{index} has no text to redact"
        ))),
        Some(REDACTED_TEXT) => Err(Error::Review(format!("event #{index} is already redacted"))),
        Some(_) => Ok(Redaction {
            change: *change,
            event: index,
            reviewer_name: reviewer_name(repo)?,
            time: repo.signature().timestamp.millis,
        }),
    }
}

/// Checks the signature over `redaction`, removes the event's text from
/// the journal, and appends the signed redaction. Returns the reviewer.
pub fn redact(repo: &Repo, redaction: &Redaction, signature: &str) -> Result<Redacted> {
    let text = redaction.encode();
    let reviewer = verify(repo, REDACT_NAMESPACE, &text, signature)?;
    let statement = format!("{text}{}\n", signature.trim_end());
    let marker = Event {
        time: crate::repo::now(),
        actor: person(repo),
        kind: EventKind::Redaction {
            event: redaction.event,
            statement,
        },
        findings: Vec::new(),
    };
    timeline::rewrite(repo, &redaction.change, |events| {
        let index = redaction.event as usize;
        let event = events
            .get_mut(index)
            .ok_or_else(|| Error::Review(format!("there's no event #{index}")))?;
        // Checked again under the lock, in case the timeline changed.
        match event.kind.text() {
            None | Some(REDACTED_TEXT) => {
                return Err(Error::Review(format!(
                    "event #{index} has no text to redact"
                )));
            }
            Some(_) => {}
        }
        event.kind = event.kind.clone().without_text(REDACTED_TEXT);
        event.findings.clear();
        events.push(marker);
        Ok(())
    })?;
    // Damaged journals kept for recovery, and temporary files, still hold
    // the text.
    let copies = timeline::remove_copies(repo, &redaction.change)?;
    Ok(Redacted { reviewer, copies })
}

/// The result of a redaction.
pub struct Redacted {
    pub reviewer: Reviewer,
    /// How many old copies of the journal were deleted with it.
    pub copies: usize,
}

/// The texts that `rule` found in event `index`, in order, without
/// repeats, for choosing which to unredact.
pub fn matches(repo: &Repo, change: &ChangeId, index: u64, rule: &str) -> Result<Vec<String>> {
    let events = timeline::events(repo, change)?;
    let event = usize::try_from(index)
        .ok()
        .and_then(|index| events.get(index))
        .ok_or_else(|| Error::Review(format!("there's no event #{index}")))?;
    let text = event.kind.text().unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    for finding in timeline::findings(repo.scanner(), event) {
        let matched = text
            .get(finding.start as usize..finding.end as usize)
            .unwrap_or_default();
        if finding.rule == rule && !found.iter().any(|known| known == matched) {
            found.push(matched.to_owned());
        }
    }
    Ok(found)
}

/// An unredaction, by you now, of `matched`, text that `rule` found in
/// event `index`. Get the choices from [`matches()`].
pub fn unredaction(
    repo: &Repo,
    change: &ChangeId,
    index: u64,
    rule: &str,
    matched: &str,
) -> Result<Unredaction> {
    if !matches(repo, change, index, rule)?
        .iter()
        .any(|known| known == matched)
    {
        return Err(Error::Review(format!(
            "event #{index} has no such finding by rule {rule:?}"
        )));
    }
    if rule.contains(['\n', '\r']) {
        return Err(Error::Review("that rule name can't be used".to_owned()));
    }
    Ok(Unredaction {
        change: *change,
        event: index,
        rule: rule.to_owned(),
        hash: finding_hash(matched),
        reviewer_name: reviewer_name(repo)?,
        time: repo.signature().timestamp.millis,
    })
}

/// Checks the signature over `unredaction` and appends it to the timeline.
pub fn unredact(repo: &Repo, unredaction: &Unredaction, signature: &str) -> Result<Reviewer> {
    let text = unredaction.encode();
    let reviewer = verify(repo, UNREDACT_NAMESPACE, &text, signature)?;
    let marker = Event {
        time: crate::repo::now(),
        actor: person(repo),
        kind: EventKind::Unredaction {
            event: unredaction.event,
            statement: format!("{text}{}\n", signature.trim_end()),
        },
        findings: Vec::new(),
    };
    timeline::record(repo, &unredaction.change, &[marker])?;
    Ok(reviewer)
}

fn verify(repo: &Repo, namespace: &str, text: &str, signature: &str) -> Result<Reviewer> {
    let (reviewers, _) = trusted_reviewers(repo)?;
    verify_signature(namespace, text, signature, &reviewers)
        .map_err(|why| Error::Review(format!("the signature {why}")))
}

/// The verified redactions and unredactions in a change's timeline.
#[derive(Debug, Default)]
pub struct Marks {
    /// For each redacted event, who redacted it.
    pub redacted_by: HashMap<u64, String>,
    /// For each event, the findings reviewers said aren't secrets, as the
    /// rule and the hash of the matched text, and who said so.
    pub unredacted: HashMap<u64, Vec<(String, String, String)>>,
    /// For each redaction or unredaction event, whether its signature
    /// checked out.
    pub verified: HashMap<u64, bool>,
}

/// Reads and checks the redactions and unredactions in `events`, the
/// timeline of `change`. Ones that don't verify are ignored.
pub fn marks(repo: &Repo, change: &ChangeId, events: &[Event]) -> Result<Marks> {
    let mut marks = Marks::default();
    let has_marks = events.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::Redaction { .. } | EventKind::Unredaction { .. }
        )
    });
    if !has_marks {
        return Ok(marks);
    }
    let (reviewers, _) = trusted_reviewers(repo)?;
    for (position, event) in events.iter().enumerate() {
        let position = position as u64;
        let verified = match &event.kind {
            EventKind::Redaction { event, statement } => split_signed(statement)
                .and_then(|(text, signature)| {
                    let redaction = Redaction::decode(text)?;
                    let ok = redaction.change == *change && redaction.event == *event;
                    let reviewer =
                        verify_signature(REDACT_NAMESPACE, text, signature, &reviewers).ok()?;
                    ok.then(|| marks.redacted_by.insert(*event, reviewer.name))
                })
                .is_some(),
            EventKind::Unredaction { event, statement } => split_signed(statement)
                .and_then(|(text, signature)| {
                    let unredaction = Unredaction::decode(text)?;
                    let ok = unredaction.change == *change && unredaction.event == *event;
                    let reviewer =
                        verify_signature(UNREDACT_NAMESPACE, text, signature, &reviewers).ok()?;
                    ok.then(|| {
                        marks.unredacted.entry(*event).or_default().push((
                            unredaction.rule,
                            unredaction.hash,
                            reviewer.name,
                        ))
                    })
                })
                .is_some(),
            _ => continue,
        };
        marks.verified.insert(position, verified);
    }
    Ok(marks)
}

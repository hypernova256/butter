//! Finds secrets in text, using rules in the gitleaks TOML format.
//!
//! Each rule has a regex, keywords, an optional entropy threshold, and
//! allowlists. A rule's regex runs only on text that contains one of its
//! keywords, found for all rules at once with Aho-Corasick, and is compiled
//! the first time that happens, so a scan of ordinary text compiles nothing.
//!
//! Regexes are matched against bytes with Unicode classes off, so `\w`, `\d`,
//! and `\b` mean ASCII as in Go's RE2, which the rules are written for.

use std::sync::OnceLock;

use aho_corasick::AhoCorasick;
use regex::bytes::{Regex, RegexBuilder};
use serde::Deserialize;

/// Butter's default rules, converted from Betterleaks by `rules/convert.py`.
pub const DEFAULT_RULES: &str = include_str!("../rules/default.toml");

/// The most rules a configuration can add.
const MAX_CUSTOM_RULES: usize = 100;

/// The longest regex a configured rule can have.
const MAX_CUSTOM_REGEX_LEN: usize = 4096;

/// The most memory a compiled rule regex may use. Some rules are large
/// alternations; this bounds them rather than any one finding.
const REGEX_SIZE_LIMIT: usize = 64 << 20;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the secret rules aren't valid: {0}")]
    Parse(#[from] Box<toml::de::Error>),
    #[error("secret rule {rule:?} has an invalid regex: {source}")]
    Regex {
        rule: String,
        source: Box<regex::Error>,
    },
}

/// A rules file in the gitleaks format. Unknown keys are ignored, so
/// existing gitleaks configs load.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RuleSet {
    pub allowlist: Allowlist,
    /// More allowlists, as newer gitleaks configs write them.
    pub allowlists: Vec<Allowlist>,
    pub rules: Vec<Rule>,
}

/// Changes to a rule set from configuration.
#[derive(Debug, Clone, Default)]
pub struct Customization {
    /// Rules to add.
    pub rules: Vec<Rule>,
    /// IDs of rules to turn off.
    pub disabled: Vec<String>,
    /// Findings to ignore everywhere.
    pub allowlists: Vec<Allowlist>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Rule {
    pub id: String,
    pub description: String,
    pub regex: Option<String>,
    /// Which capture group is the secret. Without one, the first group that
    /// matched is, or the whole match if there are no groups.
    pub secret_group: Option<usize>,
    /// The least Shannon entropy, in bits per byte, a secret must have.
    pub entropy: Option<f64>,
    pub keywords: Vec<String>,
    /// Rules scoped to file paths never apply to timeline text.
    pub path: Option<String>,
    pub allowlists: Vec<Allowlist>,
    /// gitleaks' older single allowlist.
    pub allowlist: Option<Allowlist>,
}

/// Findings to ignore.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Allowlist {
    pub regexes: Vec<String>,
    /// What the regexes check: `secret` (the default), `match`, or `line`.
    pub regex_target: Option<String>,
    /// Findings whose secret contains any of these, ignoring case.
    pub stopwords: Vec<String>,
}

impl RuleSet {
    pub fn parse(text: &str) -> Result<RuleSet, Error> {
        toml::from_str(text).map_err(|err| Error::Parse(Box::new(err)))
    }

    pub fn default_rules() -> RuleSet {
        Self::parse(DEFAULT_RULES).expect("the default rules parse")
    }

    /// Applies `custom`. Rules and allowlists that don't compile are left
    /// out, and the returned messages say why.
    pub fn customize(mut self, custom: Customization) -> (RuleSet, Vec<String>) {
        let mut warnings = Vec::new();
        self.rules
            .retain(|rule| !custom.disabled.contains(&rule.id));
        if custom.rules.len() > MAX_CUSTOM_RULES {
            warnings.push(format!(
                "skipped {} secret rules past the first {MAX_CUSTOM_RULES}",
                custom.rules.len() - MAX_CUSTOM_RULES
            ));
        }
        for rule in custom.rules.into_iter().take(MAX_CUSTOM_RULES) {
            if rule
                .regex
                .as_ref()
                .is_some_and(|regex| regex.len() > MAX_CUSTOM_REGEX_LEN)
            {
                warnings.push(format!(
                    "skipped secret rule {:?}: its regex is longer than {MAX_CUSTOM_REGEX_LEN} bytes",
                    rule.id
                ));
                continue;
            }
            if self.rules.iter().any(|known| known.id == rule.id) {
                warnings.push(format!(
                    "skipped secret rule {:?}: a rule with that id already exists",
                    rule.id
                ));
                continue;
            }
            if rule.id.is_empty() {
                warnings.push("skipped a secret rule without an id".to_owned());
                continue;
            }
            let alone = RuleSet {
                rules: vec![rule.clone()],
                ..RuleSet::default()
            };
            match Scanner::new(alone).and_then(|scanner| scanner.check()) {
                Ok(()) => self.rules.push(rule),
                Err(err) => warnings.push(format!("skipped secret rule {:?}: {err}", rule.id)),
            }
        }
        for allowlist in custom.allowlists {
            match compile_allowlist(&allowlist, "allowlist") {
                Ok(_) => self.allowlists.push(allowlist),
                Err(err) => warnings.push(format!("skipped an allowlist: {err}")),
            }
        }
        (self, warnings)
    }
}

/// A secret found in text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The ID of the rule that matched.
    pub rule: String,
    /// The secret's byte range in the text.
    pub start: usize,
    pub end: usize,
}

/// Rules ready to scan with.
pub struct Scanner {
    rules: Vec<CompiledRule>,
    /// Allowlists for every rule.
    allowlists: Vec<CompiledAllowlist>,
    /// Finds every keyword, ignoring ASCII case.
    keywords: AhoCorasick,
    /// For each keyword pattern, the rules it belongs to.
    keyword_rules: Vec<Vec<usize>>,
    /// Rules without keywords, which run on every text.
    always: Vec<usize>,
    /// The rules it was made from, hashed for [`Scanner::fingerprint`] when
    /// first asked, since most scanners never are.
    source: RuleSet,
    fingerprint: OnceLock<[u8; 32]>,
}

struct CompiledRule {
    id: String,
    pattern: String,
    regex: OnceLock<Option<Regex>>,
    secret_group: Option<usize>,
    entropy: Option<f64>,
    allowlists: Vec<CompiledAllowlist>,
}

#[derive(Default)]
struct CompiledAllowlist {
    regexes: Vec<Regex>,
    target: Target,
    stopwords: Vec<String>,
}

#[derive(Default, Clone, Copy)]
enum Target {
    #[default]
    Secret,
    Match,
    Line,
}

impl Scanner {
    /// Prepares `rules`. Allowlist regexes are compiled now and must be
    /// valid; a rule's own regex is compiled when first needed, and a rule
    /// whose regex doesn't compile then never matches. [`Scanner::check`]
    /// compiles them all.
    pub fn new(rules: RuleSet) -> Result<Scanner, Error> {
        let source = rules.clone();
        let mut global_allowlists = vec![compile_allowlist(&rules.allowlist, "allowlist")?];
        for allowlist in &rules.allowlists {
            global_allowlists.push(compile_allowlist(allowlist, "allowlists")?);
        }
        let mut compiled = Vec::new();
        let mut keywords: Vec<String> = Vec::new();
        let mut keyword_rules: Vec<Vec<usize>> = Vec::new();
        let mut always = Vec::new();
        for rule in rules.rules {
            let Some(pattern) = rule.regex else {
                continue;
            };
            if rule.path.is_some() {
                continue;
            }
            let index = compiled.len();
            let mut allowlists = Vec::new();
            for allowlist in rule.allowlists.iter().chain(&rule.allowlist) {
                allowlists.push(compile_allowlist(allowlist, &rule.id)?);
            }
            if rule.keywords.is_empty() {
                always.push(index);
            }
            for keyword in &rule.keywords {
                let keyword = keyword.to_ascii_lowercase();
                match keywords.iter().position(|known| *known == keyword) {
                    Some(at) => keyword_rules[at].push(index),
                    None => {
                        keywords.push(keyword);
                        keyword_rules.push(vec![index]);
                    }
                }
            }
            compiled.push(CompiledRule {
                id: rule.id,
                pattern,
                regex: OnceLock::new(),
                secret_group: rule.secret_group,
                entropy: rule.entropy,
                allowlists,
            });
        }
        let keywords = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(&keywords)
            .expect("keywords are plain strings");
        Ok(Scanner {
            rules: compiled,
            allowlists: global_allowlists,
            keywords,
            keyword_rules,
            always,
            source,
            fingerprint: OnceLock::new(),
        })
    }

    /// A hash of the rules this scanner was made with, and of this version
    /// of the scanner. Scanners with the same fingerprint find the same
    /// things.
    pub fn fingerprint(&self) -> [u8; 32] {
        *self.fingerprint.get_or_init(|| {
            let rules = &self.source;
            *blake3::Hasher::new_derive_key("butter 2026 scan rules v1")
                .update(env!("CARGO_PKG_VERSION").as_bytes())
                .update(&[0])
                .update(format!("{rules:?}").as_bytes())
                .finalize()
                .as_bytes()
        })
    }

    /// Whether one of the rules has this ID.
    pub fn has_rule(&self, id: &str) -> bool {
        self.rules.iter().any(|rule| rule.id == id)
    }

    /// A scanner with butter's default rules.
    pub fn default_rules() -> &'static Scanner {
        static SCANNER: OnceLock<Scanner> = OnceLock::new();
        SCANNER.get_or_init(|| {
            Scanner::new(RuleSet::default_rules()).expect("the default rules compile")
        })
    }

    /// Compiles every rule's regex, reporting the first that fails.
    pub fn check(&self) -> Result<(), Error> {
        for rule in &self.rules {
            compile(&rule.pattern).map_err(|source| Error::Regex {
                rule: rule.id.clone(),
                source: Box::new(source),
            })?;
        }
        Ok(())
    }

    /// The secrets in `text`, sorted by position. When several rules find
    /// the same secret, the finding names the most specific one; findings
    /// that only overlap are all kept, and redaction merges them.
    pub fn scan(&self, text: &str) -> Vec<Finding> {
        let mut candidates = vec![false; self.rules.len()];
        for index in &self.always {
            candidates[*index] = true;
        }
        for found in self.keywords.find_overlapping_iter(text) {
            for index in &self.keyword_rules[found.pattern().as_usize()] {
                candidates[*index] = true;
            }
        }

        let bytes = text.as_bytes();
        let mut findings = Vec::new();
        for (rule, _) in self.rules.iter().zip(&candidates).filter(|(_, hit)| **hit) {
            let Some(regex) = rule.regex.get_or_init(|| compile(&rule.pattern).ok()) else {
                continue;
            };
            for captures in regex.captures_iter(bytes) {
                let whole = captures.get(0).expect("group 0 always matches");
                let secret = match rule.secret_group {
                    Some(group) => captures.get(group),
                    None => captures.iter().skip(1).flatten().next().or(Some(whole)),
                };
                let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
                    continue;
                };
                if rule
                    .entropy
                    .is_some_and(|least| shannon_entropy(secret.as_bytes()) < least)
                {
                    continue;
                }
                let line = line_around(bytes, whole.start(), whole.end());
                let allowed = self
                    .allowlists
                    .iter()
                    .chain(&rule.allowlists)
                    .any(|allowlist| allowlist.allows(secret.as_bytes(), whole.as_bytes(), line));
                if !allowed {
                    // Rules match bytes, so a span can start or end inside
                    // a character; widened to whole characters, every user
                    // can slice the text with it.
                    let mut start = secret.start();
                    while !text.is_char_boundary(start) {
                        start -= 1;
                    }
                    let mut end = secret.end();
                    while !text.is_char_boundary(end) {
                        end += 1;
                    }
                    findings.push(Finding {
                        rule: rule.id.clone(),
                        start,
                        end,
                    });
                }
            }
        }
        if let Some(start) = unterminated_private_key(text) {
            findings.push(Finding {
                rule: "private-key".to_owned(),
                start,
                end: text.len(),
            });
        }
        // One finding per span, naming the most specific rule.
        findings.sort_by_key(|finding| {
            let generic = finding.rule.starts_with("generic");
            (finding.start, finding.end, generic)
        });
        findings.dedup_by(|later, kept| (later.start, later.end) == (kept.start, kept.end));
        findings
    }
}

impl Scanner {
    /// The secrets in JSON text, such as a tool's input. Strings are also
    /// scanned decoded, so a secret written as `\"Bearer ...\"` inside a
    /// command is found as it would be in the command itself. Findings are
    /// byte ranges in `text`.
    pub fn scan_json(&self, text: &str) -> Vec<Finding> {
        let mut findings = self.scan(text);
        let decoded = DecodedJson::new(text);
        if decoded.text != text {
            for finding in self.scan(&decoded.text) {
                findings.push(Finding {
                    rule: finding.rule,
                    start: decoded.starts[finding.start],
                    end: decoded.ends[finding.end - 1],
                });
            }
            findings.sort_by_key(|finding| {
                let generic = finding.rule.starts_with("generic");
                (finding.start, finding.end, generic)
            });
            findings.dedup_by(|later, kept| (later.start, later.end) == (kept.start, kept.end));
        }
        findings
    }
}

/// JSON text with the escapes inside its strings decoded.
struct DecodedJson {
    text: String,
    /// For each byte of `text`, where its character starts in the original.
    starts: Vec<usize>,
    /// For each byte of `text`, where its character ends in the original.
    ends: Vec<usize>,
}

impl DecodedJson {
    fn new(original: &str) -> DecodedJson {
        let mut decoded = DecodedJson {
            text: String::with_capacity(original.len()),
            starts: Vec::with_capacity(original.len()),
            ends: Vec::with_capacity(original.len()),
        };
        let mut in_string = false;
        let mut chars = original.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let (value, end) = if in_string && c == '\\' {
                let Some((_, escape)) = chars.next() else {
                    break;
                };
                if escape == 'u' {
                    let hex: String = (0..4)
                        .filter_map(|_| chars.next().map(|(_, c)| c))
                        .collect();
                    let value = u32::from_str_radix(&hex, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or('\u{fffd}');
                    (value, at + 2 + hex.len())
                } else {
                    let value = match escape {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        other => other,
                    };
                    (value, at + 1 + escape.len_utf8())
                }
            } else {
                if c == '"' {
                    in_string = !in_string;
                }
                (c, at + c.len_utf8())
            };
            decoded.text.push(value);
            for _ in 0..value.len_utf8() {
                decoded.starts.push(at);
                decoded.ends.push(end);
            }
        }
        decoded
    }
}

/// Where a private key starts, if one is never ended, such as one cut off
/// by truncation: everything from its header on is secret.
fn unterminated_private_key(text: &str) -> Option<usize> {
    let header = text.rfind("-----BEGIN ")?;
    let line_end = text[header..]
        .find('\n')
        .map_or(text.len(), |at| header + at);
    let is_private_key = text[header..line_end].contains("PRIVATE KEY");
    let ended = text[header..].contains("-----END ");
    (is_private_key && !ended).then_some(header)
}

impl CompiledAllowlist {
    fn allows(&self, secret: &[u8], whole: &[u8], line: &[u8]) -> bool {
        let target = match self.target {
            Target::Secret => secret,
            Target::Match => whole,
            Target::Line => line,
        };
        if self.regexes.iter().any(|regex| regex.is_match(target)) {
            return true;
        }
        let lower = secret.to_ascii_lowercase();
        self.stopwords.iter().any(|word| {
            lower
                .windows(word.len().max(1))
                .any(|window| window == word.as_bytes())
        })
    }
}

fn compile_allowlist(allowlist: &Allowlist, owner: &str) -> Result<CompiledAllowlist, Error> {
    let mut regexes = Vec::new();
    for pattern in &allowlist.regexes {
        regexes.push(compile(pattern).map_err(|source| Error::Regex {
            rule: owner.to_owned(),
            source: Box::new(source),
        })?);
    }
    let target = match allowlist.regex_target.as_deref() {
        Some("match") => Target::Match,
        Some("line") => Target::Line,
        _ => Target::Secret,
    };
    Ok(CompiledAllowlist {
        regexes,
        target,
        stopwords: allowlist
            .stopwords
            .iter()
            .filter(|word| !word.is_empty())
            .map(|word| word.to_ascii_lowercase())
            .collect(),
    })
}

fn compile(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(&escape_literal_braces(pattern))
        .unicode(false)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
}

/// Escapes each `{` that doesn't start a repetition such as `{2}` or
/// `{2,5}`. Go's RE2 reads those as literal braces; Rust's regex rejects them.
fn escape_literal_braces(pattern: &str) -> String {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let mut in_class = false;
    let mut index = 0;
    while index < bytes.len() {
        let rest = &pattern[index..];
        let c = rest.chars().next().expect("index is on a char boundary");
        match c {
            '\\' => {
                // Copy the escape and the character it escapes.
                let escaped = rest[1..].chars().next().map_or(0, char::len_utf8);
                out.push_str(&rest[..1 + escaped]);
                index += 1 + escaped;
                continue;
            }
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '{' if !in_class && !is_repetition(&rest[1..]) => {
                out.push_str("\\{");
                index += 1;
                continue;
            }
            _ => {}
        }
        out.push(c);
        index += c.len_utf8();
    }
    out
}

/// Whether `rest`, just after a `{`, is `n}`, `n,}`, or `n,m}`.
fn is_repetition(rest: &str) -> bool {
    let Some(end) = rest.find('}') else {
        return false;
    };
    let mut parts = rest[..end].splitn(2, ',');
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match (parts.next(), parts.next()) {
        (Some(min), None) => digits(min),
        (Some(min), Some(max)) => digits(min) && (max.is_empty() || digits(max)),
        _ => false,
    }
}

/// The line containing `start..end`, extended to the nearest line breaks.
fn line_around(text: &[u8], start: usize, end: usize) -> &[u8] {
    let line_start = text[..start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let line_end = text[end..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(text.len(), |at| end + at);
    &text[line_start..line_end]
}

/// Shannon entropy in bits per byte.
fn shannon_entropy(bytes: &[u8]) -> f64 {
    let mut counts = [0usize; 256];
    for byte in bytes {
        counts[*byte as usize] += 1;
    }
    let len = bytes.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let p = *count as f64 / len;
            -p * p.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_follow_the_rules() {
        let scanner = |disabled: &[&str]| {
            let custom = Customization {
                disabled: disabled.iter().map(|id| (*id).to_owned()).collect(),
                ..Customization::default()
            };
            Scanner::new(RuleSet::default_rules().customize(custom).0).unwrap()
        };
        assert_eq!(scanner(&[]).fingerprint(), scanner(&[]).fingerprint());
        assert_ne!(
            scanner(&[]).fingerprint(),
            scanner(&["github-pat"]).fingerprint()
        );
    }

    fn rule_ids(text: &str) -> Vec<String> {
        Scanner::default_rules()
            .scan(text)
            .into_iter()
            .map(|finding| finding.rule)
            .collect()
    }

    #[test]
    fn every_default_rule_compiles() {
        let scanner = Scanner::default_rules();
        scanner.check().unwrap();
        assert!(scanner.rules.len() > 400, "{}", scanner.rules.len());
    }

    #[test]
    fn finds_common_secrets() {
        let github = "token: ghp_8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A";
        let findings = Scanner::default_rules().scan(github);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].rule, "github-pat");
        assert_eq!(&github[findings[0].start..findings[0].end], &github[7..]);

        // Built at runtime so the fake key doesn't trip push protection.
        let aws = format!("export AWS_ACCESS_KEY_ID={}{}", "AKIA", "Q3FZK7RTXWB2N4LM");
        assert!(!rule_ids(&aws).is_empty());
    }

    #[test]
    fn skips_examples_and_low_entropy_values() {
        assert!(rule_ids("AKIAIOSFODNN7EXAMPLE").is_empty());
        assert!(rule_ids("ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_empty());
        assert!(rule_ids("Just a normal sentence about tokens and keys.").is_empty());
    }

    #[test]
    fn custom_rules_use_the_gitleaks_format() {
        let rules = RuleSet::parse(
            r#"
            [[rules]]
            id = "butter-test"
            regex = '''butter_([a-z0-9]{8})'''
            keywords = ["butter_"]
            [[rules.allowlists]]
            stopwords = ["allowed"]

            [[rules]]
            id = "path-only"
            path = '''\.env$'''
            regex = "x"
            "#,
        )
        .unwrap();
        let scanner = Scanner::new(rules).unwrap();
        let text = "a butter_ab12cd34 and butter_xallowed";
        let findings = scanner.scan(text);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(&text[findings[0].start..findings[0].end], "ab12cd34");
    }

    #[test]
    fn braces_that_arent_repetitions_are_literal() {
        assert_eq!(
            escape_literal_braces(r"^\$(?:\d+|{\d+})$"),
            r"^\$(?:\d+|\{\d+})$"
        );
        assert_eq!(escape_literal_braces(r"a{2,5}[{]\{"), r"a{2,5}[{]\{");
        assert!(compile(r"^\$\{\{[ \t]*\w+}}$").is_ok());
    }

    #[test]
    fn finds_secrets_escaped_inside_json_strings() {
        let token = ["xq7Lm2Rt9Vw4Ny8Kb3Pc6", "Hd1Fj5Sg0Ue2AzQwErT"].concat();
        let input = serde_json::json!({
            "command": format!("curl -H \"Authorization: Bearer {token}\" https://example.com")
        })
        .to_string();
        let findings = Scanner::default_rules().scan_json(&input);
        assert!(
            findings
                .iter()
                .any(|finding| input[finding.start..finding.end].contains(&token)),
            "{findings:?} in {input}"
        );
    }

    #[test]
    fn an_unterminated_private_key_is_secret_to_the_end() {
        let text = "here:\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA";
        let findings = Scanner::default_rules().scan(text);
        assert!(
            findings
                .iter()
                .any(|finding| finding.start == 6 && finding.end == text.len()),
            "{findings:?}"
        );
    }

    #[test]
    fn customizing_adds_disables_and_allowlists_rules() {
        let custom = Customization {
            rules: RuleSet::parse(
                r#"
                [[rules]]
                id = "acme-token"
                regex = '''acme_[a-z0-9]{12}'''
                keywords = ["acme_"]

                [[rules]]
                id = "broken"
                regex = '''(unclosed'''
                "#,
            )
            .unwrap()
            .rules,
            disabled: vec!["github-pat".to_owned()],
            allowlists: vec![Allowlist {
                stopwords: vec!["acme_testtesttest".to_owned()],
                ..Allowlist::default()
            }],
        };
        let (rules, warnings) = RuleSet::default_rules().customize(custom);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("broken"));
        let scanner = Scanner::new(rules).unwrap();
        let ids = |text: &str| -> Vec<String> {
            scanner
                .scan(text)
                .into_iter()
                .map(|finding| finding.rule)
                .collect()
        };
        assert_eq!(ids("key acme_a1b2c3d4e5f6"), ["acme-token"]);
        assert!(ids("key acme_testtesttest").is_empty());
        let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
        assert!(!ids(&token).contains(&"github-pat".to_owned()));
    }

    #[test]
    fn configured_rules_cant_replace_defaults_or_grow_without_bound() {
        let rule = |id: &str, regex: String| Rule {
            id: id.to_owned(),
            regex: Some(regex),
            ..Rule::default()
        };
        let mut rules = vec![
            rule("github-pat", "x".to_owned()),
            rule("huge", "a".repeat(5000)),
        ];
        rules.extend((0..120).map(|index| rule(&format!("r{index}"), "abc".to_owned())));
        let (set, warnings) = RuleSet::default_rules().customize(Customization {
            rules,
            ..Customization::default()
        });
        let all = warnings.join("\n");
        assert!(all.contains("past the first 100"), "{all}");
        assert!(
            all.contains("\"github-pat\": a rule with that id already exists"),
            "{all}"
        );
        assert!(all.contains("\"huge\": its regex is longer"), "{all}");
        assert_eq!(
            set.rules
                .iter()
                .filter(|rule| rule.id == "github-pat")
                .count(),
            1
        );
    }

    #[test]
    fn entropy_is_in_bits_per_byte() {
        assert_eq!(shannon_entropy(b"aaaa"), 0.0);
        assert_eq!(shannon_entropy(b"abcd"), 2.0);
    }
}

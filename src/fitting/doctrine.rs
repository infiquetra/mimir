//! Doctrine packs, readiness reply tokens and the organizer seat tally
//! (#696). Pure: text in, values out. No egui, state, network or database.
//!
//! A pack is a compendium of EFT blocks and Ship DNA lines, optionally
//! grouped by `#` directives:
//!
//! ```text
//! # Doctrine: Shield brawl
//! # Revision: 3
//! # Staging: Jita IV-4 · Caldari Navy Assembly Plant
//! # Form-up: 2026-11-29T19:00:00Z
//! # Role: Tackle x2
//! [Rifter, Tackle]
//! Damage Control II
//!
//! [Slasher, Tackle alternate]
//! ```
//!
//! The first fit under a role is its primary hull. Later fits under the same
//! role are permitted alternatives. Without any `# Role` line every fit is
//! its own one-seat role.
//!
//! The plan revision binds a reply to exact pack content: the organizer's
//! revision label plus a digest of the roles, seats and fit lines. Editing a
//! fit therefore changes the revision and invalidates earlier replies.

use super::eft::{
    split_fit_blocks, EftImportOutcome, ImportFatal, ImportIssueKind, ImportedFitting,
};
use crate::names::FittingTypes;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

pub const MAX_PACK_BYTES: usize = 262_144;
pub const MAX_PACK_FITS: usize = 64;
pub const MAX_PACK_ROLES: usize = 32;
/// An EVE fleet holds at most 256 pilots.
pub const MAX_ROLE_SEATS: u32 = 256;
pub const MAX_REPLY_BYTES: usize = 512;
pub const MAX_REPLIES: usize = 1_024;
/// A reply never outlives its plan by more than this.
pub const MAX_REPLY_HORIZON_SECS: i64 = 30 * 86_400;
/// Lifetime of a reply when the pack names no form-up time.
pub const DEFAULT_REPLY_SECS: i64 = 86_400;

const DEFAULT_NAME: &str = "Doctrine pack";
const DEFAULT_LABEL: &str = "1";
const DIGEST_HEX: usize = 12;
const KEY_HEX: usize = 24;
const EXPIRY_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// Names and roles travel into copied summaries and reply tokens, so they
/// are limited to letters, digits and plain punctuation. That keeps chat
/// mentions, markup, spreadsheet formulas and control characters out.
pub fn safe_label(text: &str, max: usize) -> bool {
    let count = text.chars().count();
    (1..=max).contains(&count)
        && text.trim() == text
        && !text.starts_with(['-', '+', '.', '\''])
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || " -_/&+.()'·".contains(c))
        && !text.contains("  ")
}

fn safe_revision_label(text: &str) -> bool {
    (1..=16).contains(&text.len())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Drop everything `safe_label` refuses. Used only for names taken from a
/// fit header, where arbitrary player text is normal.
fn scrub_label(text: &str, max: usize) -> String {
    let kept: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_/&+.()'·".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect();
    let joined = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    joined
        .trim_start_matches(['-', '+', '.', '\'', ' '])
        .chars()
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

#[derive(Debug, Clone)]
pub struct DoctrineFit {
    pub fit: ImportedFitting,
    /// The fit's own text, kept for the exported plan file.
    pub source: String,
}

/// One pasted line that names nothing in the bundled item catalogue. Each
/// stays its own entry: it is never merged with another line, counted as a
/// resolved item or treated as a structural error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownItem {
    /// Line inside the fit's own text, counting its header as line 1.
    pub line: usize,
    /// The pasted name, reduced to letters, digits and plain punctuation.
    pub text: String,
}

/// The only import problems a loaded pack may carry: the line is well
/// formed, but the bundled catalogue cannot name its item.
fn catalogue_gap(kind: ImportIssueKind) -> bool {
    matches!(
        kind,
        ImportIssueKind::UnknownName
            | ImportIssueKind::AmbiguousName
            | ImportIssueKind::UnknownCharge
            | ImportIssueKind::AmbiguousCharge
            | ImportIssueKind::UnknownTypeId
    )
}

impl DoctrineFit {
    pub fn unknown_items(&self) -> Vec<UnknownItem> {
        self.fit
            .report
            .issues
            .iter()
            .map(|issue| UnknownItem {
                line: issue.line,
                text: scrub_label(&issue.text, 64),
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct DoctrineRole {
    pub name: String,
    pub seats: u32,
    /// Primary hull first, then the permitted alternatives.
    pub fits: Vec<DoctrineFit>,
}

#[derive(Debug, Clone)]
pub struct DoctrinePack {
    pub name: String,
    /// The organizer's own revision label, for example `3`.
    pub label: String,
    /// Label plus content digest. This is the reply token's `plan_revision`.
    pub revision: String,
    pub staging: Option<String>,
    pub form_up: Option<i64>,
    pub roles: Vec<DoctrineRole>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackError {
    Empty,
    TooLarge,
    TooManyFits,
    TooManyRoles,
    UnknownDirective(usize),
    DuplicateDirective(usize),
    BadName(usize),
    BadRevision(usize),
    BadStaging(usize),
    BadFormUp(usize),
    BadSeats(usize),
    DuplicateRole(usize),
    FitOutsideRole(usize),
    RoleWithoutFit(String),
    Fit(usize, ImportFatal),
    /// A fit line that is malformed, not merely unknown to the catalogue.
    FitLine(usize, ImportIssueKind),
    /// Same doctrine and revision label as the loaded pack, different
    /// content. The organizer has to bump the label.
    RevisionConflict,
}

impl PackError {
    pub fn message(&self) -> String {
        match self {
            Self::Empty => "Paste a doctrine pack with at least one fit.".into(),
            Self::TooLarge => "Doctrine pack is larger than 256 KiB.".into(),
            Self::TooManyFits => format!("Doctrine pack has more than {MAX_PACK_FITS} fits."),
            Self::TooManyRoles => format!("Doctrine pack has more than {MAX_PACK_ROLES} roles."),
            Self::UnknownDirective(line) => format!("Line {line}: unknown # directive."),
            Self::DuplicateDirective(line) => format!("Line {line}: directive given twice."),
            Self::BadName(line) => {
                format!("Line {line}: use letters, digits and plain punctuation in names.")
            }
            Self::BadRevision(line) => {
                format!("Line {line}: revision takes up to 16 letters, digits, dots or dashes.")
            }
            Self::BadStaging(line) => format!("Line {line}: staging station name is not usable."),
            Self::BadFormUp(line) => {
                format!("Line {line}: form-up time must look like 2026-11-29T19:00:00Z.")
            }
            Self::BadSeats(line) => {
                format!("Line {line}: seats must be between 1 and {MAX_ROLE_SEATS}.")
            }
            Self::DuplicateRole(line) => format!("Line {line}: role name is already used."),
            Self::FitOutsideRole(line) => {
                format!("Line {line}: fit appears before the first # Role line.")
            }
            Self::RoleWithoutFit(role) => format!("Role {role} has no fit."),
            Self::Fit(line, fatal) => format!("Fit at line {line}: {}", fatal.message()),
            Self::FitLine(line, kind) => format!("Line {line}: {}.", kind.reason()),
            Self::RevisionConflict => {
                "This pack reuses a loaded revision label with different content. \
                 Bump the revision or clear the loaded pack first."
                    .into()
            }
        }
    }
}

struct RoleDraft {
    name: String,
    seats: u32,
    line: usize,
    text: String,
    first_line: usize,
}

fn directive(line: &str) -> Option<(String, &str)> {
    let rest = line.strip_prefix('#')?.trim();
    let (key, value) = rest.split_once(':')?;
    Some((key.trim().to_ascii_lowercase(), value.trim()))
}

/// A trailing ` xN` is a seat count. Anything after ` x` that starts like a
/// number has to be a whole count from 1 to 256: `x0`, `x-2`, `x+3`, `x2.5`
/// and `x 4` are refused, never read as part of the name with one seat.
fn parse_role(value: &str, line: usize) -> Result<(String, u32), PackError> {
    let split = value
        .rfind(" x")
        .into_iter()
        .chain(value.rfind(" X"))
        .max()
        .map(|at| (&value[..at], &value[at + 2..]));
    let (name, seats) = match split {
        Some((name, count))
            if count
                .trim_start()
                .starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') =>
        {
            let seats = Some(count)
                .filter(|text| text.chars().all(|c| c.is_ascii_digit()))
                .and_then(|text| text.parse::<u32>().ok())
                .filter(|n| (1..=MAX_ROLE_SEATS).contains(n))
                .ok_or(PackError::BadSeats(line))?;
            (name.trim(), seats)
        }
        _ => (value, 1),
    };
    if !safe_label(name, 48) {
        return Err(PackError::BadName(line));
    }
    Ok((name.to_string(), seats))
}

fn parse_form_up(value: &str) -> Option<i64> {
    let at = value.parse::<DateTime<Utc>>().ok()?.timestamp();
    (at > 0).then_some(at)
}

fn stamp(at: i64) -> Option<String> {
    Some(
        DateTime::<Utc>::from_timestamp(at, 0)?
            .format(EXPIRY_FORMAT)
            .to_string(),
    )
}

fn digest_line(line: &str) -> String {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl DoctrinePack {
    /// Parse and validate a whole pack. Any malformed directive, role, seat
    /// count, quantity, fit line or unreadable hull refuses the pack, so
    /// nothing partial is ever loaded or pinned. The one thing a loaded fit
    /// may still carry is a well-formed line the bundled catalogue cannot
    /// name: see `DoctrineFit::unknown_items`.
    pub fn parse(text: &str, types: &FittingTypes) -> Result<Self, PackError> {
        if text.len() > MAX_PACK_BYTES {
            return Err(PackError::TooLarge);
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let body = normalized.strip_prefix('\u{FEFF}').unwrap_or(&normalized);
        let (mut name, mut label, mut staging, mut form_up) = (None, None, None, None);
        let mut drafts: Vec<RoleDraft> = Vec::new();
        let mut loose = String::new();
        let mut loose_line = 0;
        for (index, raw) in body.split('\n').enumerate() {
            let line_no = index + 1;
            let line = raw.trim();
            if !line.starts_with('#') {
                let (target, first) = match drafts.last_mut() {
                    Some(role) => (&mut role.text, &mut role.first_line),
                    None => (&mut loose, &mut loose_line),
                };
                if !line.is_empty() && *first == 0 {
                    *first = line_no;
                }
                // Keep line numbers aligned with the pasted text.
                if *first != 0 {
                    target.push_str(line);
                    target.push('\n');
                }
                continue;
            }
            let (key, value) = directive(line).ok_or(PackError::UnknownDirective(line_no))?;
            let duplicate = PackError::DuplicateDirective(line_no);
            match key.as_str() {
                "doctrine" => {
                    if !safe_label(value, 64) {
                        return Err(PackError::BadName(line_no));
                    }
                    if name.replace(value.to_string()).is_some() {
                        return Err(duplicate);
                    }
                }
                "revision" => {
                    if !safe_revision_label(value) {
                        return Err(PackError::BadRevision(line_no));
                    }
                    if label.replace(value.to_string()).is_some() {
                        return Err(duplicate);
                    }
                }
                "staging" => {
                    if !safe_label(value, 100) {
                        return Err(PackError::BadStaging(line_no));
                    }
                    if staging.replace(value.to_string()).is_some() {
                        return Err(duplicate);
                    }
                }
                "form-up" | "form up" | "formup" => {
                    let at = parse_form_up(value).ok_or(PackError::BadFormUp(line_no))?;
                    if form_up.replace(at).is_some() {
                        return Err(duplicate);
                    }
                }
                "role" => {
                    let (role, seats) = parse_role(value, line_no)?;
                    if drafts.iter().any(|d| d.name.eq_ignore_ascii_case(&role)) {
                        return Err(PackError::DuplicateRole(line_no));
                    }
                    if drafts.len() >= MAX_PACK_ROLES {
                        return Err(PackError::TooManyRoles);
                    }
                    drafts.push(RoleDraft {
                        name: role,
                        seats,
                        line: line_no,
                        text: String::new(),
                        first_line: 0,
                    });
                }
                _ => return Err(PackError::UnknownDirective(line_no)),
            }
        }
        let explicit = !drafts.is_empty();
        if explicit && loose_line != 0 {
            return Err(PackError::FitOutsideRole(loose_line));
        }
        let mut total = 0;
        let mut read = |text: &str, offset: usize| -> Result<Vec<DoctrineFit>, PackError> {
            let mut fits = Vec::new();
            for block in split_fit_blocks(text) {
                total += 1;
                if total > MAX_PACK_FITS {
                    return Err(PackError::TooManyFits);
                }
                let line = offset + block.line - 1;
                match super::parse_import(&block.text, types) {
                    EftImportOutcome::Imported(fit) => {
                        if let Some(bad) = fit
                            .report
                            .issues
                            .iter()
                            .find(|issue| !catalogue_gap(issue.kind))
                        {
                            let at = line + bad.line.saturating_sub(1);
                            return Err(PackError::FitLine(at, bad.kind));
                        }
                        if fit.ship_type_id <= 0
                            || fit.items.iter().any(|i| i.type_id <= 0 || i.quantity <= 0)
                        {
                            return Err(PackError::FitLine(line, ImportIssueKind::InvalidQuantity));
                        }
                        fits.push(DoctrineFit {
                            fit,
                            source: block.text,
                        });
                    }
                    EftImportOutcome::Failed(fatal) => return Err(PackError::Fit(line, fatal)),
                }
            }
            Ok(fits)
        };
        let mut roles = Vec::new();
        if explicit {
            for draft in drafts {
                let fits = read(&draft.text, draft.first_line.max(draft.line))?;
                if fits.is_empty() {
                    return Err(PackError::RoleWithoutFit(draft.name));
                }
                roles.push(DoctrineRole {
                    name: draft.name,
                    seats: draft.seats,
                    fits,
                });
            }
        } else {
            for entry in read(&loose, loose_line)? {
                let mut role = scrub_label(&entry.fit.name, 48);
                if role.is_empty() {
                    role = scrub_label(&entry.fit.ship_name, 48);
                }
                if role.is_empty()
                    || roles
                        .iter()
                        .any(|r: &DoctrineRole| r.name.eq_ignore_ascii_case(&role))
                {
                    return Err(PackError::DuplicateRole(loose_line));
                }
                if roles.len() >= MAX_PACK_ROLES {
                    return Err(PackError::TooManyRoles);
                }
                roles.push(DoctrineRole {
                    name: role,
                    seats: 1,
                    fits: vec![entry],
                });
            }
        }
        if roles.is_empty() {
            return Err(PackError::Empty);
        }
        let mut pack = Self {
            name: name.unwrap_or_else(|| DEFAULT_NAME.to_string()),
            label: label.unwrap_or_else(|| DEFAULT_LABEL.to_string()),
            revision: String::new(),
            staging,
            form_up,
            roles,
        };
        pack.revision = format!("{}.{}", pack.label, pack.digest());
        tracing::debug!(
            "[FITTING] doctrine pack parsed roles={} fits={}",
            pack.roles.len(),
            pack.fits().count()
        );
        Ok(pack)
    }

    pub fn fits(&self) -> impl Iterator<Item = &DoctrineFit> {
        self.roles.iter().flat_map(|role| &role.fits)
    }

    pub fn role(&self, name: &str) -> Option<&DoctrineRole> {
        self.roles.iter().find(|role| role.name == name)
    }

    pub fn unresolved_lines(&self) -> usize {
        self.fits().map(|f| f.fit.report.issues.len()).sum()
    }

    /// Whitespace, letter case and line endings in fit lines do not change
    /// the digest. Roles, seats, order and any item line do.
    fn digest(&self) -> String {
        let mut hash = Sha256::new();
        let mut put = |line: String| {
            hash.update(line.as_bytes());
            hash.update(b"\n");
        };
        put("vardis.doctrine.v1".into());
        put(format!("doctrine:{}", self.name));
        put(format!("revision:{}", self.label));
        put(format!("staging:{}", self.staging.as_deref().unwrap_or("")));
        put(format!(
            "form-up:{}",
            self.form_up.map(|t| t.to_string()).unwrap_or_default()
        ));
        for role in &self.roles {
            put(format!("role:{}:{}", role.name, role.seats));
            for fit in &role.fits {
                put("fit".into());
                for line in fit.source.lines().filter(|l| !l.trim().is_empty()) {
                    put(digest_line(line));
                }
            }
        }
        hex(&hash.finalize())[..DIGEST_HEX].to_string()
    }

    /// Same doctrine and label, different content.
    pub fn conflicts_with(&self, other: &Self) -> bool {
        self.name == other.name && self.label == other.label && self.revision != other.revision
    }

    /// The compact plan file an organizer shares. Parsing it again yields
    /// the same revision.
    pub fn plan_text(&self) -> String {
        let mut out = format!("# Doctrine: {}\n# Revision: {}\n", self.name, self.label);
        if let Some(staging) = &self.staging {
            out.push_str(&format!("# Staging: {staging}\n"));
        }
        if let Some(at) = self.form_up.and_then(stamp) {
            out.push_str(&format!("# Form-up: {at}\n"));
        }
        for role in &self.roles {
            out.push_str(&format!("# Role: {} x{}\n", role.name, role.seats));
            for fit in &role.fits {
                out.push_str(&fit.source);
                out.push_str("\n\n");
            }
        }
        out.truncate(out.trim_end().len());
        out.push('\n');
        out
    }

    /// A file name made only of lowercase letters, digits, dots and dashes.
    pub fn plan_file_name(&self) -> String {
        let slug: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug
            .split('-')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let slug = if slug.is_empty() { "doctrine" } else { &slug };
        format!("{slug}-{}.txt", self.revision.to_ascii_lowercase())
    }

    /// Chat-ready plan summary. Only the plan's own names, catalogue hull
    /// names and seat counts appear, never a reply key or a pilot.
    pub fn summary(&self, seats: Option<&[RoleSeats]>) -> String {
        let mut out = format!("{} · revision {}\n", self.name, self.revision);
        let mut heading = Vec::new();
        if let Some(at) = self
            .form_up
            .and_then(|t| DateTime::<Utc>::from_timestamp(t, 0))
        {
            heading.push(format!("Form-up {} UTC", at.format("%Y-%m-%d %H:%M")));
        }
        if let Some(staging) = &self.staging {
            heading.push(format!("Staging {staging}"));
        }
        if !heading.is_empty() {
            out.push_str(&heading.join(" · "));
            out.push('\n');
        }
        for (index, role) in self.roles.iter().enumerate() {
            let hulls = role
                .fits
                .iter()
                .map(|f| scrub_label(&f.fit.ship_name, 48))
                .collect::<Vec<_>>();
            let mut line = format!(
                "{} · {} {} · {}",
                role.name,
                role.seats,
                if role.seats == 1 { "seat" } else { "seats" },
                hulls[0]
            );
            if hulls.len() > 1 {
                line.push_str(&format!(" (or {})", hulls[1..].join(", ")));
            }
            if let Some(row) = seats.and_then(|s| s.get(index)) {
                line.push_str(&format!(
                    " · {} ready, {} preparing, {} vacant",
                    row.ready, row.preparing, row.vacant
                ));
            }
            out.push_str(&line);
            out.push('\n');
        }
        out.push_str(
            "Reply with a Vardis readiness token for this revision. Replies are self-reported.\n",
        );
        out
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a pilot chooses to tell an organizer. Nothing finer leaves Vardis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessTier {
    Ready,
    MissingStock,
    SkillGap,
    Withdrawn,
}

impl ReadinessTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready to undock",
            Self::MissingStock => "Missing stock",
            Self::SkillGap => "Skill gap",
            Self::Withdrawn => "Withdrawn",
        }
    }
}

mod expiry {
    use super::{stamp, NaiveDateTime, EXPIRY_FORMAT};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(at: &i64, out: S) -> Result<S::Ok, S::Error> {
        match stamp(*at) {
            Some(text) => out.serialize_str(&text),
            None => Err(serde::ser::Error::custom("expiry out of range")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<i64, D::Error> {
        let text = String::deserialize(input)?;
        NaiveDateTime::parse_from_str(&text, EXPIRY_FORMAT)
            .map(|at| at.and_utc().timestamp())
            .map_err(|_| D::Error::custom("expiry format"))
    }
}

/// The whole outgoing reply. These five fields are the allowlist: a token
/// is built from nothing else, and a pasted token with any other field is
/// refused. There is deliberately no pilot, account, location, wallet or
/// credential field to fill in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyToken {
    pub plan_revision: String,
    pub selected_role: String,
    pub readiness_tier: ReadinessTier,
    #[serde(with = "expiry")]
    pub expires_at: i64,
    pub response_key: String,
}

/// One install answers one plan with one key. The key is a digest of a
/// random local secret and the plan revision, so it cannot be traced to a
/// character or linked across plans.
pub fn response_key(secret: &[u8; 32], plan_revision: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"vardis.doctrine.reply.v1\0");
    hash.update(secret);
    hash.update(b"\0");
    hash.update(plan_revision.as_bytes());
    hex(&hash.finalize())[..KEY_HEX].to_string()
}

fn valid_revision(text: &str) -> bool {
    text.rsplit_once('.').is_some_and(|(label, digest)| {
        safe_revision_label(label)
            && digest.len() == DIGEST_HEX
            && digest
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    })
}

fn valid_key(text: &str) -> bool {
    text.len() == KEY_HEX
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// When a reply issued at `now` lapses. A newer reply always carries a
/// later expiry, which is how an organizer tells a fresh answer from a
/// replayed one without a sixth field. With a form-up time the reply lasts
/// until form-up plus one second for every minute since replies to it could
/// first be issued (at most twelve hours past form-up). Without one, or
/// after it, the reply lasts a day from the moment it is issued.
pub fn reply_expiry(form_up: Option<i64>, now: i64) -> Option<i64> {
    let limit = now.checked_add(MAX_REPLY_HORIZON_SECS)?;
    match form_up {
        Some(at) if at > limit => Some(limit),
        Some(at) if at > now => {
            let open = at.checked_sub(MAX_REPLY_HORIZON_SECS)?;
            at.checked_add(now.checked_sub(open)? / 60)
        }
        _ => now.checked_add(DEFAULT_REPLY_SECS),
    }
}

impl ReplyToken {
    /// Build a reply for one role of one plan. The inputs are the plan, the
    /// chosen role and tier, the local secret and the clock: no character
    /// data can reach the token through this signature. `after` is the
    /// expiry of the last reply this install issued for the plan, so two
    /// answers given within the same minute still differ.
    pub fn issue(
        pack: &DoctrinePack,
        role: &str,
        tier: ReadinessTier,
        secret: &[u8; 32],
        now: i64,
        after: Option<i64>,
    ) -> Option<Self> {
        pack.role(role)?;
        let limit = now.checked_add(MAX_REPLY_HORIZON_SECS)?;
        let mut expires_at = reply_expiry(pack.form_up, now)?;
        if let Some(last) = after {
            expires_at = expires_at.max(last.checked_add(1)?);
        }
        if expires_at > limit {
            return None;
        }
        let token = Self {
            plan_revision: pack.revision.clone(),
            selected_role: role.to_string(),
            readiness_tier: tier,
            expires_at,
            response_key: response_key(secret, &pack.revision),
        };
        token.well_formed().then_some(token)
    }

    fn well_formed(&self) -> bool {
        valid_revision(&self.plan_revision)
            && safe_label(&self.selected_role, 48)
            && valid_key(&self.response_key)
            && self.expires_at > 0
    }

    /// The exact text that is previewed and copied.
    pub fn render(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Accept only the canonical rendering: five known fields, no extras,
    /// no duplicates, no alternate spellings of the same value.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_matches('`').trim();
        if text.is_empty() || text.len() > MAX_REPLY_BYTES {
            return None;
        }
        let token: Self = serde_json::from_str(text).ok()?;
        (token.well_formed() && token.render() == text).then_some(token)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    NoPlan,
    Invalid,
    RevisionMismatch,
    Expired,
    UnknownRole,
    Duplicate,
    /// An earlier reply from a responder whose later reply is already held.
    Superseded,
    Full,
}

impl Rejection {
    pub fn message(self) -> &'static str {
        match self {
            Self::NoPlan => "Pin a doctrine revision before adding replies.",
            Self::Invalid => "Not a Vardis readiness reply. Nothing was added.",
            Self::RevisionMismatch => {
                "Reply is for a different plan revision. Ask for a fresh reply."
            }
            Self::Expired => "Reply has expired. Nothing was added.",
            Self::UnknownRole => "Reply names a role this plan does not have.",
            Self::Duplicate => "Reply already counted. Nothing was added.",
            Self::Superseded => {
                "An earlier reply from this responder. Their later reply stays. Nothing was added."
            }
            Self::Full => "Reply list is full. Remove the plan to start again.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepted {
    Added,
    /// The same responder answered again: the earlier seat is released.
    Replaced,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleSeats {
    pub role: String,
    pub required: u32,
    pub ready: u32,
    pub preparing: u32,
    pub vacant: u32,
    pub spare: u32,
}

/// Self-reported replies against one pinned plan revision. Nothing here is
/// verified: it is kept apart from checks of the organizer's own pilots.
#[derive(Debug, Clone, Default)]
pub struct Tally {
    plan: Option<Arc<DoctrinePack>>,
    /// The latest reply per response key, so one responder holds at most one
    /// seat. A withdrawn or expired reply stays here: it is what refuses a
    /// replay of the responder's earlier replies.
    replies: BTreeMap<String, ReplyToken>,
}

impl PartialEq for Tally {
    fn eq(&self, other: &Self) -> bool {
        self.plan.as_ref().map(|p| &p.revision) == other.plan.as_ref().map(|p| &p.revision)
            && self.replies == other.replies
    }
}

impl Tally {
    pub fn plan(&self) -> Option<&DoctrinePack> {
        self.plan.as_deref()
    }

    /// The pinned plan without copying it, for per-frame rendering.
    pub fn shared_plan(&self) -> Option<Arc<DoctrinePack>> {
        self.plan.clone()
    }

    pub fn replies(&self) -> usize {
        self.replies.len()
    }

    /// Pin a revision. A changed revision drops every earlier reply, and the
    /// count of dropped replies is returned. A pack that reuses the pinned
    /// label with different content is refused before anything changes.
    pub fn pin(&mut self, pack: DoctrinePack) -> Result<usize, PackError> {
        let mut dropped = 0;
        if let Some(current) = &self.plan {
            if pack.conflicts_with(current) {
                return Err(PackError::RevisionConflict);
            }
            if current.revision != pack.revision {
                dropped = self.replies.len();
            }
        }
        if dropped > 0 {
            self.replies.clear();
        }
        tracing::debug!(
            "[CORP] doctrine plan pinned roles={} stale_replies={dropped}",
            pack.roles.len()
        );
        self.plan = Some(Arc::new(pack));
        Ok(dropped)
    }

    pub fn unpin(&mut self) {
        *self = Self::default();
    }

    /// Every check a reply must pass. Takes `&self`: a refused reply cannot
    /// have changed the tally.
    pub fn check(&self, text: &str, now: i64) -> Result<(ReplyToken, Accepted), Rejection> {
        let plan = self.plan.as_deref().ok_or(Rejection::NoPlan)?;
        let token = ReplyToken::parse(text).ok_or(Rejection::Invalid)?;
        if token.plan_revision != plan.revision {
            return Err(Rejection::RevisionMismatch);
        }
        if token.expires_at <= now {
            return Err(Rejection::Expired);
        }
        if now
            .checked_add(MAX_REPLY_HORIZON_SECS)
            .is_none_or(|limit| token.expires_at > limit)
        {
            return Err(Rejection::Invalid);
        }
        if plan.role(&token.selected_role).is_none() {
            return Err(Rejection::UnknownRole);
        }
        match self.replies.get(&token.response_key) {
            Some(held) if *held == token => Err(Rejection::Duplicate),
            // Every reply a responder issues expires later than their last.
            // One that does not is an earlier reply being pasted again, for
            // example a Ready reply replayed after its sender withdrew.
            Some(held) if token.expires_at <= held.expires_at => Err(Rejection::Superseded),
            Some(_) => Ok((token, Accepted::Replaced)),
            None if self.replies.len() >= MAX_REPLIES => Err(Rejection::Full),
            None => Ok((token, Accepted::Added)),
        }
    }

    pub fn accept(&mut self, text: &str, now: i64) -> Result<Accepted, Rejection> {
        let (token, outcome) = self.check(text, now).inspect_err(|reason| {
            tracing::debug!("[CORP] readiness reply refused reason={reason:?}");
        })?;
        self.replies.insert(token.response_key.clone(), token);
        tracing::debug!(
            "[CORP] readiness reply counted replies={}",
            self.replies.len()
        );
        Ok(outcome)
    }

    fn live(&self, now: i64) -> impl Iterator<Item = &ReplyToken> {
        self.replies.values().filter(move |r| r.expires_at > now)
    }

    /// Seat coverage from replies that have not expired or withdrawn.
    pub fn seats(&self, now: i64) -> Vec<RoleSeats> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        plan.roles
            .iter()
            .map(|role| {
                let mut row = RoleSeats {
                    role: role.name.clone(),
                    required: role.seats,
                    ..Default::default()
                };
                for reply in self.live(now).filter(|r| r.selected_role == role.name) {
                    match reply.readiness_tier {
                        ReadinessTier::Ready => row.ready += 1,
                        ReadinessTier::MissingStock | ReadinessTier::SkillGap => row.preparing += 1,
                        ReadinessTier::Withdrawn => {}
                    }
                }
                let claimed = row.ready + row.preparing;
                row.vacant = row.required.saturating_sub(claimed);
                row.spare = claimed.saturating_sub(row.required);
                row
            })
            .collect()
    }

    pub fn expired(&self, now: i64) -> usize {
        self.replies.len() - self.live(now).count()
    }

    pub fn withdrawn(&self, now: i64) -> usize {
        self.live(now)
            .filter(|r| r.readiness_tier == ReadinessTier::Withdrawn)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_795_000_000;
    const SECRET: [u8; 32] = [7; 32];

    fn types() -> std::sync::Arc<FittingTypes> {
        FittingTypes::shared_bundled().unwrap()
    }

    fn pack_text(module: &str) -> String {
        format!(
            "# Doctrine: Shield brawl\n# Revision: 3\n# Role: Tackle x3\n\
             [Rifter, Tackle]\n{module}\n\n[Slasher, Tackle alternate]\n\
             # Role: Scout\n587:2048;1::\n"
        )
    }

    fn pack(module: &str) -> DoctrinePack {
        DoctrinePack::parse(&pack_text(module), &types()).unwrap()
    }

    fn reply(plan: &DoctrinePack, role: &str, tier: ReadinessTier, who: u8) -> String {
        reply_at(plan, role, tier, who, NOW)
    }

    fn reply_at(plan: &DoctrinePack, role: &str, tier: ReadinessTier, who: u8, at: i64) -> String {
        ReplyToken::issue(plan, role, tier, &[who; 32], at, None)
            .unwrap()
            .render()
    }

    #[test]
    fn fleet_fit_check_pack_groups_roles_seats_and_alternate_hulls() {
        let plan = pack("Damage Control II");
        assert_eq!(
            (plan.name.as_str(), plan.label.as_str()),
            ("Shield brawl", "3")
        );
        assert_eq!(plan.roles.len(), 2);
        let tackle = &plan.roles[0];
        assert_eq!((tackle.name.as_str(), tackle.seats), ("Tackle", 3));
        let hulls: Vec<_> = tackle
            .fits
            .iter()
            .map(|f| f.fit.ship_name.as_str())
            .collect();
        assert_eq!(hulls, ["Rifter", "Slasher"]);
        assert_eq!(plan.roles[1].seats, 1);
        assert_eq!(plan.roles[1].fits[0].fit.ship_name, "Rifter");
        assert_eq!(plan.unresolved_lines(), 0);

        // A plain compendium without directives: one seat per fit.
        let plain = DoctrinePack::parse(
            "[Rifter, Brawler]\nDamage Control II\n\n[Slasher, Fast tackle]\n",
            &types(),
        )
        .unwrap();
        let names: Vec<_> = plain.roles.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Brawler", "Fast tackle"]);
        assert!(plain.roles.iter().all(|r| r.seats == 1));
    }

    #[test]
    fn fleet_fit_check_plan_file_round_trips_to_the_same_revision() {
        let plan = pack("Damage Control II");
        let again = DoctrinePack::parse(&plan.plan_text(), &types()).unwrap();
        assert_eq!(again.revision, plan.revision);
        // Line endings, padding and letter case do not move the revision.
        let noisy = pack_text("  damage   control ii  ").replace('\n', "\r\n");
        assert_eq!(
            DoctrinePack::parse(&noisy, &types()).unwrap().revision,
            plan.revision
        );
        // An edited fit does, even under the same label.
        let edited = pack("Damage Control I");
        assert_ne!(edited.revision, plan.revision);
        assert!(edited.conflicts_with(&plan));
        assert!(valid_revision(&plan.revision));
    }

    #[test]
    fn fleet_fit_check_plan_file_name_is_a_plain_slug() {
        let plan = pack("Damage Control II");
        assert_eq!(
            plan.plan_file_name(),
            format!("shield-brawl-{}.txt", plan.revision)
        );
        let odd = DoctrinePack::parse("# Doctrine: Über/../Fleet\n[Rifter, A]", &types()).unwrap();
        let name = odd.plan_file_name();
        assert!(name.starts_with("ber-fleet-1."), "{name}");
        assert!(!name.contains('/') && !name.contains(".."));
    }

    #[test]
    fn fleet_fit_check_malformed_packs_are_refused_whole() {
        let cases: [(&str, PackError); 9] = [
            ("", PackError::Empty),
            ("# Doctrine: Brawl\n", PackError::Empty),
            ("# Colour: red\n[Rifter, A]", PackError::UnknownDirective(1)),
            ("# Role: Tackle x0\n[Rifter, A]", PackError::BadSeats(1)),
            ("# Role: @everyone\n[Rifter, A]", PackError::BadName(1)),
            ("# Doctrine: =SUM(A1)\n[Rifter, A]", PackError::BadName(1)),
            (
                "# Role: A\n[Rifter, A]\n# Role: a\n[Rifter, B]",
                PackError::DuplicateRole(3),
            ),
            ("# Role: A\n", PackError::RoleWithoutFit("A".into())),
            (
                "[Rifter, A]\n# Role: B\n[Rifter, B]",
                PackError::FitOutsideRole(1),
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                DoctrinePack::parse(text, &types()).unwrap_err(),
                expected,
                "{text}"
            );
        }
        assert!(matches!(
            DoctrinePack::parse("# Role: A\n\n[Not A Hull, A]", &types()),
            Err(PackError::Fit(3, ImportFatal::ShipUnknown))
        ));
        assert_eq!(
            DoctrinePack::parse("# Form-up: tomorrow\n[Rifter, A]", &types()).unwrap_err(),
            PackError::BadFormUp(1)
        );
        let big = format!("[Rifter, A]\n{}", "x".repeat(MAX_PACK_BYTES));
        assert_eq!(
            DoctrinePack::parse(&big, &types()).unwrap_err(),
            PackError::TooLarge
        );
    }

    #[test]
    fn fleet_fit_check_bad_seat_counts_are_refused_never_read_as_one_seat() {
        for suffix in [
            "x0", "x-2", "x+3", "x2.5", "x 4", "x257", "X0", "X-1", "x1 extra",
        ] {
            let text = format!("# Role: Tackle {suffix}\n[Rifter, A]");
            assert_eq!(
                DoctrinePack::parse(&text, &types()).unwrap_err(),
                PackError::BadSeats(1),
                "{suffix}"
            );
        }
        // A real count in either letter case, and a name that only ends in x.
        for (value, name, seats) in [
            ("Tackle x2", "Tackle", 2),
            ("Tackle X256", "Tackle", 256),
            ("Wing x", "Wing x", 1),
            ("Flex", "Flex", 1),
        ] {
            let text = format!("# Role: {value}\n[Rifter, A]");
            let plan = DoctrinePack::parse(&text, &types()).unwrap();
            assert_eq!(
                (plan.roles[0].name.as_str(), plan.roles[0].seats),
                (name, seats)
            );
        }
    }

    #[test]
    fn fleet_fit_check_bad_quantities_and_malformed_fit_lines_refuse_the_pack() {
        use ImportIssueKind::{BracketedLine, InvalidQuantity, MalformedChargeLine, StackedModule};
        for (line, kind) in [
            ("Rifter x0", InvalidQuantity),
            ("Rifter x-5", InvalidQuantity),
            ("Rifter x99999999999999999999", InvalidQuantity),
            ("Damage Control II x-1", InvalidQuantity),
            ("Damage Control II x2", StackedModule),
            ("Damage Control II,", MalformedChargeLine),
            ("[Spare parts]", BracketedLine),
        ] {
            let text = format!("# Doctrine: Brawl\n# Role: Tackle x2\n[Rifter, A]\n{line}\n");
            let refused = DoctrinePack::parse(&text, &types()).unwrap_err();
            assert_eq!(refused, PackError::FitLine(4, kind), "{line}");
            assert!(refused.message().starts_with("Line 4: "), "{line}");
            // Nothing is pinned from a refused pack either.
            let mut tally = Tally::default();
            assert!(DoctrinePack::parse(&text, &types())
                .and_then(|plan| tally.pin(plan))
                .is_err());
            assert!(tally.plan().is_none());
        }
        // A bad segment in a Ship DNA line is refused the same way.
        assert!(matches!(
            DoctrinePack::parse("# Role: Scout\n587:2048;0::\n", &types()),
            Err(PackError::FitLine(2, _))
        ));
    }

    #[test]
    fn fleet_fit_check_unknown_catalogue_items_stay_distinct_on_their_fit() {
        let plan = pack(
            "Definitely Not A Module\nDamage Control II\nAnother Mystery Part\n\
             Definitely Not A Module\nThird <b>Unknown</b> Thing x4",
        );
        assert_eq!(plan.unresolved_lines(), 4);
        let fit = &plan.roles[0].fits[0];
        // One entry per pasted line, in order, never merged or counted as
        // a resolved item.
        assert_eq!(
            fit.unknown_items(),
            [
                (2, "Definitely Not A Module"),
                (4, "Another Mystery Part"),
                (5, "Definitely Not A Module"),
                (6, "Third b Unknown /b Thing x4"),
            ]
            .map(|(line, text)| UnknownItem {
                line,
                text: text.into()
            })
        );
        assert_eq!(fit.fit.items.len(), 1);
        assert!(plan.roles[0].fits[1].unknown_items().is_empty());
        // The plan file keeps the organizer's own lines.
        assert!(plan.plan_text().contains("Another Mystery Part"));
    }

    #[test]
    fn fleet_fit_check_reply_preview_is_exactly_the_five_allowlisted_fields() {
        let plan = pack("Damage Control II");
        let token = ReplyToken::issue(
            &plan,
            "Tackle",
            ReadinessTier::MissingStock,
            &SECRET,
            NOW,
            None,
        )
        .unwrap();
        let text = token.render();
        let key = response_key(&SECRET, &plan.revision);
        assert_eq!(
            text,
            format!(
                "{{\"plan_revision\":\"{}\",\"selected_role\":\"Tackle\",\
                 \"readiness_tier\":\"missing_stock\",\
                 \"expires_at\":\"2026-11-19T11:06:40Z\",\"response_key\":\"{key}\"}}",
                plan.revision
            )
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let fields: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            fields,
            [
                "expires_at",
                "plan_revision",
                "readiness_tier",
                "response_key",
                "selected_role"
            ]
        );
        assert_eq!(ReplyToken::parse(&text), Some(token.clone()));
        assert_eq!(ReplyToken::parse(&format!("`{text}`\n")), Some(token));
        // The key is scoped to the plan: another revision, another key.
        let other = pack("Damage Control I");
        assert_ne!(response_key(&SECRET, &other.revision), key);
        assert_ne!(response_key(&[8; 32], &plan.revision), key);
        assert!(
            ReplyToken::issue(&plan, "Logistics", ReadinessTier::Ready, &SECRET, NOW, None)
                .is_none()
        );
    }

    #[test]
    fn fleet_fit_check_every_later_reply_expires_later() {
        let text = format!(
            "# Form-up: 2026-11-20T19:00:00Z\n{}",
            pack_text("Damage Control II")
        );
        let plan = DoctrinePack::parse(&text, &types()).unwrap();
        let at = plan.form_up.unwrap();
        let issue = |now, after| {
            ReplyToken::issue(&plan, "Scout", ReadinessTier::Ready, &SECRET, now, after)
                .map(|token| token.expires_at)
        };
        // Before form-up a reply lasts until shortly after it.
        let first = issue(NOW, None).unwrap();
        assert!((at..=at + 43_200).contains(&first), "{first}");
        // A reply a minute later, a day later and after form-up each expire
        // later than the one before, with no stored counter.
        let mut last = first;
        for now in [NOW + 60, NOW + 86_400, at - 1, at, at + 5, at + 86_400] {
            let next = issue(now, None).unwrap();
            assert!(next > last, "{now}");
            assert!(next > now && next <= now + MAX_REPLY_HORIZON_SECS);
            last = next;
        }
        assert_eq!(issue(at + 5, None), Some(at + 5 + DEFAULT_REPLY_SECS));
        // Two answers inside one minute differ through `after`.
        assert_eq!(issue(NOW + 1, None), Some(first));
        assert_eq!(issue(NOW + 1, Some(first)), Some(first + 1));
        // A form-up beyond the horizon is capped, and nothing is issued
        // past the cap.
        assert_eq!(
            reply_expiry(Some(i64::MAX), NOW),
            Some(NOW + MAX_REPLY_HORIZON_SECS)
        );
        let far = NOW - MAX_REPLY_HORIZON_SECS - 86_400;
        assert_eq!(issue(far, None), Some(far + MAX_REPLY_HORIZON_SECS));
        assert_eq!(issue(far, Some(far + MAX_REPLY_HORIZON_SECS)), None);
        assert_eq!(reply_expiry(None, i64::MAX), None);
    }

    #[test]
    fn fleet_fit_check_invalid_replies_are_refused_before_any_change() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        assert_eq!(
            tally.accept(&reply(&plan, "Tackle", ReadinessTier::Ready, 1), NOW),
            Err(Rejection::NoPlan)
        );
        tally.pin(plan.clone()).unwrap();
        tally
            .accept(&reply(&plan, "Tackle", ReadinessTier::Ready, 1), NOW)
            .unwrap();
        let before = tally.clone();
        let good = reply(&plan, "Tackle", ReadinessTier::Ready, 2);
        let extra = good.replace('}', ",\"character_name\":\"Alt\"}");
        let unknown_role = good.replace("\"Tackle\"", "\"Logistics\"");
        let far = good.replace("2026-11-19", "2027-11-19");
        let spaced = good.replace(':', ": ");
        let long = format!("{good}{}", " ".repeat(MAX_REPLY_BYTES));
        for (text, reason) in [
            ("", Rejection::Invalid),
            ("hello", Rejection::Invalid),
            (extra.as_str(), Rejection::Invalid),
            (spaced.as_str(), Rejection::Invalid),
            (far.as_str(), Rejection::Invalid),
            (unknown_role.as_str(), Rejection::UnknownRole),
        ] {
            assert_eq!(tally.accept(text, NOW), Err(reason), "{text}");
            assert_eq!(tally, before);
        }
        // Padding is trimmed, never parsed.
        assert!(tally.check(&long, NOW).is_ok());
        // Expired at the instant of expiry.
        let expiry = ReplyToken::parse(&good).unwrap().expires_at;
        assert_eq!(tally.accept(&good, expiry), Err(Rejection::Expired));
        assert_eq!(tally, before);
    }

    #[test]
    fn fleet_fit_check_stale_plan_revision_is_refused_before_any_change() {
        let old = pack("Damage Control II");
        let new = pack("Damage Control I");
        let mut tally = Tally::default();
        tally.pin(new.clone()).unwrap();
        let before = tally.clone();
        let stale = reply(&old, "Tackle", ReadinessTier::Ready, 1);
        assert_eq!(tally.accept(&stale, NOW), Err(Rejection::RevisionMismatch));
        assert_eq!(tally, before);
        assert_eq!(tally.seats(NOW)[0].vacant, 3);

        // Re-pinning the pinned label with other content is a conflict.
        let mut pinned = Tally::default();
        pinned.pin(old.clone()).unwrap();
        pinned.accept(&stale, NOW).unwrap();
        let held = pinned.clone();
        assert_eq!(pinned.pin(new), Err(PackError::RevisionConflict));
        assert_eq!(pinned, held);

        // A bumped label is a new revision: earlier replies are dropped.
        let bumped = DoctrinePack::parse(
            &pack_text("Damage Control I").replace(": 3", ": 4"),
            &types(),
        )
        .unwrap();
        assert_eq!(pinned.pin(bumped), Ok(1));
        assert_eq!(pinned.replies(), 0);
        assert_eq!(pinned.accept(&stale, NOW), Err(Rejection::RevisionMismatch));
        assert_eq!(pinned.seats(NOW)[0].vacant, 3);
    }

    #[test]
    fn fleet_fit_check_duplicate_reply_leaves_one_vacancy_of_three() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        let first = reply(&plan, "Tackle", ReadinessTier::Ready, 1);
        let second = reply(&plan, "Tackle", ReadinessTier::SkillGap, 2);
        assert_eq!(tally.accept(&first, NOW), Ok(Accepted::Added));
        assert_eq!(tally.accept(&second, NOW), Ok(Accepted::Added));
        let before = tally.clone();
        assert_eq!(tally.accept(&first, NOW), Err(Rejection::Duplicate));
        assert_eq!(
            tally.accept(&format!("  `{second}` "), NOW),
            Err(Rejection::Duplicate)
        );
        assert_eq!(tally, before);
        let seats = &tally.seats(NOW)[0];
        assert_eq!(
            (seats.required, seats.ready, seats.preparing, seats.vacant),
            (3, 1, 1, 1)
        );
    }

    #[test]
    fn fleet_fit_check_one_responder_key_never_holds_two_seats() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        let tackle = reply(&plan, "Tackle", ReadinessTier::Ready, 1);
        let scout = reply_at(&plan, "Scout", ReadinessTier::Ready, 1, NOW + 60);
        assert_eq!(tally.accept(&tackle, NOW), Ok(Accepted::Added));
        assert_eq!(tally.accept(&scout, NOW + 60), Ok(Accepted::Replaced));
        let seats = tally.seats(NOW + 60);
        assert_eq!((seats[0].ready, seats[1].ready), (0, 1));
        assert_eq!(seats.iter().map(|s| s.ready + s.preparing).sum::<u32>(), 1);
        assert_eq!(tally.replies(), 1);
    }

    #[test]
    fn fleet_fit_check_replayed_reply_after_withdrawal_is_refused_before_any_change() {
        let dated = format!(
            "# Form-up: 2026-11-20T19:00:00Z\n{}",
            pack_text("Damage Control II")
        );
        for plan in [
            pack("Damage Control II"),
            DoctrinePack::parse(&dated, &types()).unwrap(),
        ] {
            let mut tally = Tally::default();
            tally.pin(plan.clone()).unwrap();
            let ready = reply(&plan, "Scout", ReadinessTier::Ready, 1);
            let leave = reply_at(&plan, "Scout", ReadinessTier::Withdrawn, 1, NOW + 60);
            assert_eq!(tally.accept(&ready, NOW), Ok(Accepted::Added));
            assert_eq!(tally.accept(&leave, NOW + 60), Ok(Accepted::Replaced));
            assert_eq!(tally.seats(NOW + 60)[1].vacant, 1);
            // The original Ready reply is still unexpired and well formed.
            let before = tally.clone();
            assert!(ReplyToken::parse(&ready).unwrap().expires_at > NOW + 120);
            assert_eq!(tally.accept(&ready, NOW + 120), Err(Rejection::Superseded));
            assert_eq!(tally.accept(&leave, NOW + 120), Err(Rejection::Duplicate));
            assert_eq!(tally, before);
            let seats = &tally.seats(NOW + 120)[1];
            assert_eq!((seats.ready, seats.vacant), (0, 1));
            // Only a reply issued after the withdrawal takes the seat back.
            let back = reply_at(&plan, "Scout", ReadinessTier::Ready, 1, NOW + 180);
            assert_eq!(tally.accept(&back, NOW + 180), Ok(Accepted::Replaced));
            assert_eq!(tally.seats(NOW + 180)[1].ready, 1);
            assert_eq!(tally.accept(&ready, NOW + 240), Err(Rejection::Superseded));
            assert_eq!(tally.accept(&leave, NOW + 240), Err(Rejection::Superseded));
            assert_eq!(tally.seats(NOW + 240)[1].ready, 1);
        }
    }

    #[test]
    fn fleet_fit_check_replayed_reply_after_role_change_is_refused_before_any_change() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        let tackle = reply(&plan, "Tackle", ReadinessTier::Ready, 1);
        let scout = reply_at(&plan, "Scout", ReadinessTier::MissingStock, 1, NOW + 60);
        tally.accept(&tackle, NOW).unwrap();
        assert_eq!(tally.accept(&scout, NOW + 60), Ok(Accepted::Replaced));
        let before = tally.clone();
        assert_eq!(tally.accept(&tackle, NOW + 61), Err(Rejection::Superseded));
        assert_eq!(tally, before);
        let seats = tally.seats(NOW + 61);
        assert_eq!((seats[0].ready, seats[0].vacant), (0, 3));
        assert_eq!((seats[1].preparing, seats[1].vacant), (1, 0));
        // A same-second answer for another role cannot be told from a
        // replay, so it is refused rather than guessed at.
        let same = reply_at(&plan, "Tackle", ReadinessTier::Ready, 1, NOW + 60);
        assert_eq!(tally.accept(&same, NOW + 61), Err(Rejection::Superseded));
        // Another responder's replies are unaffected.
        let other = reply(&plan, "Tackle", ReadinessTier::Ready, 2);
        assert_eq!(tally.accept(&other, NOW + 61), Ok(Accepted::Added));
        // The held reply still refuses replays after it expires itself.
        let later = NOW + 60 + DEFAULT_REPLY_SECS;
        assert_eq!(tally.expired(later), 2);
        assert_eq!(tally.accept(&tackle, later), Err(Rejection::Expired));
        assert_eq!(tally.replies(), 2);
    }

    #[test]
    fn fleet_fit_check_withdrawn_and_expired_replies_free_their_seats() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        for who in 1..=3 {
            tally
                .accept(&reply(&plan, "Tackle", ReadinessTier::Ready, who), NOW)
                .unwrap();
        }
        assert_eq!(tally.seats(NOW)[0].vacant, 0);
        let leave = reply_at(&plan, "Tackle", ReadinessTier::Withdrawn, 2, NOW + 1);
        assert_eq!(tally.accept(&leave, NOW), Ok(Accepted::Replaced));
        let seats = &tally.seats(NOW)[0];
        assert_eq!((seats.ready, seats.vacant), (2, 1));
        assert_eq!(tally.withdrawn(NOW), 1);
        // A fourth responder oversubscribes nothing: one seat was freed.
        tally
            .accept(&reply(&plan, "Tackle", ReadinessTier::Ready, 4), NOW)
            .unwrap();
        assert_eq!(tally.seats(NOW)[0].spare, 0);
        // Counted replies stop counting once they expire.
        let later = NOW + 1 + DEFAULT_REPLY_SECS;
        assert_eq!(tally.seats(later)[0].vacant, 3);
        assert_eq!(tally.expired(later), 4);
    }

    #[test]
    fn fleet_fit_check_summary_carries_plan_names_and_counts_only() {
        let plan = pack("Damage Control II");
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        let text = reply(&plan, "Tackle", ReadinessTier::Ready, 1);
        tally.accept(&text, NOW).unwrap();
        let summary = plan.summary(Some(&tally.seats(NOW)));
        assert!(summary.starts_with(&format!("Shield brawl · revision {}\n", plan.revision)));
        assert!(summary
            .contains("Tackle · 3 seats · Rifter (or Slasher) · 1 ready, 0 preparing, 2 vacant"));
        assert!(summary.contains("Scout · 1 seat · Rifter · 0 ready, 0 preparing, 1 vacant"));
        let key = ReplyToken::parse(&text).unwrap().response_key;
        assert!(!summary.contains(&key));
        assert!(!summary.contains('@') && !summary.contains('`'));
    }
}

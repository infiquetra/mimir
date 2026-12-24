//! Local iCalendar snapshots. Importing a file does not establish a subscription.

use chrono::{DateTime, Datelike};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io, path::Path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// Stable internal identity. Only its digest leaves the app.
    pub key: String,
    pub at: i64,
    pub sequence: u32,
    pub cancelled: bool,
    /// Public copy. Keep pilot and asset names in `private` instead.
    pub title: String,
    pub description: String,
    /// Resolved display names only. Never pass credentials or raw identifiers.
    pub private: Option<String>,
}

fn utc(seconds: i64) -> Result<String, &'static str> {
    DateTime::from_timestamp(seconds, 0)
        .filter(|dt| (1..=9999).contains(&dt.year()))
        .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
        .ok_or("Calendar date is outside the supported range")
}

// Escape RFC 5545 TEXT before folding. Count UTF-8 octets including the space
// at the start of each continuation line and never split a character.
fn text(out: &mut String, prefix: &str, value: &str) {
    out.push_str(prefix);
    let mut width = prefix.len();
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        let mut buf = [0; 4];
        let escaped: &str = match ch {
            '\\' => r"\\",
            ',' => r"\,",
            ';' => r"\;",
            '\r' => {
                chars.next_if_eq(&'\n');
                r"\n"
            }
            '\n' | '\u{2028}' | '\u{2029}' => r"\n",
            c if c.is_control() => " ",
            c => c.encode_utf8(&mut buf),
        };
        if width + escaped.len() > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push_str(escaped);
        width += escaped.len();
    }
    out.push_str("\r\n");
}

pub fn render(events: &[Event], now: i64, include_private: bool) -> Result<String, &'static str> {
    if events.is_empty() {
        return Err("No deadlines to export");
    }
    let stamp = utc(now)?;
    let mut keys = HashSet::new();
    let mut out =
        String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Vardis//Deadlines//EN\r\n");
    for event in events {
        if event.key.trim().is_empty() || !keys.insert(&event.key) {
            return Err("Missing or repeated calendar event identity");
        }
        if event.sequence > i32::MAX as u32 {
            return Err("Calendar revision is outside the supported range");
        }
        let uid = Sha256::digest(event.key.as_bytes());
        let at = utc(event.at)?;
        let sequence = event.sequence;
        out.push_str(&format!(
            "BEGIN:VEVENT\r\nUID:vardis-{uid:x}\r\nDTSTAMP:{stamp}\r\nDTSTART:{at}\r\n\
             SEQUENCE:{sequence}\r\nCLASS:PRIVATE\r\nTRANSP:TRANSPARENT\r\n"
        ));
        if event.cancelled {
            out.push_str("STATUS:CANCELLED\r\nSUMMARY:Deadline cancelled\r\n");
        } else {
            out.push_str("STATUS:CONFIRMED\r\n");
            text(&mut out, "SUMMARY:", &event.title);
            let mut description = event.description.clone();
            if include_private {
                if let Some(detail) = &event.private {
                    description.push('\n');
                    description.push_str(detail);
                }
            }
            text(&mut out, "DESCRIPTION:", &description);
        }
        out.push_str("END:VEVENT\r\n");
    }
    out.push_str("END:VCALENDAR\r\n");
    Ok(out)
}

/// Publish a complete snapshot without replacing any existing directory entry.
#[cfg(unix)]
pub fn write_new(path: &Path, content: &str) -> io::Result<()> {
    use rustix::fs::{self, AtFlags, Mode, OFlags, CWD};
    use std::{fs::File, io::Write, os::unix::ffi::OsStrExt, path::Component};

    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid calendar file path");
    let name = path
        .file_name()
        .filter(|name| path.as_os_str().as_bytes().ends_with(name.as_bytes()))
        .ok_or_else(invalid)?;
    let parent = path.parent().ok_or_else(invalid)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let base = if parent.is_absolute() { "/" } else { "." };
    let mut dir = fs::openat(CWD, base, flags, Mode::empty())?;
    for part in parent.components() {
        match part {
            Component::Normal(name) => dir = fs::openat(&dir, name, flags, Mode::empty())?,
            Component::RootDir | Component::CurDir => (),
            _ => return Err(invalid()),
        }
    }

    // Both names are relative to the same pinned directory. linkat fails if
    // the destination exists, even if it is a dangling symbolic link.
    let tmp = format!(".vardis-{:032x}.tmp", rand::random::<u128>());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = File::from(fs::openat(
        &dir,
        tmp.as_str(),
        flags,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            fs::linkat(&dir, tmp.as_str(), &dir, name, AtFlags::empty()).map_err(Into::into)
        });
    let cleanup = fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty());
    result?;
    cleanup?;
    tracing::debug!("[UI] saved local deadline calendar");
    Ok(())
}

/// Publish a complete snapshot without replacing any existing file. A path
/// through a link is refused. The user's own folders are private on Windows.
#[cfg(not(unix))]
pub fn write_new(path: &Path, content: &str) -> io::Result<()> {
    use std::io::Write;
    if crate::storage::private_file_exists(path)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let mut file = std::fs::File::create_new(path)?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written?;
    tracing::debug!("[UI] saved local deadline calendar");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn job() -> Event {
        Event {
            key: "job:123456789".into(),
            at: 1_700_000_000,
            sequence: 0,
            cancelled: false,
            title: "Industry job".into(),
            description: "Production complete".into(),
            private: Some("Aster Vale".into()),
        }
    }

    fn parse(snapshot: &str) -> Vec<HashMap<String, String>> {
        assert!(snapshot.ends_with("END:VCALENDAR\r\n"));
        for line in snapshot.split("\r\n") {
            assert!(line.len() <= 75 && !line.chars().any(char::is_control));
        }
        let unfolded = snapshot.replace("\r\n ", "");
        let mut lines = unfolded.lines();
        assert_eq!(lines.next(), Some("BEGIN:VCALENDAR"));
        let mut events = vec![];
        while let Some(line) = lines.next() {
            if line == "BEGIN:VEVENT" {
                let mut fields = HashMap::new();
                loop {
                    let property = lines.next().unwrap();
                    if property == "END:VEVENT" {
                        break;
                    }
                    let (key, value) = property.split_once(':').unwrap();
                    assert!(fields.insert(key.to_owned(), value.to_owned()).is_none());
                }
                events.push(fields);
            }
        }
        events
    }

    #[test]
    fn deadline_digest_calendar_escapes_and_folds_private_text() {
        let mut event = job();
        let name = "星🚀".repeat(30);
        event.private = Some(format!(
            "Aster, Vale; \\{name}\r\nEND:VEVENT\rBEGIN:VALARM\nX:\0"
        ));
        let redacted = render(std::slice::from_ref(&event), 0, false).unwrap();
        assert!(!redacted.contains("Aster") && !redacted.contains("123456789"));
        let visible = render(&[event], 0, true).unwrap();
        assert!(visible.contains("\r\n "));
        let events = parse(&visible);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["UID"], parse(&redacted)[0]["UID"]);
        assert_eq!(events[0]["CLASS"], "PRIVATE");
        assert_eq!(events[0]["SUMMARY"], "Industry job");
        assert_eq!(
            events[0]["DESCRIPTION"],
            format!(r"Production complete\nAster\, Vale\; \\{name}\nEND:VEVENT\nBEGIN:VALARM\nX: ")
        );
    }

    #[test]
    fn deadline_digest_calendar_distinguishes_simultaneous_jobs_and_revisions() {
        let other = Event {
            key: "job:other".into(),
            ..job()
        };
        let initial = parse(&render(&[job(), other], 0, false).unwrap());
        assert_eq!(initial.len(), 2);
        assert_ne!(initial[0]["UID"], initial[1]["UID"]);
        assert_eq!(initial[0]["DTSTART"], "20231114T221320Z");
        assert_eq!(initial[0]["SEQUENCE"], "0");
        let mut changed = job();
        changed.at += 3600;
        changed.sequence = 1;
        let updated = parse(&render(std::slice::from_ref(&changed), 1, false).unwrap());
        assert_eq!(updated[0]["UID"], initial[0]["UID"]);
        assert_eq!(updated[0]["DTSTAMP"], "19700101T000001Z");
        assert_eq!(updated[0]["DTSTART"], "20231114T231320Z");
        assert_eq!(updated[0]["SEQUENCE"], "1");
        changed.cancelled = true;
        changed.sequence = 2;
        let snapshot = render(&[changed], 2, true).unwrap();
        let cancelled = parse(&snapshot);
        assert_eq!(cancelled[0]["UID"], initial[0]["UID"]);
        assert_eq!(cancelled[0]["SEQUENCE"], "2");
        assert_eq!(cancelled[0]["STATUS"], "CANCELLED");
        assert!(!snapshot.contains("Industry") && !snapshot.contains("Aster"));
        assert!(!cancelled[0].contains_key("DESCRIPTION"));
    }

    #[test]
    fn deadline_digest_calendar_rejects_invalid_snapshots() {
        assert!(render(&[], 0, false).is_err());
        assert!(render(&[job(), job()], 0, false).is_err());
        assert!(render(&[job()], i64::MAX, false).is_err());
        let mut bad = job();
        bad.at = 253_402_300_800; // first second in year 10000
        assert!(render(&[bad], 0, false).is_err());
        let mut bad = job();
        bad.sequence = u32::MAX;
        assert!(render(&[bad], 0, false).is_err());
    }

    #[test]
    fn deadline_digest_calendar_never_replaces_a_file_or_creates_a_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("deadlines.ics");
        write_new(&target, "original").unwrap();
        let again = write_new(&target, "second").unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert!(write_new(&root.join("new/deadlines.ics"), "x").is_err());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn deadline_digest_calendar_writes_owner_only_and_rejects_links() {
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("deadlines.ics");
        write_new(&target, "original").unwrap();
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            write_new(&target, "second").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let missing = root.join("missing.ics");
        let link = root.join("link.ics");
        symlink(&missing, &link).unwrap();
        assert!(write_new(&link, "blocked").is_err());
        symlink(&root, root.join("alias")).unwrap();
        assert!(write_new(&root.join("alias/missing.ics"), "blocked").is_err());
        assert!(!missing.exists());
    }
}

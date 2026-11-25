//! Calendar export: one `.ics` file per event in a vdir (a local folder that
//! vdirsyncer syncs with a CalDAV calendar).

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};

/// Prefix of every UID (and file name) this tool owns.
pub const UID_PREFIX: &str = "moodle-cli-";

#[derive(Debug, Clone, PartialEq)]
pub enum When {
    /// Timed event, from start to end.
    Time(DateTime<Utc>, DateTime<Utc>),
    /// All-day event.
    Day(NaiveDate),
}

#[derive(Debug, Clone)]
pub struct Event {
    /// Unique suffix, e.g. `assign-123`.
    pub id: String,
    pub summary: String,
    pub description: String,
    pub url: Option<String>,
    pub when: When,
    /// Reminder this long before the start.
    pub alarm: Option<Duration>,
}

impl Event {
    pub fn uid(&self) -> String {
        format!("{UID_PREFIX}{}", self.id)
    }

    /// The event without DTSTAMP, so unchanged events compare equal.
    fn body(&self) -> Vec<String> {
        let mut l = vec!["BEGIN:VEVENT".to_string(), format!("UID:{}", self.uid())];
        match &self.when {
            When::Time(s, e) => {
                l.push(format!("DTSTART:{}", s.format("%Y%m%dT%H%M%SZ")));
                l.push(format!("DTEND:{}", e.format("%Y%m%dT%H%M%SZ")));
            }
            When::Day(d) => {
                l.push(format!("DTSTART;VALUE=DATE:{}", d.format("%Y%m%d")));
                let next = *d + Duration::days(1);
                l.push(format!("DTEND;VALUE=DATE:{}", next.format("%Y%m%d")));
            }
        }
        l.push(format!("SUMMARY:{}", escape(&self.summary)));
        if !self.description.is_empty() {
            l.push(format!("DESCRIPTION:{}", escape(&self.description)));
        }
        if let Some(u) = &self.url {
            l.push(format!("URL:{u}"));
        }
        if let Some(a) = self.alarm {
            l.push("BEGIN:VALARM".into());
            l.push("ACTION:DISPLAY".into());
            l.push(format!("DESCRIPTION:{}", escape(&self.summary)));
            l.push(format!("TRIGGER:-PT{}M", a.num_minutes()));
            l.push("END:VALARM".into());
        }
        l.push("END:VEVENT".into());
        l
    }

    pub fn render(&self, stamp: DateTime<Utc>) -> String {
        let mut lines = vec![
            "BEGIN:VCALENDAR".to_string(),
            "VERSION:2.0".into(),
            "PRODID:-//moodle-cli//EN".into(),
        ];
        let mut body = self.body();
        body.insert(2, format!("DTSTAMP:{}", stamp.format("%Y%m%dT%H%M%SZ")));
        lines.extend(body);
        lines.push("END:VCALENDAR".into());
        lines.iter().map(|l| fold(l)).collect::<String>()
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
}

/// Fold a content line at 75 octets (RFC 5545 §3.1) and add CRLF.
fn fold(line: &str) -> String {
    let mut out = String::new();
    let mut len = 0;
    for c in line.chars() {
        let n = c.len_utf8();
        if len + n > 75 {
            out.push_str("\r\n ");
            len = 1;
        }
        out.push(c);
        len += n;
    }
    out.push_str("\r\n");
    out
}

fn without_stamp(text: &str) -> String {
    text.split("\r\n")
        .filter(|l| !l.starts_with("DTSTAMP:"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[derive(Debug, Default, PartialEq)]
pub struct Written {
    pub changed: usize,
    pub removed: usize,
}

/// Make `dir` hold exactly `events` among the files this tool owns.
/// Files are only rewritten when an event changed.
pub fn write_all(dir: &Path, events: &[Event], now: DateTime<Utc>) -> Result<Written> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut res = Written::default();
    let mut keep = HashSet::new();
    for e in events {
        let file = format!("{}.ics", e.uid());
        let path = dir.join(&file);
        keep.insert(file);
        let new = e.render(now);
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        if without_stamp(&old) != without_stamp(&new) {
            std::fs::write(&path, new).with_context(|| format!("writing {}", path.display()))?;
            res.changed += 1;
        }
    }
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with(UID_PREFIX) && name.ends_with(".ics") && !keep.contains(&name) {
            std::fs::remove_file(dir.join(&name))?;
            res.removed += 1;
        }
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn event() -> Event {
        let s = Utc.with_ymd_and_hms(2026, 11, 13, 9, 0, 0).unwrap();
        Event {
            id: "assign-1".into(),
            summary: "SE: Abgabe 03, Teil; 1".into(),
            description: "line\nnext".into(),
            url: None,
            when: When::Time(s, s),
            alarm: Some(Duration::days(1)),
        }
    }

    #[test]
    fn renders_and_escapes() {
        let t = event().render(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
        assert!(t.contains("SUMMARY:SE: Abgabe 03\\, Teil\\; 1\r\n"));
        assert!(t.contains("DESCRIPTION:line\\nnext\r\n"));
        assert!(t.contains("DTSTART:20261113T090000Z\r\n"));
        assert!(t.contains("TRIGGER:-PT1440M\r\n"));
        assert!(t.contains("DTSTAMP:20260101T000000Z\r\n"));
    }

    #[test]
    fn folds_long_lines() {
        let f = fold(&"ä".repeat(50));
        assert!(f.split("\r\n").all(|l| l.len() <= 75));
        assert_eq!(f.replace("\r\n ", ""), format!("{}\r\n", "ä".repeat(50)));
    }

    #[test]
    fn writes_only_changes_and_prunes() {
        let dir = std::env::temp_dir().join(format!("moodle-cli-ical-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("foreign.ics"), "x").unwrap();
        std::fs::write(dir.join("moodle-cli-old.ics"), "x").unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
        let w = write_all(&dir, &[event()], t1).unwrap();
        assert_eq!(
            w,
            Written {
                changed: 1,
                removed: 1
            }
        );
        let w = write_all(&dir, &[event()], t2).unwrap();
        assert_eq!(
            w,
            Written {
                changed: 0,
                removed: 0
            }
        );
        assert!(dir.join("foreign.ics").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! `moodle-cli sync`: mirror courses, assignments and course files into an
//! Obsidian vault as notes, and deadlines into a calendar folder (vdir).
//!
//! Each note carries a `moodle_key`; notes are found by it, so they can be
//! moved or renamed freely. Sync only sets the keys it owns (see the
//! `set` calls below); `status`, `read`, `folder` and anything else the
//! user adds are left alone, as is the note body after creation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

use crate::api::{Client, Course, FileEntry};
use crate::config::Vault as VaultConfig;
use crate::db::{Db, DownloadRow, LastDownload};
use crate::fmt::{BOLD, CYAN, DIM, GREEN, RED, YELLOW, col, tilde};
use crate::ical::{self, Event, When};
use crate::vault::{Note, Value, Vault, html_to_text, link};

const COURSES: &str = "Courses";
const ASSIGNMENTS: &str = "Assignments";
const MATERIALS: &str = "Materials";

/// Submission states are refreshed for assignments due after this many
/// days ago (and for undated ones); deadlines this old still go to the calendar.
const LOOKBACK: i64 = 45;
/// Days ahead to look for quizzes and other calendar events.
const LOOKAHEAD: i64 = 180;

pub struct Options {
    /// Download new and updated files into each course's `folder`.
    pub download: bool,
    /// All in-progress courses were fetched, so missing ones are inactive.
    pub all_courses: bool,
}

/// A course file, from the course page or an assignment.
struct Material {
    key: String,
    file: FileEntry,
    section: String,
    module: String,
    page: Option<String>,
}

#[derive(Default)]
struct Report {
    new_assignments: Vec<String>,
    new_materials: HashMap<String, usize>,
    updated_materials: Vec<String>,
    downloaded: Vec<String>,
    failed: Vec<String>,
    notes_written: usize,
}

pub async fn run(
    client: &Client,
    db: &Db,
    courses: &[Course],
    cfg: &VaultConfig,
    opts: Options,
    now: i64,
) -> Result<()> {
    println!(
        "{}",
        col(
            &format!("→ syncing into {}", tilde(&cfg.notes.to_string_lossy())),
            CYAN
        )
    );
    let mut vault = Vault::scan(&cfg.notes)?;
    let mut report = Report::default();
    let downloads = db.last_downloads()?;
    let ids: Vec<i64> = courses.iter().map(|c| c.id).collect();

    let mut assigns: HashMap<i64, Vec<_>> = if ids.is_empty() {
        HashMap::new()
    } else {
        client
            .assignments(&ids)
            .await?
            .into_iter()
            .map(|c| (c.id, c.assignments))
            .collect()
    };
    let mut events: HashMap<i64, Vec<_>> = if ids.is_empty() {
        HashMap::new()
    } else {
        client
            .action_events(&ids, now - LOOKBACK * 86400, now + LOOKAHEAD * 86400)
            .await?
            .into_iter()
            .map(|g| (g.courseid, g.events))
            .collect()
    };
    let mut cal = Vec::new();

    for c in courses {
        println!("  {}", col(c.name(), BOLD));
        let course_link = sync_course(&mut vault, cfg, c);
        let course_note = vault.index_of(&course_key(c.id)).expect("just created");
        let folder = vault.notes[course_note].get("folder");
        let with_materials =
            vault.notes[course_note].get("sync_materials").as_deref() != Some("false");
        let sub = crate::vault::sanitize(c.name());
        let local_files = folder
            .as_deref()
            .map(|f| index_files(&course_dir(cfg, f)))
            .unwrap_or_default();

        // Materials: course page files, then assignment attachments.
        let course_assigns = assigns.remove(&c.id).unwrap_or_default();
        let mut materials = Vec::new();
        let contents = if with_materials {
            client.course_contents(c.id).await?
        } else {
            Vec::new()
        };
        for section in contents {
            for m in section.modules {
                for f in m.contents {
                    if f.kind.as_deref() == Some("file") {
                        materials.push(Material {
                            key: file_key(&f.fileurl),
                            file: f,
                            section: section.name.clone(),
                            module: m.name.clone(),
                            page: m.url.clone(),
                        });
                    }
                }
            }
        }
        for a in &course_assigns {
            for f in &a.introattachments {
                materials.push(Material {
                    key: file_key(&f.fileurl),
                    file: f.clone(),
                    section: "Assignment".into(),
                    module: a.name.clone(),
                    page: Some(assign_url(client.site(), a.cmid)),
                });
            }
        }
        if !with_materials {
            materials.clear();
        }
        let mut seen_files = HashSet::new();
        let mut material_links: HashMap<String, String> = HashMap::new();
        for m in materials {
            if !seen_files.insert(m.key.clone()) {
                continue;
            }
            let recorded = downloads
                .get(&m.file.fileurl)
                .cloned()
                .map(|d| relocate(d, &local_files));
            let saved = match (opts.download, &folder) {
                (true, Some(folder)) => {
                    fetch_if_needed(
                        client,
                        db,
                        cfg,
                        c,
                        folder,
                        &m,
                        recorded.as_ref(),
                        &mut report,
                        now,
                    )
                    .await?
                }
                _ => None,
            };
            let last = saved.or(recorded);
            let last = last.as_ref();
            let l = sync_material(
                &mut vault,
                cfg,
                &sub,
                &course_link,
                &m,
                last,
                &mut report,
                c,
            );
            material_links.insert(m.key, l);
        }

        // Assignments.
        let mut seen_modules = HashSet::new();
        for a in course_assigns {
            seen_modules.extend([a.id, a.cmid]);
            let due = a.duedate.filter(|d| *d > 0);
            let key = format!("assign:{}", a.id);
            let existing = vault.index_of(&key);
            let refresh = existing.is_none() || due.is_none_or(|d| d > now - LOOKBACK * 86400);
            let (submission, grade) = if refresh {
                let st = client.submission_status(a.id).await?;
                let s = st
                    .lastattempt
                    .and_then(|l| l.submission)
                    .and_then(|s| s.status)
                    .unwrap_or_else(|| "new".into());
                let g = st
                    .feedback
                    .and_then(|f| f.gradefordisplay)
                    .filter(|g| !g.is_empty());
                (Some(s), g)
            } else {
                (None, None)
            };
            let url = assign_url(client.site(), a.cmid);
            let files: Vec<String> = a
                .introattachments
                .iter()
                .filter_map(|f| material_links.get(&file_key(&f.fileurl)).cloned())
                .collect();
            let intro = html_to_text(&a.intro);
            let folder = format!("{ASSIGNMENTS}/{sub}");
            let note = vault.get_or_create(&key, &folder, &a.name, || {
                assignment_body(&a.name, &intro, &files)
            });
            if note.is_new() {
                report
                    .new_assignments
                    .push(format!("{}: {}", c.name(), a.name));
            }
            note.set("type", Value::Str("assignment".into()));
            note.set("course", Value::Str(course_link.clone()));
            note.set("kind", Value::Str("assign".into()));
            note.set("moodle_id", Value::Int(a.id));
            note.set("moodle_url", Value::Str(url.clone()));
            note.set("due", due.map_or(Value::Null, |d| Value::Raw(local_dt(d))));
            if let Some(s) = &submission {
                note.set("submission", Value::Str(s.clone()));
                note.set("grade", grade.clone().map_or(Value::Null, Value::Str));
            }
            let submitted = note.get("submission").as_deref() == Some("submitted");
            let initial = if submitted { "done" } else { "todo" };
            note.set_default("status", Value::Str(initial.into()));
            if let Some(d) = due.filter(|d| *d > now - LOOKBACK * 86400) {
                cal.push(deadline_event(
                    format!("assign-{}", a.id),
                    c.name(),
                    &a.name,
                    submitted,
                    d,
                    now,
                    Some(url),
                ));
            }
        }

        // Quizzes and other actionable calendar events.
        for e in events.remove(&c.id).unwrap_or_default() {
            if e.modulename.as_deref() == Some("assign")
                && e.instance.is_some_and(|i| seen_modules.contains(&i))
            {
                continue;
            }
            if e.action.as_ref().and_then(|a| a.actionable) == Some(false) {
                continue;
            }
            let key = format!("event:{}", e.id);
            let folder = format!("{ASSIGNMENTS}/{sub}");
            let note =
                vault.get_or_create(&key, &folder, &e.name, || assignment_body(&e.name, "", &[]));
            if note.is_new() {
                report
                    .new_assignments
                    .push(format!("{}: {}", c.name(), e.name));
            }
            note.set("type", Value::Str("assignment".into()));
            note.set("course", Value::Str(course_link.clone()));
            note.set(
                "kind",
                Value::Str(e.modulename.clone().unwrap_or_else(|| "event".into())),
            );
            note.set("moodle_id", Value::Int(e.id));
            note.set("moodle_url", e.url.clone().map_or(Value::Null, Value::Str));
            note.set("due", Value::Raw(local_dt(e.timesort)));
            note.set_default("status", Value::Str("todo".into()));
            let done = note.get("status").as_deref() == Some("done");
            cal.push(deadline_event(
                format!("event-{}", e.id),
                c.name(),
                &e.name,
                done,
                e.timesort,
                now,
                e.url,
            ));
        }
    }

    if opts.all_courses {
        let current: HashSet<String> = courses.iter().map(|c| course_key(c.id)).collect();
        for n in vault.notes.iter_mut() {
            if n.get("type").as_deref() == Some("course")
                && n.get("moodle_key").is_some_and(|k| !current.contains(&k))
            {
                n.set("active", Value::Bool(false));
            }
        }
    }

    for n in vault.notes.iter_mut() {
        if n.save()? {
            report.notes_written += 1;
        }
    }

    cal.extend(note_events(&vault, cfg, now));
    print_report(&report);

    if let Some(dir) = &cfg.calendar {
        let w = ical::write_all(dir, &cal, Utc::now())?;
        println!(
            "{}",
            col(
                &format!(
                    "calendar: {} event(s), {} changed, {} removed → {}",
                    cal.len(),
                    w.changed,
                    w.removed,
                    tilde(&dir.to_string_lossy())
                ),
                DIM
            )
        );
        if w.changed + w.removed > 0
            && let Some(cmd) = &cfg.calendar_sync
        {
            println!("{}", col(&format!("→ {cmd}"), CYAN));
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .status()
                .with_context(|| format!("running {cmd}"))?;
            if !status.success() {
                println!("{}", col(&format!("! `{cmd}` failed ({status})"), RED));
            }
        }
    }
    Ok(())
}

fn course_key(id: i64) -> String {
    format!("course:{id}")
}

/// Files are identified by their URL without the query string.
fn file_key(url: &str) -> String {
    format!("file:{}", url.split('?').next().unwrap_or(url))
}

fn assign_url(site: &str, cmid: i64) -> String {
    format!("{site}/mod/assign/view.php?id={cmid}")
}

/// `2026-11-13T09:00` in local time, as Obsidian stores datetimes.
fn local_dt(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%dT%H:%M").to_string())
        .unwrap_or_default()
}

/// `WiSe 26/27` or `SoSe 26` for a course start date.
fn semester(ts: i64) -> Option<String> {
    let d = Local.timestamp_opt(ts, 0).single()?;
    let y = d.year() % 100;
    Some(match d.month() {
        9..=12 => format!("WiSe {y:02}/{:02}", (y + 1) % 100),
        1..=3 => format!("WiSe {:02}/{y:02}", (y + 99) % 100),
        _ => format!("SoSe {y:02}"),
    })
}

/// Link to a note by its path inside the vault, shown with its name.
fn note_link(cfg: &VaultConfig, note: &Note) -> String {
    let rel = note
        .path
        .strip_prefix(&cfg.root)
        .unwrap_or(&note.path)
        .with_extension("");
    link(&rel.to_string_lossy(), Some(&note.stem()))
}

/// Link to a file inside the vault, or its absolute path outside of it.
fn file_value(cfg: &VaultConfig, path: &str) -> Value {
    match Path::new(path).strip_prefix(&cfg.root) {
        Ok(rel) => Value::Str(link(&rel.to_string_lossy(), None)),
        Err(_) => Value::Str(path.to_string()),
    }
}

fn sync_course(vault: &mut Vault, cfg: &VaultConfig, c: &Course) -> String {
    let note = vault.get_or_create(&course_key(c.id), COURSES, c.name(), || {
        course_body(c.name())
    });
    if note.is_new() {
        println!("    {}", col("+ course note", GREEN));
    }
    note.set("type", Value::Str("course".into()));
    note.set("fullname", Value::Str(c.fullname.clone()));
    note.set("moodle_id", Value::Int(c.id));
    note.set("moodle_url", Value::Str(c.viewurl.clone()));
    note.set("active", Value::Bool(true));
    if let Some(s) = semester(c.startdate).filter(|_| c.startdate > 0) {
        note.set_default("semester", Value::Str(s));
    }
    note.set_default("folder", Value::Null);
    note.set_default("sync_materials", Value::Bool(true));
    note_link(cfg, note)
}

#[allow(clippy::too_many_arguments)]
fn sync_material(
    vault: &mut Vault,
    cfg: &VaultConfig,
    sub: &str,
    course_link: &str,
    m: &Material,
    last: Option<&LastDownload>,
    report: &mut Report,
    c: &Course,
) -> String {
    let name = m.file.filename.clone();
    let stem = Path::new(&name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.clone());
    let folder = format!("{MATERIALS}/{sub}");
    let note = vault.get_or_create(&m.key, &folder, &stem, || material_body(&name, None));
    if note.is_new() {
        *report
            .new_materials
            .entry(c.name().to_string())
            .or_default() += 1;
    }
    let modified = m.file.timemodified.unwrap_or(0);
    let state = match last {
        Some(d) if !Path::new(&d.saved_path).exists() => "missing",
        Some(d) if modified > d.timemodified => "updated",
        Some(_) => "downloaded",
        None => "new",
    };
    if state == "updated" && note.get("state").as_deref() != Some("updated") {
        report
            .updated_materials
            .push(format!("{}: {}", c.name(), name));
    }
    note.set("type", Value::Str("material".into()));
    note.set("course", Value::Str(course_link.to_string()));
    note.set("filename", Value::Str(name.clone()));
    note.set("section", Value::Str(m.section.clone()));
    note.set("module", Value::Str(m.module.clone()));
    note.set("moodle_url", m.page.clone().map_or(Value::Null, Value::Str));
    note.set(
        "modified",
        if modified > 0 {
            Value::Raw(local_dt(modified))
        } else {
            Value::Null
        },
    );
    note.set("state", Value::Str(state.into()));
    match last.filter(|_| state != "missing") {
        Some(d) => {
            let file = file_value(cfg, &d.saved_path);
            // Embed the file in notes nobody has edited yet.
            if note.body() == material_body(&name, None)
                && let Value::Str(l) = &file
                && l.starts_with("[[")
            {
                note.set_body(material_body(&name, Some(l)));
            }
            note.set("file", file);
            note.set("downloaded", Value::Raw(local_dt(d.downloaded_at)));
        }
        None => {
            note.set("file", Value::Null);
            note.set("downloaded", Value::Null);
        }
    }
    note.set_default("read", Value::Bool(false));
    note_link(cfg, note)
}

/// Download a new or updated file into the course folder. Files that already
/// exist there but were never recorded are adopted without downloading.
#[allow(clippy::too_many_arguments)]
async fn fetch_if_needed(
    client: &Client,
    db: &Db,
    cfg: &VaultConfig,
    c: &Course,
    folder: &str,
    m: &Material,
    last: Option<&LastDownload>,
    report: &mut Report,
    now: i64,
) -> Result<Option<LastDownload>> {
    let modified = m.file.timemodified.unwrap_or(0);
    let last = last.filter(|d| Path::new(&d.saved_path).exists());
    let target: PathBuf = match last {
        Some(d) if modified <= d.timemodified => return Ok(None),
        Some(d) => PathBuf::from(&d.saved_path),
        None => {
            let dir = course_dir(cfg, folder);
            let base = Path::new(&m.file.filename)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".into());
            dir.join(base)
        }
    };
    let shown = tilde(&target.to_string_lossy());
    let adopt = last.is_none() && target.exists();
    if !adopt {
        let result = async {
            let bytes = client.download(&m.file.fileurl).await?;
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&target, bytes)?;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = result {
            report.failed.push(format!("{}: {e:#}", m.file.filename));
            return Ok(None);
        }
        report.downloaded.push(shown);
    }
    let row = DownloadRow {
        course_id: c.id,
        course_name: c.name().to_string(),
        file_url: m.file.fileurl.clone(),
        filename: m.file.filename.clone(),
        timemodified: modified,
        saved_path: target.to_string_lossy().into_owned(),
        downloaded_at: now,
    };
    db.record_download(&row)?;
    Ok(Some(LastDownload {
        timemodified: row.timemodified,
        saved_path: row.saved_path,
        downloaded_at: row.downloaded_at,
    }))
}

/// A course's `folder`: relative to the vault root, absolute, or `~/…`.
fn course_dir(cfg: &VaultConfig, folder: &str) -> PathBuf {
    match folder.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None if folder.starts_with('/') => PathBuf::from(folder),
        None => cfg.root.join(folder),
    }
}

/// File name → path for every file below `dir` (first match wins).
fn index_files(dir: &Path) -> HashMap<String, PathBuf> {
    fn walk(dir: &Path, out: &mut HashMap<String, PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let path = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&path, out),
                Ok(t) if t.is_file() => {
                    out.entry(e.file_name().to_string_lossy().into_owned())
                        .or_insert(path);
                }
                _ => {}
            }
        }
    }
    let mut out = HashMap::new();
    walk(dir, &mut out);
    out
}

/// Point a download whose file was moved at its new place in the course folder.
fn relocate(mut d: LastDownload, local: &HashMap<String, PathBuf>) -> LastDownload {
    let saved = Path::new(&d.saved_path);
    if !saved.exists()
        && let Some(found) = saved
            .file_name()
            .and_then(|n| local.get(&n.to_string_lossy().into_owned()))
    {
        d.saved_path = found.to_string_lossy().into_owned();
    }
    d
}

fn deadline_event(
    id: String,
    course: &str,
    name: &str,
    done: bool,
    due: i64,
    now: i64,
    url: Option<String>,
) -> Event {
    let at = Utc.timestamp_opt(due, 0).single().unwrap_or_default();
    Event {
        id,
        summary: format!("{}{course}: {name}", if done { "✓ " } else { "" }),
        description: url.clone().unwrap_or_default(),
        url,
        when: When::Time(at, at),
        alarm: (!done && due > now).then(|| Duration::days(1)),
    }
}

/// Parse an Obsidian date (`2026-02-20`) or datetime (`2026-02-20T10:00`).
fn parse_when(s: &str) -> Option<(When, bool)> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some((When::Day(d), false));
    }
    let dt = ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())?;
    let utc = Local
        .from_local_datetime(&dt)
        .earliest()?
        .with_timezone(&Utc);
    Some((When::Time(utc, utc), true))
}

fn when_ts(w: &When) -> i64 {
    match w {
        When::Time(s, _) => s.timestamp(),
        When::Day(d) => d
            .and_hms_opt(23, 59, 0)
            .and_then(|t| Local.from_local_datetime(&t).earliest())
            .map(|t| t.timestamp())
            .unwrap_or(0),
    }
}

/// Exams and dated todos written by hand (or by Claude) in the vault.
fn note_events(vault: &Vault, cfg: &VaultConfig, now: i64) -> Vec<Event> {
    let course_name = |n: &Note| {
        n.get("course")
            .map(|c| {
                let inner = c.trim_start_matches("[[").trim_end_matches("]]");
                let name = inner.rsplit('|').next().unwrap_or(inner);
                name.rsplit('/').next().unwrap_or(name).to_string()
            })
            .filter(|c| !c.is_empty())
    };
    let id_of = |n: &Note| {
        let rel = n.path.strip_prefix(&cfg.notes).unwrap_or(&n.path);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in rel.to_string_lossy().bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("{h:016x}")
    };
    let mut out = Vec::new();
    for n in vault.of_type("exam") {
        let Some((when, timed)) = n.get("date").as_deref().and_then(parse_when) else {
            continue;
        };
        let when = match (when, timed) {
            (When::Time(s, _), _) => {
                let end = n
                    .get("end")
                    .as_deref()
                    .and_then(parse_when)
                    .and_then(|(w, _)| match w {
                        When::Time(e, _) if e > s => Some(e),
                        _ => None,
                    })
                    .unwrap_or(s + Duration::hours(2));
                When::Time(s, end)
            }
            (w, _) => w,
        };
        if when_ts(&when) < now - LOOKBACK * 86400 {
            continue;
        }
        let title = match course_name(n) {
            Some(c) => format!("Exam: {c}"),
            None => format!("Exam: {}", n.stem()),
        };
        let room = n.get("room").unwrap_or_default();
        out.push(Event {
            id: format!("exam-{}", id_of(n)),
            summary: title,
            description: room,
            url: None,
            alarm: Some(Duration::days(1)),
            when,
        });
    }
    for n in vault.of_type("todo") {
        if n.get("status").as_deref() == Some("done") {
            continue;
        }
        let Some((when, _)) = n.get("due").as_deref().and_then(parse_when) else {
            continue;
        };
        if when_ts(&when) < now - LOOKBACK * 86400 {
            continue;
        }
        let summary = match course_name(n) {
            Some(c) => format!("☐ {c}: {}", n.stem()),
            None => format!("☐ {}", n.stem()),
        };
        out.push(Event {
            id: format!("todo-{}", id_of(n)),
            summary,
            description: String::new(),
            url: None,
            alarm: None,
            when,
        });
    }
    out
}

fn course_body(name: &str) -> String {
    format!(
        "# {name}\n\n\
         ## Assignments\n![[Course.base#Assignments]]\n\n\
         ## Todos\n![[Course.base#Todos]]\n\n\
         ## Exams\n![[Course.base#Exams]]\n\n\
         ## Materials\n![[Course.base#Materials]]\n\n\
         ## Notes\n\n"
    )
}

fn assignment_body(name: &str, intro: &str, files: &[String]) -> String {
    let mut b = format!("# {name}\n\n");
    if !intro.is_empty() {
        b.push_str(intro);
        b.push_str("\n\n");
    }
    if !files.is_empty() {
        b.push_str("## Files\n");
        for f in files {
            b.push_str(&format!("- {f}\n"));
        }
        b.push('\n');
    }
    b.push_str("## Todos\n![[Assignment.base#Todos]]\n\n## Notes\n\n");
    b
}

fn material_body(filename: &str, file: Option<&str>) -> String {
    match file {
        Some(l) => format!("# {filename}\n\n!{l}\n\n## Notes\n\n"),
        None => format!("# {filename}\n\n## Notes\n\n"),
    }
}

fn print_report(r: &Report) {
    println!();
    if !r.new_assignments.is_empty() {
        println!("{}", col("New assignments:", BOLD));
        for a in &r.new_assignments {
            println!("  {} {a}", col("+", GREEN));
        }
    }
    if !r.new_materials.is_empty() {
        println!("{}", col("New materials:", BOLD));
        let mut v: Vec<_> = r.new_materials.iter().collect();
        v.sort();
        for (c, n) in v {
            println!("  {} {c}: {n}", col("+", GREEN));
        }
    }
    if !r.updated_materials.is_empty() {
        println!("{}", col("Updated on Moodle:", BOLD));
        for m in &r.updated_materials {
            println!("  {} {m}", col("~", YELLOW));
        }
    }
    if !r.downloaded.is_empty() {
        println!("{}", col("Downloaded:", BOLD));
        for d in &r.downloaded {
            println!("  {} {d}", col("↓", GREEN));
        }
    }
    for f in &r.failed {
        println!("  {} {f}", col("✗", RED));
    }
    println!(
        "{}",
        col(&format!("{} note(s) written", r.notes_written), DIM)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_drop_query() {
        assert_eq!(
            file_key("https://m/webservice/pluginfile.php/1/a.pdf?forcedownload=1"),
            "file:https://m/webservice/pluginfile.php/1/a.pdf"
        );
    }

    #[test]
    fn semesters() {
        let ts = |y, m| {
            Local
                .with_ymd_and_hms(y, m, 15, 12, 0, 0)
                .unwrap()
                .timestamp()
        };
        assert_eq!(semester(ts(2026, 10)).unwrap(), "WiSe 26/27");
        assert_eq!(semester(ts(2027, 2)).unwrap(), "WiSe 26/27");
        assert_eq!(semester(ts(2026, 4)).unwrap(), "SoSe 26");
        assert_eq!(semester(ts(2099, 12)).unwrap(), "WiSe 99/00");
    }

    #[test]
    fn parses_obsidian_dates() {
        assert!(matches!(
            parse_when("2026-02-20"),
            Some((When::Day(_), false))
        ));
        assert!(matches!(
            parse_when("2026-02-20T10:00"),
            Some((When::Time(_, _), true))
        ));
        assert!(parse_when("soon").is_none());
    }

    #[test]
    fn links_relative_to_vault() {
        let cfg = VaultConfig {
            root: "/v".into(),
            notes: "/v/Studium".into(),
            calendar: None,
            calendar_sync: None,
        };
        let n = Note::create("/v/Studium/Courses/BS.md".into(), String::new());
        assert_eq!(note_link(&cfg, &n), "[[Studium/Courses/BS|BS]]");
        assert_eq!(
            file_value(&cfg, "/v/20-Informatik/a.pdf"),
            Value::Str("[[20-Informatik/a.pdf]]".into())
        );
        assert_eq!(file_value(&cfg, "/x/a.pdf"), Value::Str("/x/a.pdf".into()));
    }
}

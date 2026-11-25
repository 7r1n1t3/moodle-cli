//! Markdown notes with YAML frontmatter in an Obsidian vault.
//!
//! Only the frontmatter keys `sync` sets are touched; every other key and
//! the note body belong to the user and are kept as they are.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// A frontmatter value as written to YAML.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Bool(bool),
    Int(i64),
    /// Written unquoted, e.g. dates (`2026-11-13T09:00:00`).
    Raw(String),
    Null,
}

impl Value {
    fn yaml(&self) -> String {
        match self {
            Value::Str(s) => quote(s),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Raw(s) => s.clone(),
            Value::Null => String::new(),
        }
    }
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn unquote(raw: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with('"') {
        serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.trim_matches('"').to_string())
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else {
        raw.to_string()
    }
}

pub struct Note {
    pub path: PathBuf,
    front: Vec<String>,
    body: String,
    changed: bool,
    created: bool,
}

impl Note {
    pub fn parse(path: PathBuf, text: &str) -> Self {
        let text = text.replace("\r\n", "\n");
        let (front, body) = match text.strip_prefix("---\n") {
            Some(rest) => {
                // The closing fence is `---` on its own line.
                let end = if rest.starts_with("---\n") || rest == "---" {
                    Some(0)
                } else {
                    rest.find("\n---\n")
                        .map(|i| i + 1)
                        .or_else(|| rest.ends_with("\n---").then(|| rest.len() - 3))
                };
                match end {
                    Some(i) => {
                        let fm = &rest[..i];
                        let after = rest[i..].strip_prefix("---").unwrap_or("");
                        let body = after.strip_prefix('\n').unwrap_or(after);
                        (fm.lines().map(str::to_string).collect(), body.to_string())
                    }
                    None => (Vec::new(), text.clone()),
                }
            }
            None => (Vec::new(), text.clone()),
        };
        Self {
            path,
            front,
            body,
            changed: false,
            created: false,
        }
    }

    pub fn create(path: PathBuf, body: String) -> Self {
        Self {
            path,
            front: Vec::new(),
            body,
            changed: true,
            created: true,
        }
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn set_body(&mut self, body: String) {
        if self.body != body {
            self.body = body;
            self.changed = true;
        }
    }

    pub fn is_new(&self) -> bool {
        self.created
    }

    #[cfg(test)]
    pub fn is_changed(&self) -> bool {
        self.changed
    }

    /// File name without `.md`, as used in `[[links]]`.
    pub fn stem(&self) -> String {
        self.path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Index of the line holding `key:` and how many lines its value spans.
    fn find(&self, key: &str) -> Option<(usize, usize)> {
        let prefix = format!("{key}:");
        let start = self.front.iter().position(|l| {
            l.strip_prefix(&prefix)
                .is_some_and(|r| r.is_empty() || r.starts_with(' '))
        })?;
        let extra = self.front[start + 1..]
            .iter()
            .take_while(|l| l.starts_with(' ') || l.starts_with('\t') || l.starts_with("- "))
            .count();
        Some((start, 1 + extra))
    }

    /// Scalar value of `key`; `None` when missing or empty.
    pub fn get(&self, key: &str) -> Option<String> {
        let (i, _) = self.find(key)?;
        let v = unquote(&self.front[i][key.len() + 1..]);
        (!v.is_empty()).then_some(v)
    }

    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    pub fn set(&mut self, key: &str, value: Value) {
        let v = value.yaml();
        let line = if v.is_empty() {
            format!("{key}:")
        } else {
            format!("{key}: {v}")
        };
        match self.find(key) {
            Some((i, n)) => {
                if n == 1 && self.front[i] == line {
                    return;
                }
                self.front.splice(i..i + n, [line]);
            }
            None => self.front.push(line),
        }
        self.changed = true;
    }

    /// Set `key` only when the note doesn't have it yet.
    pub fn set_default(&mut self, key: &str, value: Value) {
        if !self.has(key) {
            self.set(key, value);
        }
    }

    pub fn render(&self) -> String {
        let mut out = String::from("---\n");
        for l in &self.front {
            out.push_str(l);
            out.push('\n');
        }
        out.push_str("---\n");
        out.push_str(&self.body);
        out
    }

    /// Write the note if it changed. Returns whether it was written.
    pub fn save(&mut self) -> Result<bool> {
        if !self.changed {
            return Ok(false);
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&self.path, self.render())
            .with_context(|| format!("writing {}", self.path.display()))?;
        self.changed = false;
        Ok(true)
    }
}

/// All notes below a folder, indexed by their `moodle_key`.
pub struct Vault {
    pub dir: PathBuf,
    pub notes: Vec<Note>,
    by_key: HashMap<String, usize>,
    paths: HashSet<PathBuf>,
}

impl Vault {
    pub fn scan(dir: &Path) -> Result<Self> {
        let mut files = Vec::new();
        if dir.exists() {
            walk(dir, &mut files)?;
        }
        let mut v = Self {
            dir: dir.to_path_buf(),
            notes: Vec::new(),
            by_key: HashMap::new(),
            paths: HashSet::new(),
        };
        for path in files {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            v.add(Note::parse(path, &text));
        }
        Ok(v)
    }

    fn add(&mut self, note: Note) -> usize {
        let i = self.notes.len();
        if let Some(k) = note.get("moodle_key") {
            self.by_key.entry(k).or_insert(i);
        }
        self.paths.insert(note.path.clone());
        self.notes.push(note);
        i
    }

    pub fn index_of(&self, key: &str) -> Option<usize> {
        self.by_key.get(key).copied()
    }

    /// The note for `key`, or a new one at `folder/name.md` (made unique).
    pub fn get_or_create(
        &mut self,
        key: &str,
        folder: &str,
        name: &str,
        body: impl FnOnce() -> String,
    ) -> &mut Note {
        if let Some(i) = self.index_of(key) {
            return &mut self.notes[i];
        }
        let base = sanitize(name);
        let mut n = 1;
        let path = loop {
            let file = if n == 1 {
                format!("{base}.md")
            } else {
                format!("{base} ({n}).md")
            };
            let p = self.dir.join(folder).join(file);
            if !self.paths.contains(&p) && !p.exists() {
                break p;
            }
            n += 1;
        };
        let mut note = Note::create(path, body());
        note.set("moodle_key", Value::Str(key.to_string()));
        let i = self.add(note);
        &mut self.notes[i]
    }

    pub fn of_type<'a>(&'a self, ty: &'a str) -> impl Iterator<Item = &'a Note> + 'a {
        self.notes
            .iter()
            .filter(move |n| n.get("type").as_deref() == Some(ty))
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            walk(&path, out)?;
        } else if ty.is_file() && path.extension().is_some_and(|e| e == "md") {
            out.push(path);
        }
    }
    Ok(())
}

/// A file name that is valid on disk and in Obsidian links.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '#' | '^' | '[' | ']' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();
    let mut out: String = cleaned.chars().take(120).collect();
    if out.is_empty() {
        out = "untitled".into();
    }
    out
}

/// `[[target]]` or `[[target|alias]]`.
pub fn link(target: &str, alias: Option<&str>) -> String {
    match alias {
        Some(a) if a != target => format!("[[{target}|{a}]]"),
        _ => format!("[[{target}]]"),
    }
}

/// Moodle HTML (assignment descriptions) as plain Markdown-ish text.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = rest[start + 1..start + end].to_lowercase();
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        match (tag.starts_with('/'), name) {
            (_, "br") => out.push('\n'),
            (false, "li") => out.push_str("\n- "),
            (true, "p" | "div" | "ul" | "ol" | "h1" | "h2" | "h3" | "h4" | "tr") => {
                out.push_str("\n\n")
            }
            _ => {}
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&amp;", "&");
    let lines: Vec<&str> = decoded.lines().map(str::trim_end).collect();
    let mut text = String::new();
    let mut blank = 0;
    for l in lines {
        if l.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        text.push_str(l.trim());
        text.push('\n');
    }
    text.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(text: &str) -> Note {
        Note::parse(PathBuf::from("n.md"), text)
    }

    #[test]
    fn keeps_user_keys_and_body() {
        let mut n =
            note("---\ntype: course\ntags:\n  - a\n  - b\nexam: \"x\"\n---\n# Body\n\ntext\n");
        assert_eq!(n.get("exam").as_deref(), Some("x"));
        n.set("tags", Value::Str("t".into()));
        n.set("new", Value::Bool(true));
        assert_eq!(
            n.render(),
            "---\ntype: course\ntags: \"t\"\nexam: \"x\"\nnew: true\n---\n# Body\n\ntext\n"
        );
    }

    #[test]
    fn unchanged_value_is_not_dirty() {
        let mut n = note("---\nread: false\n---\n");
        n.set("read", Value::Bool(false));
        assert!(!n.is_changed());
        n.set_default("read", Value::Bool(true));
        assert_eq!(n.get("read").as_deref(), Some("false"));
        n.set("read", Value::Bool(true));
        assert!(n.is_changed());
    }

    #[test]
    fn no_frontmatter() {
        let mut n = note("just text\n");
        assert_eq!(n.get("a"), None);
        n.set("a", Value::Int(1));
        assert_eq!(n.render(), "---\na: 1\n---\njust text\n");
    }

    #[test]
    fn quoting_round_trips() {
        let mut n = note("");
        n.set("s", Value::Str("[[A|b]] \"q\" \\".into()));
        let back = note(&n.render());
        assert_eq!(back.get("s").as_deref(), Some("[[A|b]] \"q\" \\"));
        assert_eq!(
            note("---\nx: 'it''s'\n---\n").get("x").as_deref(),
            Some("it's")
        );
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(
            sanitize("Abgabe 03: Domänen/Modell?"),
            "Abgabe 03- Domänen-Modell-"
        );
        assert_eq!(sanitize("  ..  "), "untitled");
    }

    #[test]
    fn html() {
        assert_eq!(
            html_to_text("<p>Hello&nbsp;<b>you</b></p><ul><li>a</li><li>b &amp; c</li></ul>"),
            "Hello you\n\n- a\n- b & c"
        );
    }
}

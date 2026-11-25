# moodle-cli

[Moodle](https://moodle.org) from the terminal:

- **`status`**: open assignments, quizzes and other due items for your courses, with submission state. Items you haven't seen before are marked with a red `(new!)`.
- **`download`**: pick a course, select files from it, and save them through your desktop's file chooser. The tool remembers what you downloaded and where.
- **`sync`**: write courses, assignments and course files as notes into an [Obsidian](https://obsidian.md) vault, and deadlines as `.ics` files into a calendar folder (vdir) for vdirsyncer.

```
$ moodle-cli status
Software Engineering  (https://moodle.tu-darmstadt.de/course/view.php?id=48710)
  ✓ submitted              Abgabe 02: Anwendungsfallmodellierung  — due Fri 06.11 10:00 (2d ago)
  ○ to do                  Abgabe 03: Domänenmodellierung  — due Fri 13.11 10:00 (in 5d) (new!)

1 open item(s) in the next 21 days
```

## Requirements

- Linux with [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) and a FileChooser backend (GTK, KDE, termfilechooser, …). Only `download` needs it.
- A Rust toolchain (edition 2024) to build.
- A Moodle site (3.6 or newer) with the mobile web service enabled. If the Moodle mobile app works for your site, this tool will too.
- A web service token for that site.

## Install

```sh
cargo install --git https://github.com/7r1n1t3/moodle-cli
```

Or from a clone: `cargo install --path .`

## Setup

On first launch, `moodle-cli` creates `~/.config/moodle-cli/config.toml`, explains how to get a token, and exits. Fill in both values:

```toml
url = "https://moodle.example.edu"
token = "0123456789abcdef0123456789abcdef"
```

To get the token:

1. Log in to Moodle in your browser.
2. Open the user menu → *Preferences* → *Security keys*, or go to `<url>/user/managetoken.php`.
3. Copy the key for the *Moodle mobile web service*. Create it if there is none.

If there is no *Security keys* page, your site has it turned off; ask your Moodle admins.

You can also pass `--url` and `--token` on the command line. They override the config file, so you don't need one. A token passed this way ends up in your shell history.

## Usage

```sh
moodle-cli status                # look 21 days ahead (overdue items: 30 days back)
moodle-cli status --days 7       # custom look-ahead window
moodle-cli download              # interactive file picker
moodle-cli --favourite status    # only favourited courses (works for both commands)
moodle-cli --url https://moodle.example.edu --token TOKEN status
```

By default both commands cover all in-progress courses.

### `status`

For each course, it lists:

- assignments, tagged `✓ submitted` (with grade if available), `○ to do` or `✗ OVERDUE`
- other actionable calendar events, such as quizzes

The first run marks everything `(new!)`. After that, only new items get the marker.

### `download`

1. Choose a course. Type to filter.
2. Select files with space (→ selects all, ← selects none). The list contains course files and the files attached to assignments.
3. Choose a folder in the file chooser. All selected files are saved there under their Moodle names, and duplicate names within one batch get a ` (2)`, ` (3)`, … suffix. If some files already exist there, the tool lists them and asks before overwriting; answering no, or closing the file chooser, returns to the file list with your selection kept.
4. Answer whether you want to download other files.

Files you already downloaded show `(downloaded DD.MM → path)`. If the file changed on Moodle since then, they show `(updated)` instead.

### `sync`

Needs a `[vault]` section in `config.toml`:

```toml
[vault]
root = "~/TUD"                       # vault root (the folder with .obsidian)
notes = "Studium"                    # folder inside the vault for the notes (default: Studium)
calendar = "~/.calendars/studium"    # optional: vdir that gets one .ics per deadline/exam
calendar_sync = "vdirsyncer sync"    # optional: run when the calendar folder changed
```

```sh
moodle-cli sync              # update notes and calendar
moodle-cli sync --download   # also download new/updated files into each course's `folder`
```

It writes:

- `Courses/<course>.md`: one note per course.
- `Assignments/<course>/<name>.md`: assignments (with submission state, grade and description) and other actionable events such as quizzes.
- `Materials/<course>/<file>.md`: one note per course file. `state` is `new` (not downloaded), `downloaded`, `updated` (newer on Moodle) or `missing` (downloaded, but the file is gone). `file` links the local copy.

Notes are found by their `moodle_key`, so you can move and rename them. Sync only overwrites the keys it owns. Your own keys (`status`, `read`, `folder`, …) and the note body after creation are left alone. Set `folder` on a course note (relative to the vault root) to enable `--download` for it and to find files you moved within it. Set `sync_materials: false` to skip a course's files.

The calendar gets assignment and quiz deadlines (with a reminder one day before, unless submitted), plus `type: exam` notes (`date`, optional `end`, `room`) and `type: todo` notes with a `due` date from anywhere in the notes folder.

## Data

Everything is stored in a SQLite database at `~/.local/share/moodle-cli/moodle-cli.db`:

- `todo_items`: every due item seen by `status`, with first and last seen times.
- `downloads`: every saved file, with its URL, save path and download time.

```sh
sqlite3 ~/.local/share/moodle-cli/moodle-cli.db 'select filename, saved_path from downloads'
```

## Development

```sh
cargo test                 # unit tests (no network)
prek install               # install pre-commit and commit-msg hooks
prek run --all-files       # rustfmt, clippy, rust-analyzer diagnostics, tests
```

Commits follow [Conventional Commits](https://www.conventionalcommits.org/). The commit-msg hook checks this with [cocogitto](https://github.com/cocogitto/cocogitto). Releases are made with `cog bump --auto`, which updates `Cargo.toml` and `CHANGELOG.md` and creates a tag.

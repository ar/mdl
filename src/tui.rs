//! Interactive data entry: raw mode, keys and mouse, the screen, the state machine.
use crate::ledger::{account_name, account_parts, first_account, ledger_tabs};
use std::cell::Cell;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, process};

use crate::git;
#[cfg(test)]
use crate::ledger::push_pending;
use crate::ledger::{
    add_entry, amount_arg, delete_entry, edit_entry, edited_position, entry_what, fmt_amount,
    fmt_col, insert_entry, load, move_entry, parse_amount, recalc, recalc_diff, today, Doc, Entry,
};
use crate::render::{grid, natural_widths, render_lines, totals};

fn stty(args: &[&str]) -> Option<String> {
    let o = process::Command::new("stty")
        .args(args)
        .stdin(process::Stdio::inherit())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Raw terminal with xterm mouse reporting (clicks, drags, wheel; SGR encoded); restores
/// the saved mode, turns the mouse off and clears the screen on drop, including panics.
struct Raw(String);

impl Raw {
    fn enter() -> Option<Raw> {
        let saved = stty(&["-g"])?;
        stty(&["raw", "-echo", "min", "0", "time", "1"])?;
        print!("\x1b[?2004h\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        io::stdout().flush().ok();
        Some(Raw(saved))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        print!("\x1b[?2004l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[2J\x1b[H");
        io::stdout().flush().ok();
        stty(&[&self.0]);
    }
}

/// (rows, cols), defaulting to 24x80 when unknown or absurd.
fn term_size() -> (usize, usize) {
    let s = stty(&["size"]).unwrap_or_default();
    let mut it = s.split_whitespace().map(|n| n.parse::<usize>().ok());
    let rows = it.next().flatten().filter(|&n| n > 3).unwrap_or(24);
    let cols = it.next().flatten().filter(|&n| n > 20).unwrap_or(80);
    (rows, cols)
}

#[derive(Debug, PartialEq)]
enum Key {
    Char(char),
    Mark,
    Copy,
    Paste(String),
    TabLeft,
    TabRight,
    Enter,
    Backspace,
    Next,
    Prev,
    Esc,
    /// Left button press at 1-based (column, row).
    Click(usize, usize),
    /// Motion with the left button held.
    Drag(usize, usize),
    /// Left button release.
    Release(usize, usize),
    /// Wheel: -1 up, 1 down.
    Wheel(i32),
    PageUp,
    PageDown,
    /// Delete key or Ctrl-D.
    Delete,
    /// Shift-Up / Shift-Down: move the selected entry.
    MoveUp,
    MoveDown,
    /// Ctrl-S
    Sync,
    /// Ctrl-L: back to an empty account field.
    Clear,
    /// Ctrl-H: posts made during this TUI session.
    History,
    /// Cursor movement within a field; Home/End are also Ctrl-A/Ctrl-E.
    Left,
    Right,
    Home,
    End,
    /// Nothing typed for a while (the read timed out): the loop can look at
    /// background work and redraw.
    Idle,
}

/// `[<b;x;yM` (press / motion) or `[<b;x;ym` (release) after the ESC: SGR mouse report.
/// Only the left button and the wheel count.
fn parse_mouse(seq: &[u8]) -> Option<Key> {
    let (body, release) = match seq.strip_prefix(b"[<")? {
        s if s.ends_with(b"M") => (&s[..s.len() - 1], false),
        s if s.ends_with(b"m") => (&s[..s.len() - 1], true),
        _ => return None,
    };
    let mut it = std::str::from_utf8(body)
        .ok()?
        .split(';')
        .map(|n| n.parse::<usize>().ok());
    let (b, x, y) = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() {
        return None;
    }
    match (b, release) {
        (0, false) => Some(Key::Click(x, y)),
        (0, true) => Some(Key::Release(x, y)),
        (32, false) => Some(Key::Drag(x, y)),
        (64, false) => Some(Key::Wheel(-1)),
        (65, false) => Some(Key::Wheel(1)),
        _ => None,
    }
}

/// One read; with `min 0 time 1` it returns None after 100ms of silence.
fn read_byte(stdin: &mut impl Read) -> Option<u8> {
    let mut b = [0u8; 1];
    (stdin.read(&mut b).ok()? == 1).then_some(b[0])
}

#[cfg(test)]
fn read_key(stdin: &mut impl Read) -> Key {
    read_input(stdin, &mut None)
}

fn read_input(stdin: &mut impl Read, paste: &mut Option<Vec<u8>>) -> Key {
    if let Some(text) = paste {
        while let Some(c) = read_byte(stdin) {
            text.push(c);
            if text.ends_with(b"\x1b[201~") {
                text.truncate(text.len() - 6);
                let result = Key::Paste(String::from_utf8_lossy(text).into_owned());
                *paste = None;
                return result;
            }
        }
        return Key::Idle;
    }
    loop {
        let Some(b) = read_byte(stdin) else {
            return Key::Idle;
        };
        return match b {
            b'\r' | b'\n' => Key::Enter,
            0x7f => Key::Backspace,
            0x08 => Key::History,
            0x10 => Key::TabLeft,
            0x0e => Key::TabRight,
            b'\t' => Key::Next,
            0x03 => Key::Esc,
            0x04 => Key::Delete,
            0x13 => Key::Sync,
            0x02 => Key::Mark,
            0x19 => Key::Copy,
            0x0c => Key::Clear,
            0x01 => Key::Home,
            0x05 => Key::End,
            0x1b => {
                let mut seq = vec![];
                while let Some(c) = read_byte(stdin) {
                    seq.push(c);
                    if (0x40..=0x7e).contains(&c) && c != b'[' && c != b'O' {
                        break;
                    }
                }
                match seq.as_slice() {
                    b"" => Key::Esc,
                    b"[200~" => {
                        *paste = Some(Vec::new());
                        return read_input(stdin, paste);
                    }
                    b"[99;9u" | b"[99;33u" | b"[99;6u" => Key::Copy,
                    b"[A" | b"OA" => Key::Prev,
                    b"[B" | b"OB" => Key::Next,
                    b"[Z" => Key::Prev,
                    b"[C" | b"OC" => Key::Right,
                    b"[D" | b"OD" => Key::Left,
                    b"[H" | b"OH" | b"[1~" | b"[7~" => Key::Home,
                    b"[F" | b"OF" | b"[4~" | b"[8~" => Key::End,
                    b"[3~" => Key::Delete,
                    b"[1;2A" => Key::MoveUp,
                    b"[1;2B" => Key::MoveDown,
                    b"[1;5D" => Key::TabLeft,
                    b"[1;5C" => Key::TabRight,
                    b"[5~" => Key::PageUp,
                    b"[6~" => Key::PageDown,
                    s => match parse_mouse(s) {
                        Some(k) => k,
                        None => continue,
                    },
                }
            }
            0x20..=0x7e => Key::Char(b as char),
            0xc0.. => {
                let n = if b >= 0xf0 {
                    3
                } else if b >= 0xe0 {
                    2
                } else {
                    1
                };
                let mut buf = vec![b];
                for _ in 0..n {
                    buf.push(read_byte(stdin).unwrap_or(0));
                }
                match String::from_utf8(buf) {
                    Ok(s) => Key::Char(s.chars().next().unwrap()),
                    Err(_) => continue,
                }
            }
            _ => continue,
        };
    }
}

/// OSC 52 targets the clipboard of the terminal receiving stdout, including over SSH.
fn clipboard_sequence(text: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let a = chunk[0] as usize;
        let b = chunk.get(1).copied().unwrap_or(0) as usize;
        let c = chunk.get(2).copied().unwrap_or(0) as usize;
        encoded.push(ALPHABET[a >> 2] as char);
        encoded.push(ALPHABET[((a & 3) << 4) | (b >> 4)] as char);
        encoded.push(if chunk.len() > 1 {
            ALPHABET[((b & 15) << 2) | (c >> 6)] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            ALPHABET[c & 63] as char
        } else {
            '='
        });
    }
    format!("\x1b]52;c;{encoded}\x07")
}

/// All `*.md` files under `dir`, as relative paths, skipping hidden entries, `target`
/// and any `Attic` directory (closed accounts kept out of the way).
pub fn scan_accounts(dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "target" || name.eq_ignore_ascii_case("attic") {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            scan_accounts(&p, out);
        } else if name.ends_with(".md") {
            let path = p
                .strip_prefix("./")
                .unwrap_or(&p)
                .to_string_lossy()
                .into_owned();
            if let Ok(tabs) = ledger_tabs(&path) {
                out.extend(tabs.into_iter().map(|(id, _)| id));
            }
            out.push(path);
        }
    }
}

/// Search: the query is a case-insensitive substring of the date or the description, or
/// the leading digits of an amount (debit, credit or balance; sign ignored): `150` finds
/// 150.00 and 1500.00, not 2150.00.
fn entry_matches(e: &Entry, q: &str) -> bool {
    let ql = q.to_lowercase();
    if e.date.contains(q) || e.desc.to_lowercase().contains(&ql) {
        return true;
    }
    let digits = q.trim_start_matches('-');
    !digits.is_empty()
        && [fmt_col(e.debit), fmt_col(e.credit), fmt_amount(e.balance)]
            .iter()
            .any(|s| !s.is_empty() && s.trim_start_matches('-').starts_with(digits))
}

/// Fuzzy match, the way `sk` and `fzf` do it: every char of `q` in `s`, in order, case
/// ignored. The score rewards a match at the start of the name or of a word (after `/`,
/// `-`, `_`, `.`, a space, or a lower-to-upper step), one right after the previous, and
/// a short name; a gap between matches costs. None when `q` is not in `s`.
fn fuzzy_score(s: &str, q: &str) -> Option<i64> {
    let (sc, qc): (Vec<char>, Vec<char>) = (s.chars().collect(), q.chars().collect());
    if qc.is_empty() {
        return Some(-(sc.len() as i64));
    }
    let boundary = |i: usize| {
        i == 0 || "/-_. ".contains(sc[i - 1]) || (sc[i - 1].is_lowercase() && sc[i].is_uppercase())
    };
    // greedy left to right, retrying from each possible start of the first char
    let mut best: Option<i64> = None;
    for start in 0..sc.len() {
        if !sc[start].eq_ignore_ascii_case(&qc[0])
            && sc[start].to_lowercase().ne(qc[0].to_lowercase())
        {
            continue;
        }
        let (mut score, mut i, mut prev) = (0i64, start, None::<usize>);
        for c in &qc {
            let Some(at) = (i..sc.len()).find(|&j| sc[j].to_lowercase().eq(c.to_lowercase()))
            else {
                return best;
            };
            score += 1;
            if boundary(at) {
                score += 8;
            }
            match prev {
                Some(p) if p + 1 == at => score += 4,
                Some(p) => score -= ((at - p - 1) as i64).min(6),
                None => score -= (at as i64).min(6),
            }
            prev = Some(at);
            i = at + 1;
        }
        score -= sc.len() as i64 / 8;
        best = Some(best.map_or(score, |b| b.max(score)));
    }
    best
}

/// The accounts `q` fuzzy-matches, best first (ties: shorter, then alphabetical), as
/// names without `.md`.
fn account_matches(q: &str, accounts: &[String]) -> Vec<String> {
    let mut hits: Vec<(i64, &String)> = accounts
        .iter()
        .filter_map(|p| fuzzy_score(&account_name(p), q.trim()).map(|s| (s, p)))
        .collect();
    hits.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.len().cmp(&b.1.len()))
            .then(a.1.cmp(b.1))
    });
    hits.into_iter().map(|(_, p)| account_name(p)).collect()
}

/// Map what was typed in the account field to a file from `accounts`: an exact path
/// (with or without `.md`), else the one file whose name matches, else the best fuzzy
/// match (see `fuzzy_score`). Several files with the same name are an error listing them.
fn resolve_account(id: &str, accounts: &[String]) -> Result<String, String> {
    let with_md = format!("{id}.md");
    if let Some(p) = accounts
        .iter()
        .find(|p| **p == with_md || **p == id || account_name(p) == id)
    {
        return Ok(p.clone());
    }
    let stem = |p: &String| {
        p.rsplit('/')
            .next()
            .unwrap_or(p)
            .trim_end_matches(".md")
            .to_string()
    };
    let named: Vec<&String> = accounts.iter().filter(|p| stem(p) == id).collect();
    match named.as_slice() {
        [one] => return Ok((*one).clone()),
        [_, ..] => {
            return Err(format!(
                "ambiguous: {}",
                named
                    .iter()
                    .map(|p| p.trim_end_matches(".md"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
        [] => {}
    }
    match account_matches(id, accounts).first() {
        Some(name) => Ok(accounts
            .iter()
            .find(|p| account_name(p) == *name)
            .unwrap()
            .clone()),
        None => Err(format!("{id}: no such account")),
    }
}

/// Screen column widths: the date column is wide enough for account names (the account
/// field sits under it), amounts wide enough to type into, and the description gets
/// what is left of the terminal, at least DESC_MIN when that fits.
pub fn tui_widths(
    header: &[String],
    grid: &[[String; 5]],
    cols: usize,
    account_w: usize,
) -> [usize; 5] {
    const DESC_MIN: usize = 48;
    let mut w = natural_widths(header, grid);
    w[0] = w[0].max(10).max(account_w);
    w[2] = w[2].max(10);
    w[3] = w[3].max(10);
    let fixed = 16 + w[0] + w[2] + w[3] + w[4]; // borders and gaps: "| " + 4 * " | " + " |"
    let room = cols
        .saturating_sub(fixed)
        .max(header[1].chars().count())
        .max(8);
    w[1] = w[1].max(DESC_MIN).min(room);
    w
}

/// 0-based screen column where table cell `i` starts.
pub fn cell_start(w: &[usize; 5], i: usize) -> usize {
    2 + w[..i].iter().map(|c| c + 3).sum::<usize>()
}

/// The tail of `s` that fits in a `w` wide field with the cursor after it: (text, cursor offset).
/// A text field as shown: the tail that fits (one cell left for the cursor), scrolled
/// left when the cursor (a char index, clamped) would be off screen. Returns the text
/// and the cursor offset.
pub fn field_view(s: &str, w: usize, cur: usize) -> (String, usize) {
    let n = s.chars().count();
    let cur = cur.min(n);
    let skip = n.saturating_sub(w.saturating_sub(1)).min(cur);
    (s.chars().skip(skip).take(w).collect(), cur - skip)
}

/// Byte offset of char `i` in `s` (its length past the end).
pub fn byte_at(s: &str, i: usize) -> usize {
    s.char_indices().nth(i).map_or(s.len(), |(b, _)| b)
}

fn clipped(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    format!("{}…", s.chars().take(width - 1).collect::<String>())
}

fn clipped_tail(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    format!(
        "…{}",
        s.chars()
            .skip(s.chars().count() - width + 1)
            .collect::<String>()
    )
}

/// Load an account for the screen: the doc plus, when balances are stale, the prompt
/// offering a recalc.
fn load_for_tui(path: &str) -> Result<(Doc, Option<String>), String> {
    let doc = load(path)?;
    let diffs = recalc_diff(&doc.rows);
    let offer = diffs.first().map(|first| {
        let more = if diffs.len() > 1 {
            format!(" (+{} more)", diffs.len() - 1)
        } else {
            String::new()
        };
        format!("{first}{more}. Enter: recalc and save, any other key: leave as is")
    });
    Ok((doc, offer))
}

/// An amount field as shown: right-aligned when not focused; while typing, left-aligned
/// until the `.` is pressed, then aligned on the decimal point (third column from the
/// right). Returns the text padded to `w` and the offset of the cursor (a char index,
/// clamped).
fn amount_view(s: &str, w: usize, focused: bool, cur: usize) -> (String, usize) {
    let n = s.chars().count();
    if !focused {
        let shown: String = s.chars().skip(n.saturating_sub(w)).collect();
        let c = shown.chars().count();
        return (format!("{shown:>w$}"), c);
    }
    if s.contains(['+', '*', '/', '(', ')', ' '])
        || s.trim_start_matches('-').contains('-')
        || s.split_once('.').is_some_and(|(_, d)| d.len() > 2)
    {
        let (text, cur) = field_view(s, w, cur);
        return (format!("{text:<w$}"), cur);
    }
    let cur = cur.min(n);
    match s.split_once('.') {
        Some((int, dec)) => {
            let iw = w.saturating_sub(3);
            let ni = int.chars().count();
            let skipped = ni.saturating_sub(iw);
            let int: String = int.chars().skip(skipped).collect();
            let shown = int.chars().count();
            let off = if cur <= ni {
                (iw - shown + cur.saturating_sub(skipped)).min(iw)
            } else {
                iw + (cur - ni)
            };
            (format!("{int:>iw$}.{dec:<dw$}", dw = w - iw - 1), off)
        }
        None => {
            let (t, c) = field_view(s, w, cur);
            (format!("{t:<w$}"), c)
        }
    }
}

/// Persistent git feedback, independent of search, completion and editing hints.
#[derive(Clone, Copy, Debug, PartialEq)]
enum GitStatus {
    Unknown,
    Updated,
    Current,
    Synced,
    Pending,
    Offline,
    Local,
    Failed,
}

impl GitStatus {
    fn from_note(note: &str, full_sync: bool) -> Self {
        if note.contains("push failed") {
            Self::Pending
        } else if note.contains("fetch failed") {
            Self::Offline
        } else if note.contains("no remote") {
            Self::Local
        } else if note.contains("automatic push disabled") {
            Self::Pending
        } else if note.contains("saved locally") {
            Self::Local
        } else if full_sync {
            Self::Synced
        } else if note.contains("no upstream") {
            Self::Local
        } else if note.contains("not yet pushed") {
            Self::Pending
        } else if note.contains("fast-forwarded") || note.contains("merged") {
            Self::Updated
        } else {
            Self::Current
        }
    }

    fn label(self) -> (&'static str, u8) {
        match self {
            Self::Unknown => ("Git: unchecked", 2),
            Self::Updated => ("✓ Updated", 32),
            Self::Current => ("✓ Up to date", 32),
            Self::Synced => ("✓ Synced", 32),
            Self::Pending => ("↑ Pending push", 33),
            Self::Offline => ("! Offline", 33),
            Self::Local => ("Git: local only", 2),
            Self::Failed => ("! Sync failed", 31),
        }
    }
}

// ponytail: raw mode via `stty` + ANSI escapes; no crates. The screen is a viewport
// over the statement (bottom-aligned, wheel / PgUp / PgDn scroll it; it ends with the
// debit and credit totals between two rules) with a status
// row, bordered entry panel and footer; the whole frame is redrawn in place
// on every key. The fields are one more table row on the same column grid; long
// input scrolls within its field.
//
// Form: Enter next field / submit, Tab|Down next, Shift-Tab|Up prev, Left/Right move
// within the field, Home/End (or Ctrl-A/Ctrl-E) to its ends, Backspace and Delete remove
// the character before and under the cursor, Esc quits. The balance column is a fifth
// field, reached by Enter through an empty debit and credit (or a click, never Tab): a
// balance typed there makes the row the debit or credit that gets there from the
// previous balance (the last row's, or for an edit or `n` the row above's). A
// click on a field focuses it. Amount fields accept arithmetic and evaluate on Enter
// or a field change. Enter on a filled debit submits; an empty one advances to credit.
// Returning to an amount selects it: Backspace clears it and typing replaces it.
// Descriptions are plain text. After a save the account field stays filled but
// "selected": typing replaces it, Enter keeps it. Opening an account with stale
// balances offers a recalc on the status line first.
//
// Account field: what is typed is matched fuzzily against the accounts (`sk` style: the
// chars in order, word starts and runs scoring higher) and the matches are listed on the
// status line, the first one highlighted; Tab (or Down) moves the highlight, Shift-Tab
// (or Up, while no account is open) moves it back, Enter opens the highlighted one; a
// lone match is completed into the field by Tab. A name that is exactly an account
// needs no picking: Tab then goes on to the description as usual.
//
// Statement: a click on an entry, or Up from the account field, selects it; Up/Down
// move the selection, Enter edits it in the fields (date in the first one), `n` starts a
// new entry below it in the fields (same date to begin with; saved, it is selected so
// `n` chains), Space flags it (bold here, `**bold**` in the file), Ctrl-D or
// Delete removes it at once (git has the history), Shift-Up/Shift-Down move it (crossing
// into another day adopts that day), and so does dragging it with the mouse (saved on
// release, Esc cancels), Esc or Down past the last entry return to the form.
//
// Search: `/` (from the statement, an empty description or an empty amount field) opens a
// prompt on the status line; typing selects the nearest match at or above the selection
// (the newest entries are at the bottom), Enter or Up the next older one, Down the next
// newer one, wrapping around. Text matches the date or the description (case ignored),
// digits the start of the debit, credit or balance (sign ignored). Esc closes the prompt
// and keeps the selection.
//
// Ctrl-L closes the account: empty fields, the account list rescanned, cursor in the
// account field.
// Ctrl-H opens a read-only list of entries added during this session, newest first.
// Up/Down and PgUp/PgDn scroll it; Esc or Ctrl-H closes it.
//
// Git: the account picker starts a fetch in the background (unless fetched within
// 15 minutes), and opening an account waits for it. A fixed account opens from disk
// without fetching or syncing on exit. Ctrl-S fetches + commits + pushes in either
// screen. With `mdl.autocommit`, saves commit eligible ledgers. Automatic pushes
// on save or account-picker exit require `mdl.autopush`.
/// A counterpart is a new entry; the source is retained for cancellation and return.
struct Counterpart {
    source: String,
    row: usize,
    date: String,
    transfer: bool,
    choosing: bool,
    origin: Option<(String, Doc)>,
    scope: (bool, bool),
    top: usize,
}

struct Tui {
    h: usize,
    cols: usize,
    /// Statement rows on screen, above the status, entry panel and footer.
    view: usize,
    w: [usize; 5],
    account_w: usize,
    accounts: Vec<String>,
    /// Account (date while editing), description, debit, credit, and the balance to
    /// reach: filled instead of an amount, the row becomes whatever takes the previous
    /// balance there.
    fields: [String; 5],
    focus: usize,
    /// Cursor in the focused field, a char index; usize::MAX (any value past the end)
    /// means the end, so a refilled field needs no bookkeeping.
    cur: usize,
    /// The focused field's value is "selected": Backspace clears it, typing replaces
    /// it. Set on the account field after a save and on an amount field re-entered
    /// with a value.
    select: bool,
    account: Option<(String, Doc)>,
    tabs: Vec<(String, String)>,
    tab_views: Vec<(String, Option<usize>, usize)>,
    /// Rendered statement, each line with the entry it belongs to.
    lines: Vec<(String, Option<usize>)>,
    /// First statement line on screen.
    top: usize,
    /// Selected entry (statement mode).
    sel: Option<usize>,
    /// Entry being edited in the fields; with `insert`, the fields are a new entry to
    /// go right below it instead.
    editing: Option<usize>,
    insert: bool,
    counterpart: Option<Counterpart>,
    /// Mouse button down on an entry: where it was (index, date) when pressed. The
    /// entry follows the pointer in memory; the release saves.
    drag: Option<(usize, String)>,
    msg: String,
    /// Snapshots of successfully posted entries, across all accounts in this session.
    posts: Vec<(String, Entry)>,
    /// Number of newest posts skipped in the history view; None closes it.
    history_scroll: Option<usize>,
    help: bool,
    /// Copy mode column; clipboard writes happen only on an explicit copy key.
    marked: Option<usize>,
    clipboard: Option<String>,
    /// The search prompt, while open.
    search: Option<String>,
    /// The selection when the search began: where retyping the query searches from.
    search_start: Option<usize>,
    /// The open account has stale balances; Enter fixes them.
    offer_recalc: bool,
    dir: &'static Path,
    in_repo: bool,
    /// A command-line account stays open for the entire session.
    fixed_account: bool,
    /// Account scope and save policy, refreshed when opening an account.
    account_git: bool,
    autocommit: bool,
    last_pull: Option<Instant>,
    /// The pull running in the background, started when the screen opens (and by
    /// `pull_if_due`); opening an account joins it first.
    pull_job: Option<std::thread::JoinHandle<Result<(bool, &'static str), String>>>,
    /// The highlighted account match: for which text in the account field, and its index
    /// in `account_matches`; any other text means the first match.
    pick: (String, usize),
    git_status: Cell<GitStatus>,
    busy: Cell<Option<(&'static str, Instant)>>,
    /// Exit progress is printed after raw mode and the statement are cleared.
    exiting: bool,
}

impl Tui {
    fn new() -> Tui {
        let (h, cols) = term_size();
        let mut accounts = vec![];
        scan_accounts(Path::new("."), &mut accounts);
        accounts.sort();
        let account_w = accounts
            .iter()
            .map(|p| p.trim_end_matches(".md").chars().count())
            .max()
            .unwrap_or(0)
            .min(24);
        let header: Vec<String> = ["date", "description", "debit", "credit", "balance"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let dir = Path::new(".");
        Tui {
            h,
            cols,
            view: h.saturating_sub(if h >= 12 { 6 } else { 3 }),
            w: tui_widths(&header, &[], cols, account_w),
            account_w,
            accounts,
            fields: Default::default(),
            focus: 0,
            cur: usize::MAX,
            select: false,
            account: None,
            tabs: vec![],
            tab_views: vec![],
            lines: vec![],
            top: 0,
            sel: None,
            editing: None,
            insert: false,
            counterpart: None,
            drag: None,
            msg: String::new(),
            posts: vec![],
            history_scroll: None,
            help: false,
            marked: None,
            clipboard: None,
            search: None,
            search_start: None,
            offer_recalc: false,
            dir,
            in_repo: git::is_repo(dir),
            fixed_account: false,
            account_git: true,
            autocommit: false,
            last_pull: None,
            pull_job: None,
            pick: (String::new(), 0),
            git_status: Cell::new(GitStatus::Unknown),
            busy: Cell::new(None),
            exiting: false,
        }
    }

    fn rows(&self) -> &[Entry] {
        self.account.as_ref().map_or(&[], |(_, d)| &d.rows)
    }

    fn stem(&self) -> String {
        self.account
            .as_ref()
            .map(|(p, _)| {
                if account_parts(p).1.is_some() {
                    account_name(p)
                } else if self.fixed_account {
                    Path::new(p)
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                } else {
                    p.trim_end_matches(".md").to_string()
                }
            })
            .unwrap_or_default()
    }

    // ---- statement viewport ------------------------------------------------

    /// Re-render the statement after the account or its rows changed.
    fn rebuild(&mut self) {
        let had_tabs = usize::from(!self.tabs.is_empty());
        self.tabs = self
            .account
            .as_ref()
            .and_then(|(p, _)| ledger_tabs(p).ok())
            .unwrap_or_default();
        self.view = (self.view + had_tabs).saturating_sub(usize::from(!self.tabs.is_empty()));
        let mut lines = vec![];
        if let Some((path, doc)) = &self.account {
            let g = grid(&doc.rows, false);
            let foot = totals(&doc.rows);
            self.w = tui_widths(
                &doc.header,
                &[g.as_slice(), std::slice::from_ref(&foot)].concat(),
                self.cols,
                self.account_w,
            );
            let title = doc.title().map_or(path.as_str(), |t| t[2..].trim());
            lines.push((title.to_string(), None));
            lines.extend(render_lines(&doc.header, &g, &self.w, Some(&foot)));
        }
        self.lines = lines;
        match self.sel {
            Some(i) => self.show_row(i),
            None => self.top = usize::MAX, // bottom
        }
        self.clamp_top();
    }

    fn clamp_top(&mut self) {
        self.top = self.top.min(self.lines.len().saturating_sub(self.view));
    }

    /// Scroll just enough for entry `i` (all its lines) to be on screen.
    fn show_row(&mut self, i: usize) {
        let idx: Vec<usize> = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, (_, e))| *e == Some(i))
            .map(|(n, _)| n)
            .collect();
        if let (Some(&first), Some(&last)) = (idx.first(), idx.last()) {
            if first < self.top {
                self.top = first;
            } else if last >= self.top + self.view {
                self.top = last + 1 - self.view;
            }
        }
        self.clamp_top();
    }

    fn select_row(&mut self, i: usize) {
        self.sel = Some(i);
        self.show_row(i);
    }

    /// The entry drawn on screen row `y` (1-based), if any.
    fn entry_at(&self, y: usize) -> Option<usize> {
        let y = y.saturating_sub(usize::from(!self.tabs.is_empty()));
        let pad = self.view.saturating_sub(self.lines.len());
        if y == 0 || y > self.view || y <= pad {
            return None;
        }
        self.lines.get(self.top + y - 1 - pad).and_then(|(_, e)| *e)
    }

    /// Drag in progress: walk the selected entry to `target`, in memory only.
    fn drag_to(&mut self, target: usize) {
        let Some(mut i) = self.sel else { return };
        let Some((_, doc)) = self.account.as_mut() else {
            return;
        };
        while i != target {
            match move_entry(&mut doc.rows, i, target < i) {
                Ok(j) => i = j,
                Err(_) => break,
            }
        }
        self.select_row(i);
        self.rebuild();
    }

    /// Esc during a drag: put the entry back (nothing was saved) and keep it selected.
    fn cancel_drag(&mut self) {
        let Some((from, _)) = self.drag.take() else {
            return;
        };
        let Some((path, doc)) = self.account.as_mut() else {
            return;
        };
        match load(path) {
            Ok(d) => {
                *doc = d;
                self.select_row(from);
                self.rebuild();
                self.msg = "drag cancelled".into();
            }
            Err(e) => self.msg = e,
        }
    }

    /// Button up (or any key that interrupts a drag): save if the entry moved.
    fn end_drag(&mut self) {
        let Some((from, date0)) = self.drag.take() else {
            return;
        };
        let Some(j) = self.sel else { return };
        if j == from {
            return;
        }
        match self.save(&format!("move row {} to row {}", from + 1, j + 1)) {
            Ok(note) => {
                let after = &self.rows()[j].date;
                let day = if *after == date0 {
                    String::new()
                } else {
                    format!(", now {after}")
                };
                self.msg = format!(
                    "row {} moved to row {}{day}{}",
                    from + 1,
                    j + 1,
                    if note.is_empty() {
                        String::new()
                    } else {
                        format!("; {note}")
                    }
                );
            }
            Err(e) => self.msg = e,
        }
    }

    fn copy_text(&self, column: usize) -> String {
        if let Some(row) = self
            .sel
            .filter(|_| !self.edit_form())
            .and_then(|i| self.rows().get(i))
        {
            match column {
                0 => row.date.clone(),
                1 => row.desc.clone(),
                2 => fmt_col(row.debit),
                3 => fmt_col(row.credit),
                _ => fmt_amount(row.balance),
            }
        } else {
            self.fields[column].clone()
        }
    }

    fn draw(&self) -> String {
        if let Some(column) = self.marked {
            let label = [
                "Date / account",
                "Description",
                "Debit",
                "Credit",
                "Balance",
            ][column];
            let text = self.copy_text(column);
            let mut out =
                format!("\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?25l\x1b[H\x1b[J{label} marked\r\n");
            out += &format!(
                "{}\r\n\r\n",
                clipped("Left/Right field · Ctrl-Y copy · Esc back", self.cols)
            );
            // Native mouse selection remains available for the terminal's Cmd-C.
            out += "\x1b[7m";
            for (i, c) in text.chars().filter(|c| !c.is_control()).enumerate() {
                if i >= self.cols * self.h.saturating_sub(5) {
                    break;
                }
                if i > 0 && i % self.cols == 0 {
                    out += "\r\n";
                }
                out.push(c);
            }
            out += "\x1b[0m";
            return out;
        }
        let mut out = String::from("\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        out += &self.draw_screen();
        if self.help {
            let mut lines = vec![("", "Keyboard help")];
            if !self.tabs.is_empty() {
                lines.extend([
                    ("Ctrl-P / Ctrl-N", "Previous / next tab"),
                    ("Ctrl-Left / Ctrl-Right", "Switch tabs (or click)"),
                    ("", "Finish or cancel an entry before switching tabs"),
                ]);
            }
            lines.extend([
                ("Enter", "Next field / save / edit selected row"),
                ("Tab / Shift-Tab", "Move between fields"),
                ("t", "Transfer selected row"),
                ("r", "Reverse selected row"),
                ("n", "Insert row"),
                ("Space", "Flag selected row"),
                ("Delete", "Delete selected row"),
                ("v / Ctrl-B", "Mark row value / field for copy"),
                ("Ctrl-Y", "Copy marked value via OSC 52"),
                ("/", "Search"),
                ("Ctrl-H", "Session history"),
                ("Ctrl-L", "Clear entry"),
                ("Ctrl-S", "Sync"),
            ]);
            let width = self.cols.saturating_sub(4).min(70);
            lines.truncate(self.h.saturating_sub(5));
            lines.push(("? / Esc / Enter", "Close help"));
            let height = lines.len() + 2;
            let top = self.h.saturating_sub(height) / 2 + 1;
            let left = self.cols.saturating_sub(width + 2) / 2 + 1;
            out += "\x1b[?25l\x1b[0m";
            out += &format!("\x1b[{top};{left}H┌{}┐", "─".repeat(width));
            let inner = width.saturating_sub(2);
            // Keep descriptions aligned, leaving room for them on narrow terminals.
            let key_width = lines
                .iter()
                .map(|(key, _)| key.len())
                .max()
                .unwrap_or(0)
                .min(inner / 2);
            for (i, (key, description)) in lines.iter().enumerate() {
                let text = if key.is_empty() {
                    let text = clipped(description, inner);
                    let style = if i == 0 { "\x1b[1m" } else { "\x1b[2m" };
                    format!("{style}{text:<inner$}\x1b[0m")
                } else {
                    let key = clipped(key, key_width);
                    let description_width = inner.saturating_sub(key_width + 2);
                    let description = clipped(description, description_width);
                    format!("\x1b[1m{key:<key_width$}\x1b[0m  {description:<description_width$}")
                };
                out += &format!("\x1b[{};{left}H│ {text} │", top + i + 1);
            }
            out += &format!("\x1b[{};{left}H└{}┘", top + height - 1, "─".repeat(width));
        }
        out
    }

    fn draw_screen(&self) -> String {
        if self.history_scroll.is_some() {
            return self.history_view();
        }
        let mut out = String::from("\x1b[?25l\x1b[H");
        if !self.tabs.is_empty() {
            let strip = self
                .visible_tabs()
                .into_iter()
                .map(|(_, label)| label)
                .collect::<Vec<_>>()
                .join(" ");
            out += &format!("\x1b[2K{}\r\n", clipped(&strip, self.cols));
        }
        let pad = self.view.saturating_sub(self.lines.len());
        for r in 0..self.view {
            out += "\x1b[2K";
            if r >= pad {
                if let Some((text, entry)) = self.lines.get(self.top + r - pad) {
                    let hl = entry.is_some() && *entry == self.sel;
                    let bold = entry.is_some_and(|i| self.rows()[i].bold);
                    if bold {
                        out += "\x1b[1m";
                    }
                    if hl {
                        out += "\x1b[7m";
                    }
                    out.extend(text.chars().take(self.cols));
                    if hl || bold {
                        out += "\x1b[0m";
                    }
                }
            }
            out += "\r\n";
        }
        let status = if let Some(q) = &self.search {
            let hint = if self.msg.is_empty() {
                "Enter/Up older, Down newer, Esc done"
            } else {
                self.msg.as_str()
            };
            format!("/{q}   {hint}")
        } else if !self.msg.is_empty() {
            self.msg.clone()
        } else if let Some(draft) = self.counterpart.as_ref().filter(|d| !d.choosing) {
            format!(
                "{} to {}: Enter saves, Tab next, Esc cancels",
                if draft.transfer {
                    "Transfer counterpart"
                } else {
                    "Reversal"
                },
                self.stem()
            )
        } else if let Some(i) = self.editing {
            let what = if self.insert {
                "new row below row"
            } else {
                "editing row"
            };
            format!("{what} {}: Enter saves, Esc cancels", i + 1)
        } else if let Some(i) = self.sel {
            format!("row {}: Enter edit, n new below, t transfer, r reverse, Space flag, Ctrl-D delete, Shift-Up/Down move, Esc back", i + 1)
        } else if self.focus == 4 {
            "balance to reach: Enter adds the debit or credit that gets there (empty: a note)"
                .into()
        } else if let Some(strip) = self.completion_strip() {
            strip
        } else if self.counterpart.as_ref().is_some_and(|d| d.choosing) {
            "Destination account: Enter chooses, Esc cancels".into()
        } else {
            String::new()
        };
        out += "\x1b[2K";
        // the completion strip carries its own highlight escapes and is already cut to fit
        if status.contains('\x1b') {
            out += &status;
        } else {
            out.extend(status.chars().take(self.cols));
        }
        if self.panel_expanded() {
            let title = if let Some(draft) = &self.counterpart {
                if draft.transfer {
                    format!("Transfer counterpart from {}", account_name(&draft.source))
                } else {
                    format!("Reverse row {}", draft.row + 1)
                }
            } else {
                match self.editing {
                    Some(i) if self.insert => format!("Insert below row {}", i + 1),
                    Some(i) => format!("Editing row {}", i + 1),
                    None => "New entry".into(),
                }
            };
            let width = self.w.iter().sum::<usize>() + 16;
            let title: String = title.chars().take(width.saturating_sub(5)).collect();
            out += &format!(
                "\r\n\x1b[2K\x1b[2m╭─ {title} {}╮\x1b[0m",
                "─".repeat(width.saturating_sub(title.chars().count() + 5))
            );
            out += "\r\n\x1b[2K\x1b[2m│ \x1b[0m";
            let first = if self.counterpart.as_ref().is_some_and(|d| d.choosing) {
                "To account"
            } else if self.edit_form() {
                "Date"
            } else {
                "Account"
            };
            for (i, label) in [first, "Description", "Debit", "Credit", "Balance"]
                .iter()
                .enumerate()
            {
                let label: String = label.chars().take(self.w[i]).collect();
                let style = if i == self.focus {
                    "\x1b[1;36m"
                } else {
                    "\x1b[2m"
                };
                out += &format!(
                    "{style}{label:<width$}\x1b[0m\x1b[2m │{}\x1b[0m",
                    if i < 4 { " " } else { "" },
                    width = self.w[i]
                );
            }
        }
        out += "\r\n\x1b[2K\x1b[2m│ \x1b[0m";
        let view = |i: usize| {
            let (f, w) = (&self.fields[i], self.w[i]);
            let cur = if i == self.focus {
                self.cur()
            } else if i == 0 && self.edit_form() {
                0
            } else {
                usize::MAX
            };
            if i == 0 && self.edit_form() {
                (f.chars().take(w).collect(), cur.min(9))
            } else if i >= 2 {
                amount_view(f, w, i == self.focus, cur)
            } else {
                field_view(f, w, cur)
            }
        };
        for i in 0..5 {
            // Keep the terminal's background under the cursor: reverse video can
            // give the field the same color as the terminal's configured cursor.
            let style = if i == self.focus {
                "\x1b[1;4m"
            } else {
                "\x1b[0m"
            };
            let (shown, _) = view(i);
            out += &format!(
                "{style}{shown:<width$}\x1b[0m\x1b[2m │{}\x1b[0m",
                if i < 4 { " " } else { "" },
                width = self.w[i]
            );
        }
        if self.panel_expanded() {
            out += &format!(
                "\r\n\x1b[2K\x1b[2m╰{}╯\x1b[0m",
                "─".repeat(self.w.iter().sum::<usize>() + 14)
            );
        }
        out += "\r\n";
        out += &self.footer();
        if let Some(q) = &self.search {
            out += &format!(
                "\x1b[{};{}H\x1b[?25h",
                self.view + usize::from(!self.tabs.is_empty()) + 1,
                (2 + q.chars().count()).min(self.cols)
            );
        } else if self.sel.is_none() || self.edit_form() {
            let col = cell_start(&self.w, self.focus) + view(self.focus).1;
            out += &format!("\x1b[{};{}H\x1b[?25h", self.field_row(), col + 1);
        }
        out
    }

    fn history_page(&self) -> usize {
        self.h
            .saturating_sub(if self.h >= 7 { 6 } else { 3 })
            .max(1)
    }

    fn history_view(&self) -> String {
        let show_account = !self.fixed_account
            || self.counterpart.as_ref().is_some_and(|d| d.transfer)
            || self
                .account
                .as_ref()
                .is_some_and(|(current, _)| self.posts.iter().any(|(path, _)| path != current));
        let mut headers = vec!["Date", "Account", "Description", "Debit", "Credit"];
        if !show_account {
            headers.remove(1);
        }
        let rows: Vec<Vec<String>> = self
            .posts
            .iter()
            .rev()
            .map(|(path, e)| {
                let mut row = vec![
                    e.date.clone(),
                    account_name(path),
                    e.desc.clone(),
                    fmt_col(e.debit),
                    fmt_col(e.credit),
                ];
                if !show_account {
                    row.remove(1);
                }
                row
            })
            .collect();
        let desc = headers.len() - 3;
        let mut widths: Vec<usize> = headers
            .iter()
            .enumerate()
            .map(|(i, header)| {
                rows.iter()
                    .map(|r| r[i].chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(header.len())
                    .min(if i == desc { 48 } else { 24 })
            })
            .collect();
        let room = self.cols.saturating_sub(3 * headers.len() + 1);
        while widths.iter().sum::<usize>() > room {
            let Some((i, _)) = widths
                .iter()
                .enumerate()
                .filter(|(_, w)| **w > 1)
                .max_by_key(|(_, w)| **w)
            else {
                break;
            };
            widths[i] -= 1;
        }
        widths[desc] += room.saturating_sub(widths.iter().sum());
        let border = |left: &str, joint: &str, right: &str| {
            format!(
                "{left}{}{right}",
                widths
                    .iter()
                    .map(|w| "─".repeat(w + 2))
                    .collect::<Vec<_>>()
                    .join(joint)
            )
        };
        let line = |cells: &[String], header: bool| {
            let mut out = String::from("│");
            for (i, (cell, &w)) in cells.iter().zip(&widths).enumerate() {
                let text = if show_account && i == 1 {
                    clipped_tail(cell, w)
                } else {
                    clipped(cell, w)
                };
                if !header && i >= cells.len() - 2 {
                    out += &format!(" {text:>w$} │");
                } else {
                    out += &format!(" {text:<w$} │");
                }
            }
            out
        };
        let page = self.history_page();
        let scroll = self
            .history_scroll
            .unwrap_or(0)
            .min(rows.len().saturating_sub(page));
        let range = if rows.is_empty() {
            "0 entries".into()
        } else {
            format!(
                "{}–{} of {}",
                scroll + 1,
                (scroll + page).min(rows.len()),
                rows.len()
            )
        };
        let mut lines = vec![format!(
            "\x1b[1;36m{}\x1b[0m",
            clipped(
                &format!("Session history · {range} · newest first"),
                self.cols
            )
        )];
        if self.h >= 7 {
            lines.push(border("┌", "┬", "┐"));
        }
        lines.push(format!(
            "\x1b[1m{}\x1b[0m",
            line(
                &headers.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                true
            )
        ));
        if self.h >= 7 {
            lines.push(border("├", "┼", "┤"));
        }
        for i in 0..page {
            lines.push(match rows.get(scroll + i) {
                Some(row) => line(row, false),
                None if rows.is_empty() && i == 0 => format!(
                    "│ {:<w$} │",
                    clipped("No entries posted yet", self.cols.saturating_sub(4)),
                    w = self.cols.saturating_sub(4)
                ),
                None => line(&vec![String::new(); headers.len()], false),
            });
        }
        if self.h >= 7 {
            lines.push(border("└", "┴", "┘"));
        }
        let mut out = String::from("\x1b[?25l\x1b[H");
        for line in lines {
            out += &format!("\x1b[2K{line}\r\n");
        }
        out += &self.footer();
        out
    }

    fn footer(&self) -> String {
        let mut out = String::from("\x1b[2K");
        let (indicator, color) = self.git_indicator();
        let indicator: String = indicator.chars().take(self.cols).collect();
        let room = self.cols.saturating_sub(indicator.chars().count() + 2);
        let hint = if self.history_scroll.is_some() {
            "↑/↓ scroll · PgUp/PgDn · Ctrl-H/Esc back"
        } else if self.counterpart.as_ref().is_some_and(|d| d.choosing) {
            "Enter choose account · Tab matches · Esc cancel"
        } else if self.edit_form() {
            "Enter save · Tab next · Ctrl-H posts · Esc cancel"
        } else if self.sel.is_some() {
            "Enter edit · v copy · t transfer · r reverse · n insert · / search · Ctrl-H posts · Esc back"
        } else {
            "Enter next / save · Tab next · Ctrl-H posts · Ctrl-S sync"
        };
        let hint: String = hint.chars().take(room).collect();
        out += &format!("\x1b[2m{hint:<room$}\x1b[0m");
        if !indicator.is_empty() {
            let col = self.cols - indicator.chars().count() + 1;
            out += &format!("\x1b[{col}G\x1b[{color}m{indicator}\x1b[0m");
        }
        out
    }

    fn resize(&mut self, h: usize, cols: usize) {
        self.h = h;
        self.cols = cols;
        self.view = h
            .saturating_sub(if self.panel_expanded() { 6 } else { 3 })
            .saturating_sub(usize::from(!self.tabs.is_empty()));
        if self.account.is_none() {
            let header = ["date", "description", "debit", "credit", "balance"].map(String::from);
            self.w = tui_widths(&header, &[], cols, self.account_w);
        }
        self.rebuild();
    }

    fn panel_expanded(&self) -> bool {
        self.h >= 12
    }

    fn field_row(&self) -> usize {
        self.view + usize::from(!self.tabs.is_empty()) + if self.panel_expanded() { 4 } else { 2 }
    }

    fn git_indicator(&self) -> (String, u8) {
        if !self.git_enabled() {
            return (String::new(), 2);
        }
        let activity = self.busy.get().or_else(|| {
            self.pull_job
                .as_ref()
                .map(|_| ("Fetching…", self.last_pull.unwrap_or_else(Instant::now)))
        });
        if let Some((label, start)) = activity {
            let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            return (
                format!(
                    "{} {label}",
                    frames[(start.elapsed().as_millis() / 80) as usize % frames.len()]
                ),
                36,
            );
        }
        let (text, color) = self.git_status.get().label();
        (text.into(), color)
    }

    /// Keep painting while git runs, retaining the existing serialization of edits
    /// and syncs. Terminal input remains queued until the operation completes.
    fn animate<T: Send>(&self, label: &'static str, work: impl FnOnce() -> T + Send) -> T {
        self.busy.set(Some((label, Instant::now())));
        #[cfg(not(test))]
        if self.exiting && !io::stderr().is_terminal() {
            eprintln!("{label}");
        }
        let result = std::thread::scope(|scope| {
            let job = scope.spawn(work);
            while !job.is_finished() {
                // A save may have changed rows before the viewport is rebuilt;
                // repaint only the independent footer during a blocking operation.
                #[cfg(not(test))]
                {
                    if self.exiting {
                        if io::stderr().is_terminal() {
                            let (text, _) = self.git_indicator();
                            eprint!("\r\x1b[2K\x1b[36m{text}\x1b[0m");
                            io::stderr().flush().ok();
                        }
                    } else {
                        print!("\x1b7\x1b[{};1H{}\x1b8", self.h, self.footer());
                        io::stdout().flush().ok();
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            job.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        #[cfg(not(test))]
        if self.exiting && io::stderr().is_terminal() {
            eprint!("\r\x1b[2K");
            io::stderr().flush().ok();
        }
        self.busy.set(None);
        result
    }

    fn paint(&self) {
        // Tests exercise the same operation without dumping terminal frames.
        #[cfg(not(test))]
        {
            print!("{}", self.draw());
            io::stdout().flush().ok();
        }
    }

    fn record_git(&self, result: &Result<String, String>, full_sync: bool) {
        let status = match result {
            Err(_) => GitStatus::Failed,
            Ok(note) => GitStatus::from_note(note, full_sync),
        };
        self.git_status.set(status);
        if matches!(
            status,
            GitStatus::Updated | GitStatus::Current | GitStatus::Synced
        ) && (git::pending(self.dir).is_ok_and(|p| !p.is_empty()) || git::unpushed(self.dir) > 0)
        {
            self.git_status.set(GitStatus::Pending);
        }
    }

    // ---- fields ------------------------------------------------------------

    /// Move focus; an amount field left behind is normalised (`1234.50`, empty for 0),
    /// and one entered with a value in it is "selected": Backspace clears it, typing
    /// replaces it.
    fn set_focus(&mut self, f: usize) {
        if self.fixed_account && !self.edit_form() && f == 0 {
            return;
        }
        if self.focus >= 2 && self.focus != f && !self.finish_amount() {
            return;
        }
        self.focus = f;
        self.cur = if f == 0 && self.edit_form() {
            0
        } else {
            usize::MAX
        };
        self.select = f >= 2 && !self.fields[f].is_empty();
    }

    // ---- account completion ------------------------------------------------

    /// The accounts the account field's text matches, best first; empty when the field
    /// is empty or in use as a date (an edit).
    fn completions(&self) -> Vec<String> {
        let q = self.fields[0].trim();
        if (self.fixed_account && self.counterpart.is_none()) || self.edit_form() || q.is_empty() {
            return vec![];
        }
        if let Some(draft) = &self.counterpart {
            let accounts: Vec<String> = self
                .accounts
                .iter()
                .filter(|p| **p != draft.source)
                .cloned()
                .collect();
            account_matches(q, &accounts)
        } else {
            account_matches(q, &self.accounts)
        }
    }

    /// The account field's text names an account outright (a path or a file name).
    fn exact_account(&self) -> bool {
        let id = self.fields[0].trim();
        let with_md = format!("{id}.md");
        self.accounts.iter().any(|p| {
            *p == with_md
                || *p == id
                || account_name(p) == id
                || p.rsplit('/').next().unwrap_or(p).trim_end_matches(".md") == id
        })
    }

    /// Index of the highlighted match for the field's current text.
    fn pick(&self) -> usize {
        if self.pick.0 == self.fields[0] {
            self.pick.1
        } else {
            0
        }
    }

    /// Tab / Shift-Tab in the account field: move the highlight when there is a list to
    /// move it on; a lone match is completed into the field instead (the next Tab then
    /// goes on, as for any exact name). False when the key should do what it normally
    /// does.
    fn cycle_pick(&mut self, forward: bool) -> bool {
        if self.focus != 0 || self.edit_form() || self.exact_account() {
            return false;
        }
        let names = self.completions();
        match names.as_slice() {
            [] => false,
            [one] => {
                self.fields[0] = one.clone();
                self.cur = usize::MAX;
                true
            }
            _ => {
                let (i, n) = (self.pick(), names.len());
                self.pick = (
                    self.fields[0].clone(),
                    if forward {
                        (i + 1) % n
                    } else {
                        (i + n - 1) % n
                    },
                );
                true
            }
        }
    }

    /// The status line while typing an account name: the matches, the picked one in
    /// reverse video, as many as fit the width. None when there is nothing to show.
    fn completion_strip(&self) -> Option<String> {
        if self.focus != 0 || self.edit_form() || self.sel.is_some() {
            return None;
        }
        let names = self.completions();
        if names.is_empty() || (names.len() == 1 && self.exact_account()) {
            return None;
        }
        let (pick, mut used, mut out) = (self.pick(), 0usize, String::new());
        for (i, name) in names.iter().enumerate() {
            let w = name.chars().count();
            if used + w + if used > 0 { 2 } else { 0 } > self.cols.saturating_sub(2) {
                out += "  …";
                break;
            }
            if used > 0 {
                out += "  ";
                used += 2;
            }
            if i == pick {
                out += &format!("\x1b[7m{name}\x1b[0m");
            } else {
                out += name;
            }
            used += w;
        }
        Some(out)
    }

    /// Enter: evaluate an amount, then next field or submit. A filled debit
    /// submits too, since the credit is then meant to be empty; when it is not (an edit
    /// turning a credit into a debit) Enter goes there so the conflict is in view. An
    /// empty credit after an empty debit goes on to the balance field (Tab never does).
    fn enter(&mut self) {
        if self.focus >= 2 && !self.finish_amount() {
            return;
        }
        let amount = |s: &str| parse_amount(s.trim()).unwrap_or(0);
        let debit_done =
            self.focus == 2 && amount(&self.fields[2]) != 0 && amount(&self.fields[3]) == 0;
        let no_amount = amount(&self.fields[2]) == 0 && amount(&self.fields[3]) == 0;
        match (self.edit_form(), self.focus) {
            (false, 0) => self.open(),
            (_, 3) if no_amount => self.set_focus(4),
            (false, 3 | 4) => self.add(),
            (true, 3 | 4) => self.submit_edit(),
            (false, 2) if debit_done => self.add(),
            (true, 2) if debit_done => self.submit_edit(),
            (_, f) => self.set_focus(f + 1),
        }
    }

    /// The debit and credit the fields describe: as typed, or, with a balance to reach
    /// in the last field, whatever takes the balance there from `from` (the balance of
    /// the row before the one being saved).
    fn amounts(&self, from: i64) -> Result<(i64, i64), String> {
        let d = amount_arg(self.fields[2].trim())?;
        let c = amount_arg(self.fields[3].trim())?;
        let target = self.fields[4].trim();
        if target.is_empty() {
            return Ok((d, c));
        }
        if d != 0 || c != 0 {
            return Err("an amount or a balance to reach, not both".into());
        }
        let diff = amount_arg(target)? - from;
        if diff == 0 {
            return Err(format!("the balance is {} already", fmt_amount(from)));
        }
        Ok((diff.max(0), (-diff).max(0)))
    }

    /// Cursor position in the focused field, clamped to its length.
    fn cur(&self) -> usize {
        self.cur.min(self.fields[self.focus].chars().count())
    }

    fn edit_form(&self) -> bool {
        self.editing.is_some() || self.counterpart.as_ref().is_some_and(|d| !d.choosing)
    }

    fn date_field(&self) -> bool {
        self.edit_form() && self.focus == 0
    }

    /// Date digits overwrite fixed slots; other text is inserted at the cursor.
    fn insert_char(&mut self, c: char) {
        if self.date_field() {
            if c.is_ascii_digit() {
                let at = self.cur().min(9);
                self.fields[0].replace_range(at..at + 1, &c.to_string());
                self.cur = match at {
                    3 | 6 => at + 2,
                    _ => (at + 1).min(9),
                };
            }
            return;
        }
        let cur = self.cur();
        let f = &mut self.fields[self.focus];
        f.insert(byte_at(f, cur), c);
        self.cur = cur + 1;
    }

    /// Remove the char before (Backspace) or under (Delete) the cursor.
    fn erase(&mut self, before: bool) {
        if self.date_field() {
            let cur = self.cur().min(9);
            if before && cur == 0 {
                return;
            }
            let at = if before {
                match cur {
                    5 | 8 => cur - 2,
                    _ => cur - 1,
                }
            } else {
                cur
            };
            self.fields[0].replace_range(at..at + 1, " ");
            self.cur = at;
            return;
        }
        let cur = self.cur();
        let f = &mut self.fields[self.focus];
        let at = if before {
            cur.checked_sub(1)
        } else {
            Some(cur).filter(|&c| c < f.chars().count())
        };
        if let Some(at) = at {
            f.remove(byte_at(f, at));
            self.cur = at;
        }
    }

    /// Evaluate before leaving an amount field; keep invalid input available to fix.
    fn finish_amount(&mut self) -> bool {
        let s = self.fields[self.focus].trim();
        match amount_arg(s) {
            Ok(v) => {
                self.fields[self.focus] = if self.focus == 4 && !s.is_empty() {
                    fmt_amount(v)
                } else {
                    fmt_col(v)
                };
                self.cur = usize::MAX;
                true
            }
            Err(e) => {
                self.msg = e;
                false
            }
        }
    }

    /// Amounts accept arithmetic while typing; Enter or a field change evaluates it.
    fn type_amount(&mut self, c: char) {
        if !(c.is_ascii_digit() || " .+-*/()".contains(c)) || self.fields[self.focus].len() >= 256 {
            return;
        }
        if c == '.' {
            let before = &self.fields[self.focus][..byte_at(&self.fields[self.focus], self.cur())];
            if before.is_empty() || before.ends_with(['+', '-', '*', '/', '(']) {
                self.insert_char('0');
            }
        }
        self.insert_char(c);
    }

    // ---- actions -----------------------------------------------------------

    pub fn save(&self, what: &str) -> Result<String, String> {
        let (path, doc) = self.account.as_ref().ok_or("account?")?;
        doc.save(path)?;
        self.save_git(what)
    }

    fn save_git(&self, what: &str) -> Result<String, String> {
        let (path, _) = self.account.as_ref().ok_or("account?")?;
        if !self.git_enabled() {
            return Ok(String::new());
        }
        let result = if self.autocommit {
            self.animate("Saving…", || {
                git::commit_push(
                    self.dir,
                    account_parts(path).0,
                    &format!("mdl: {} {what}", account_name(path)),
                )
            })
        } else {
            Ok(String::new())
        };
        if result.as_ref().is_ok_and(|note| note.is_empty()) {
            self.git_status.set(GitStatus::Pending);
        } else {
            self.record_git(&result, result.as_ref().is_ok_and(|n| n == "pushed"));
        }
        result
    }

    fn git_enabled(&self) -> bool {
        self.in_repo && self.account_git
    }

    /// Start a pull in the background, unless one is running, the tree was fetched (by
    /// anything, in any session) less than SYNC_EVERY ago, or this session already tried
    /// recently and failed.
    fn start_pull(&mut self) {
        const SYNC_EVERY: u64 = 15 * 60;
        let tried = self
            .last_pull
            .is_some_and(|t| t.elapsed().as_secs() < SYNC_EVERY);
        if !self.git_enabled() || self.pull_job.is_some() || tried {
            return;
        }
        self.last_pull = Some(Instant::now());
        if git::fetched_ago(self.dir).is_some_and(|d| d.as_secs() < SYNC_EVERY) {
            return;
        }
        let dir = self.dir;
        self.pull_job = Some(std::thread::spawn(move || git::pull(dir)));
    }

    /// The background pull has ended (the idle loop asks, to show its note).
    fn pull_done(&self) -> bool {
        self.pull_job.as_ref().is_some_and(|j| j.is_finished())
    }

    /// Wait for the background pull, if any, and return its note.
    fn finish_pull(&mut self) -> Result<String, String> {
        let Some(job) = self.pull_job.take() else {
            return Ok(String::new());
        };
        let result = self.animate("Fetching…", move || match job.join() {
            Ok(r) => r.map(|(_, n)| n.to_string()),
            Err(_) => Err("sync failed".into()),
        });
        self.record_git(&result, false);
        result
    }

    /// Fetch before editing (see `start_pull` for when), waiting for it to end.
    fn pull_if_due(&mut self) -> Result<String, String> {
        self.start_pull();
        self.finish_pull()
    }

    fn open(&mut self) {
        if self.fixed_account {
            self.set_focus(1);
            return;
        }
        let id = self.fields[0].trim().to_string();
        let mut opened = self.account.is_some();
        if !id.is_empty() && self.stem() != id {
            opened = false;
            // the highlighted match when there is a list, else the name as typed
            let target = match self.completions().get(self.pick()) {
                Some(name) if !self.exact_account() => resolve_account(name, &self.accounts),
                _ => resolve_account(&id, &self.accounts),
            };
            match target.and_then(|path| self.open_path(&path)) {
                Ok(()) => opened = true,
                Err(e) => self.msg = e,
            }
        }
        if opened {
            self.focus = 1;
            self.cur = usize::MAX;
        }
    }

    /// Open an exact path, including accounts supplied on the command line.
    fn open_path(&mut self, path: &str) -> Result<(), String> {
        let selected = first_account(path)?;
        let path = selected.as_str();
        load_for_tui(path)?;
        // An earlier account's fetch must finish before changing scope. A fetch
        // error must not prevent opening a local account.
        let _ = self.finish_pull();
        let previous = (self.account_git, self.autocommit);
        self.account_git = self.in_repo && git::account_in_tree(self.dir, account_parts(path).0);
        self.autocommit = self.git_enabled() && git::autocommit(self.dir);
        let pulled = if self.fixed_account {
            Ok(String::new())
        } else {
            self.pull_if_due()
        };
        // A failed merge leaves markers the parser refuses: say why.
        let (doc, offer) = match load_for_tui(path) {
            Ok(loaded) => loaded,
            Err(e) => {
                (self.account_git, self.autocommit) = previous;
                return Err(pulled.err().unwrap_or(e));
            }
        };
        self.offer_recalc = offer.is_some();
        self.msg = offer.unwrap_or_else(|| pulled.unwrap_or_else(|e| e));
        self.account = Some((path.to_string(), doc));
        self.fields[0] = self.stem();
        self.sel = None;
        self.editing = None;
        self.focus = 1;
        self.cur = usize::MAX;
        self.rebuild();
        Ok(())
    }

    fn add(&mut self) {
        let amounts = self.amounts(self.rows().last().map_or(0, |e| e.balance));
        let Some((_, doc)) = self.account.as_mut() else {
            self.msg = "account?".into();
            self.focus = 0;
            self.cur = usize::MAX;
            return;
        };
        let desc = self.fields[1].trim().to_string();
        let r = amounts.and_then(|(d, c)| {
            add_entry(&mut doc.rows, today(), d, c, desc.clone()).map(|i| (i, d, c))
        });
        let r = r.and_then(|(i, d, c)| self.save(&entry_what(d, c, &desc)).map(|note| (i, note)));
        match r {
            Ok((i, note)) => {
                self.record_post(i);
                self.msg = note;
                self.fields[1..].iter_mut().for_each(String::clear);
                self.focus = usize::from(self.fixed_account);
                self.cur = usize::MAX;
                self.select = !self.fixed_account;
                self.sel = None;
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    fn start_counterpart(&mut self, transfer: bool) {
        let Some(i) = self.sel else { return };
        let e = &self.rows()[i];
        if e.debit == 0 && e.credit == 0 {
            self.msg = "select an entry with an amount to transfer or reverse".into();
            return;
        }
        let date = e.date.clone();
        let desc = if transfer {
            e.desc.clone()
        } else {
            format!("({})", e.desc)
        };
        let source = self.account.as_ref().unwrap().0.clone();
        self.fields = [
            if transfer {
                String::new()
            } else {
                date.clone()
            },
            desc,
            fmt_col(e.credit),
            fmt_col(e.debit),
            String::new(),
        ];
        self.counterpart = Some(Counterpart {
            source,
            row: i,
            date,
            transfer,
            choosing: transfer,
            origin: None,
            scope: (self.account_git, self.autocommit),
            top: self.top,
        });
        self.sel = None;
        self.select = false;
        self.focus = if transfer { 0 } else { 1 };
        self.cur = usize::MAX;
        self.msg.clear();
        self.pick = (String::new(), 0);
    }

    fn choose_counterpart_key(&mut self, key: Key) {
        match key {
            Key::Esc | Key::Clear => self.cancel_edit(),
            Key::Enter => self.choose_counterpart_account(),
            Key::Char(c) => {
                self.insert_char(c);
                self.msg.clear();
            }
            Key::Backspace => {
                self.erase(true);
                self.msg.clear();
            }
            Key::Delete => self.erase(false),
            Key::Next => {
                self.cycle_pick(true);
            }
            Key::Prev => {
                self.cycle_pick(false);
            }
            Key::Left => self.cur = self.cur().saturating_sub(1),
            Key::Right => self.cur = (self.cur() + 1).min(self.fields[0].chars().count()),
            Key::Home => self.cur = 0,
            Key::End => self.cur = usize::MAX,
            _ => {}
        }
    }

    fn choose_counterpart_account(&mut self) {
        let _ = self.finish_pull();
        let id = self.fields[0].trim();
        let target = match self.completions().get(self.pick()) {
            Some(name) if !self.exact_account() => resolve_account(name, &self.accounts),
            _ => resolve_account(id, &self.accounts),
        };
        let result = target.and_then(|path| {
            let source = &self.counterpart.as_ref().unwrap().source;
            let path = first_account(&path)?;
            if fs::canonicalize(account_parts(&path).0).ok()
                == fs::canonicalize(account_parts(source).0).ok()
                && account_parts(&path).1 == account_parts(source).1
            {
                return Err("choose a different destination account".into());
            }
            let (doc, offer) = load_for_tui(&path)?;
            if offer.is_some() {
                return Err(
                    "destination balances need recalculation; open that account first".into(),
                );
            }
            let from = if doc
                .header
                .first()
                .is_some_and(|h| h.trim().eq_ignore_ascii_case("fecha"))
            {
                "de"
            } else {
                "from"
            };
            let account = if account_parts(source).1.is_some() {
                account_name(source)
            } else {
                Path::new(source)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            self.fields[1].push_str(&format!(" ({from} {account})"));
            // Keep the source available without changing or writing it.
            let origin = self.account.replace((path.clone(), doc));
            let draft = self.counterpart.as_mut().unwrap();
            draft.origin = origin;
            draft.choosing = false;
            self.fields[0] = draft.date.clone();
            self.account_git =
                self.in_repo && git::account_in_tree(self.dir, account_parts(&path).0);
            self.autocommit = self.git_enabled() && git::autocommit(self.dir);
            self.set_focus(if self.fields[2].is_empty() { 3 } else { 2 });
            self.msg.clear();
            self.top = 0;
            self.rebuild();
            Ok(())
        });
        if let Err(e) = result {
            self.msg = e;
        }
    }

    fn submit_counterpart(&mut self) {
        let date = self.fields[0].trim().to_string();
        let desc = self.fields[1].trim().to_string();
        let balance = self
            .rows()
            .iter()
            .take_while(|e| e.date <= date)
            .map(|e| e.debit - e.credit)
            .sum();
        let result = self.amounts(balance).and_then(|(d, c)| {
            let (path, doc) = self.account.as_mut().ok_or("account?")?;
            let previous = doc.rows.clone();
            let i = add_entry(&mut doc.rows, date, d, c, desc.clone())?;
            if let Err(e) = doc.save(path) {
                doc.rows = previous;
                return Err(e);
            }
            // A git failure after the file was saved must not leave a retryable draft
            // that would post the same counterpart a second time.
            let note = self
                .save_git(&entry_what(d, c, &desc))
                .unwrap_or_else(|e| format!("saved locally; {e}"));
            Ok((i, note))
        });
        match result {
            Ok((i, note)) => {
                self.record_post(i);
                let transfer = self.counterpart.as_ref().unwrap().transfer;
                let destination = self.stem();
                self.cancel_edit();
                if !transfer {
                    self.sel = Some(i);
                }
                self.msg = format!(
                    "{} added to {destination}{}",
                    if transfer {
                        "transfer counterpart"
                    } else {
                        "reversal"
                    },
                    if note.is_empty() {
                        String::new()
                    } else {
                        format!("; {note}")
                    }
                );
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    fn start_edit(&mut self, i: usize) {
        let e = &self.rows()[i];
        self.fields = [
            e.date.clone(),
            e.desc.clone(),
            fmt_col(e.debit),
            fmt_col(e.credit),
            String::new(),
        ];
        self.editing = Some(i);
        self.focus = 1;
        self.cur = usize::MAX;
    }

    /// `n` on a row: the fields become a new entry to go right below it, with its date.
    fn start_insert(&mut self, i: usize) {
        self.fields = [
            self.rows()[i].date.clone(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];
        self.editing = Some(i);
        self.insert = true;
        self.focus = 1;
        self.cur = usize::MAX;
    }

    fn cancel_edit(&mut self) {
        if let Some(draft) = self.counterpart.take() {
            if let Some(origin) = draft.origin {
                self.account = Some(origin);
                (self.account_git, self.autocommit) = draft.scope;
            }
            self.sel = Some(draft.row);
            self.top = draft.top;
            self.offer_recalc = false;
            self.msg.clear();
        }
        self.editing = None;
        self.insert = false;
        self.fields = [
            self.stem(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];
        self.focus = usize::from(self.fixed_account);
        self.cur = usize::MAX;
        self.select = false;
        self.rebuild();
    }

    fn record_post(&mut self, i: usize) {
        if let Some((path, doc)) = &self.account {
            if let Some(entry) = doc.rows.get(i) {
                self.posts.push((path.clone(), entry.clone()));
            }
        }
    }

    fn submit_edit(&mut self) {
        if self.counterpart.is_some() {
            self.submit_counterpart();
            return;
        }
        let Some(i) = self.editing else { return };
        let insert = self.insert;
        let date = self.fields[0].trim().to_string();
        let balance = if insert {
            self.rows()[i].balance
        } else {
            let j = edited_position(self.rows(), i, &date);
            self.rows()
                .iter()
                .enumerate()
                .filter(|(k, _)| *k != i)
                .take(j)
                .map(|(_, e)| e.debit - e.credit)
                .sum()
        };
        let amounts = self.amounts(balance);
        let Some((_, doc)) = self.account.as_mut() else {
            return;
        };
        let desc = self.fields[1].trim().to_string();
        let r = amounts.and_then(|(d, c)| {
            if insert {
                insert_entry(&mut doc.rows, i, date, d, c, desc.clone()).map(|_| (i + 1, d, c))
            } else {
                edit_entry(&mut doc.rows, i, date, d, c, desc.clone()).map(|j| (j, d, c))
            }
        });
        let r = r.and_then(|(j, d, c)| {
            let what = if insert {
                format!("{} after row {}", entry_what(d, c, &desc), i + 1)
            } else {
                format!("edit row {}: {desc}", i + 1)
            };
            self.save(&what).map(|note| (j, note))
        });
        match r {
            Ok((j, note)) => {
                let verb = if insert { "added" } else { "updated" };
                if insert {
                    self.record_post(j);
                }
                self.msg = if note.is_empty() {
                    format!("row {} {verb}", j + 1)
                } else {
                    format!("row {} {verb}; {note}", j + 1)
                };
                self.cancel_edit();
                if insert || self.sel.is_some() {
                    self.sel = Some(j);
                }
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    fn delete(&mut self, i: usize) {
        let Some((_, doc)) = self.account.as_mut() else {
            return;
        };
        let r = delete_entry(&mut doc.rows, i)
            .and_then(|e| self.save(&format!("delete row {}: {}", i + 1, e.desc)));
        match r {
            Ok(note) => {
                self.msg = if note.is_empty() {
                    format!("row {} deleted", i + 1)
                } else {
                    format!("row {} deleted; {note}", i + 1)
                };
                let n = self.rows().len();
                self.sel = if n == 0 { None } else { Some(i.min(n - 1)) };
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    fn shift(&mut self, i: usize, up: bool) {
        let Some((_, doc)) = self.account.as_mut() else {
            return;
        };
        let dir = if up { "up" } else { "down" };
        let before = doc.rows[i].date.clone();
        let r = move_entry(&mut doc.rows, i, up).and_then(|j| {
            self.save(&format!("move row {} {dir}", i + 1))
                .map(|note| (j, note))
        });
        match r {
            Ok((j, note)) => {
                let after = &self.rows()[j].date;
                let day = if *after == before {
                    String::new()
                } else {
                    format!(", now {after}")
                };
                self.msg = format!(
                    "row {} moved {dir} to row {}{day}{}",
                    i + 1,
                    j + 1,
                    if note.is_empty() {
                        String::new()
                    } else {
                        format!("; {note}")
                    }
                );
                self.select_row(j);
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    /// Space: toggle the flag on row `i`.
    fn flag(&mut self, i: usize) {
        let Some((_, doc)) = self.account.as_mut() else {
            return;
        };
        doc.rows[i].bold = !doc.rows[i].bold;
        let on = doc.rows[i].bold;
        let verb = if on { "flag" } else { "unflag" };
        self.msg = match self.save(&format!("{verb} row {}", i + 1)) {
            Ok(note) if note.is_empty() => format!("row {} {verb}ged", i + 1),
            Ok(note) => format!("row {} {verb}ged; {note}", i + 1),
            Err(e) => e,
        };
        self.rebuild();
    }

    /// Reload the open account from disk (after a sync); the recalc offer applies.
    fn reload(&mut self) {
        let Some((path, doc)) = self.account.as_mut() else {
            return;
        };
        match load_for_tui(path) {
            Ok((d, offer)) => {
                *doc = d;
                if let Some(o) = offer {
                    self.msg = o;
                    self.offer_recalc = true;
                }
                self.editing = None;
                self.fields = [
                    self.stem(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ];
                if self.fixed_account {
                    self.focus = self.focus.max(1);
                }
                let n = self.rows().len();
                self.sel = self.sel.filter(|_| n > 0).map(|i| i.min(n - 1));
                self.rebuild();
            }
            Err(e) => self.msg = e,
        }
    }

    fn sync(&mut self) {
        if !self.git_enabled() {
            self.msg = "git disabled for this account".into();
            return;
        }
        if let Err(e) = self.finish_pull() {
            self.msg = e;
            return;
        }
        let result = self.sync_job(true);
        self.msg = result.unwrap_or_else(|e| e);
        self.last_pull = Some(Instant::now());
        self.reload();
    }

    /// Leaving the account picker: fetch and commit eligible ledgers; only push
    /// when mdl.autopush is enabled. A fixed-account screen
    /// leaves without syncing. None: nothing was done.
    fn quit_sync(&mut self) -> Option<Result<String, String>> {
        self.exiting = true;
        if self.fixed_account || !self.git_enabled() {
            return None;
        }
        let dir = self.dir;
        if let Err(e) = self.finish_pull() {
            return Some(Err(e));
        }
        let pending = match git::pending(dir) {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        };
        let pushed = if git::has_upstream(dir) {
            git::unpushed(dir) == 0
        } else {
            !git::has_remote(dir)
        };
        if pending.is_empty() && (pushed || !git::autopush(dir)) {
            return None;
        }
        Some(self.sync_job(git::autopush(dir)))
    }

    fn sync_job(&self, push: bool) -> Result<String, String> {
        let dir = self.dir;
        let result = self.animate("Syncing…", move || {
            git::pull(dir).and_then(|(_, n)| {
                crate::ledger::sync_pending(dir, "", push).map(|(_, p)| format!("{n}; {p}"))
            })
        });
        self.record_git(&result, true);
        result
    }

    fn accept_recalc(&mut self, key: &Key) {
        self.offer_recalc = false;
        if let (Key::Enter, Some((_, doc))) = (key, self.account.as_mut()) {
            recalc(&mut doc.rows);
            self.msg = match self.save("recalc") {
                Ok(note) if note.is_empty() => "balances recalculated".into(),
                Ok(note) => format!("balances recalculated; {note}"),
                Err(e) => e,
            };
            self.rebuild();
        } else {
            self.msg = "balances left as is".into();
        }
    }

    /// Ctrl-L: close the account and start over with an empty account field; the
    /// account list is rescanned on the way.
    fn clear(&mut self) {
        if self.fixed_account {
            self.cancel_edit();
            self.select = false;
            self.sel = None;
            self.search = None;
            return;
        }
        self.account = None;
        self.account_git = true;
        self.autocommit = false;
        self.fields = Default::default();
        self.focus = 0;
        self.cur = usize::MAX;
        self.select = false;
        self.sel = None;
        self.editing = None;
        self.search = None;
        self.offer_recalc = false;
        self.accounts.clear();
        scan_accounts(self.dir, &mut self.accounts);
        self.accounts.sort();
        self.rebuild();
    }

    fn start_search(&mut self) {
        if self.rows().is_empty() {
            self.msg = "account?".into();
            return;
        }
        self.search = Some(String::new());
        self.search_start = self.sel;
    }

    /// The nearest match from `from` (inclusive) going up (older) or down, wrapping.
    fn find(&self, from: usize, up: bool) -> Option<usize> {
        let n = self.rows().len();
        let q = self.search.as_deref().unwrap_or("");
        if n == 0 || q.is_empty() {
            return None;
        }
        (0..n)
            .map(|k| {
                if up {
                    (from + n - k) % n
                } else {
                    (from + k) % n
                }
            })
            .find(|&i| entry_matches(&self.rows()[i], q))
    }

    /// A key while the search prompt is open; false means it is not a search key: the
    /// prompt closes and the key is handled as usual.
    fn search_key(&mut self, key: &Key) -> bool {
        let n = self.rows().len();
        let (from, up) = match key {
            Key::Char(c) => {
                self.search.as_mut().unwrap().push(*c);
                (self.search_start.unwrap_or(n - 1), true)
            }
            Key::Backspace => {
                if self.search.as_mut().unwrap().pop().is_none() {
                    self.search = None;
                    return true;
                }
                (self.search_start.unwrap_or(n - 1), true)
            }
            Key::Enter | Key::Prev => (self.sel.map_or(n - 1, |i| (i + n - 1) % n), true),
            Key::Next => (self.sel.map_or(0, |i| (i + 1) % n), false),
            Key::Esc => {
                self.search = None;
                return true;
            }
            _ => {
                self.search = None;
                return false;
            }
        };
        match self.find(from, up) {
            Some(i) => {
                if if up { i > from } else { i < from } {
                    self.msg = "wrapped".into();
                }
                self.select_row(i);
            }
            None if self.search.as_deref() == Some("") => self.sel = self.search_start,
            None => self.msg = "no match".into(),
        }
        true
    }

    // ---- keys --------------------------------------------------------------

    fn history_key(&mut self, key: &Key) {
        let page = self.history_page();
        let max_scroll = self.posts.len().saturating_sub(page);
        let scroll = self.history_scroll.unwrap_or(0).min(max_scroll);
        self.history_scroll = match key {
            Key::Esc | Key::History => None,
            Key::Next | Key::Wheel(1) => Some((scroll + 1).min(max_scroll)),
            Key::Prev | Key::Wheel(-1) => Some(scroll.saturating_sub(1)),
            Key::PageDown => Some(scroll.saturating_add(page).min(max_scroll)),
            Key::PageUp => Some(scroll.saturating_sub(page)),
            _ => Some(scroll),
        };
    }

    /// One key; false means quit.
    /// Keep the active tab visible even with many ledgers or long titles.
    fn visible_tabs(&self) -> Vec<(usize, String)> {
        let active = self
            .account
            .as_ref()
            .and_then(|(p, _)| self.tabs.iter().position(|(id, _)| id == p))
            .unwrap_or(0);
        let room = self.cols.max(8);
        let labels: Vec<String> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, (_, title))| {
                let title = clipped(title, room.saturating_sub(2));
                if i == active {
                    format!("[{title}]")
                } else {
                    format!(" {title} ")
                }
            })
            .collect();
        let mut start = 0;
        while start < active
            && labels[start..=active]
                .iter()
                .map(|s| s.chars().count() + 1)
                .sum::<usize>()
                > room + 1
        {
            start += 1;
        }
        let mut used = 0;
        labels
            .into_iter()
            .enumerate()
            .skip(start)
            .take_while(|(_, label)| {
                used += label.chars().count() + 1;
                used <= room + 1
            })
            .collect()
    }

    fn switch_tab(&mut self, index: usize) {
        if self.edit_form()
            || self.counterpart.is_some()
            || self.drag.is_some()
            || self.search.is_some()
            || self.offer_recalc
            || self.fields[1..].iter().any(|f| !f.is_empty())
        {
            self.msg = "finish or cancel the current entry before switching tabs".into();
            return;
        }
        let Some((target, _)) = self.tabs.get(index).cloned() else {
            return;
        };
        if let Some((path, _)) = &self.account {
            self.tab_views.retain(|(p, _, _)| p != path);
            self.tab_views.push((path.clone(), self.sel, self.top));
        }
        match self.open_path(&target) {
            Ok(()) => {
                self.fields = [
                    self.stem(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ];
                if let Some((_, sel, top)) = self.tab_views.iter().find(|(p, _, _)| p == &target) {
                    self.sel = sel.filter(|i| *i < self.rows().len());
                    self.top = *top;
                    self.clamp_top();
                }
            }
            Err(e) => self.msg = e,
        }
    }

    fn handle(&mut self, key: Key) -> bool {
        if key == Key::Idle {
            return true;
        }
        if let Some(column) = self.marked {
            match key {
                Key::Esc | Key::Mark => self.marked = None,
                Key::Left | Key::Prev => self.marked = Some(column.saturating_sub(1)),
                Key::Right | Key::Next => self.marked = Some((column + 1).min(4)),
                Key::Copy => self.clipboard = Some(self.copy_text(column)),
                _ => {}
            }
            return true;
        }
        if self.help {
            if matches!(key, Key::Char('?') | Key::Esc | Key::Enter) {
                self.help = false;
            }
            return true;
        }
        // Keep question marks available inside descriptions and search text.
        if key == Key::Char('?')
            && self.drag.is_none()
            && self.search.is_none()
            && !self.edit_form()
            && (self.history_scroll.is_some()
                || self.sel.is_some()
                || self.fields[self.focus].is_empty())
        {
            self.help = true;
            return true;
        }
        if (key == Key::Mark || (key == Key::Char('v') && self.sel.is_some() && !self.edit_form()))
            && self.history_scroll.is_none()
            && self.search.is_none()
            && !self.offer_recalc
            && !self.counterpart.as_ref().is_some_and(|d| d.choosing)
        {
            if self.drag.is_some() {
                self.cancel_drag();
            }
            self.marked = Some(if self.sel.is_some() && !self.edit_form() {
                1
            } else {
                self.focus
            });
            return true;
        }
        if key == Key::Copy {
            return true;
        }
        if let Key::Paste(text) = &key {
            // Pasted text is data, never a sequence of navigation or save commands.
            if (self.sel.is_none() || self.edit_form())
                && self.history_scroll.is_none()
                && self.search.is_none()
                && !self.offer_recalc
            {
                if self.select {
                    self.fields[self.focus].clear();
                    self.cur = usize::MAX;
                }
                self.select = false;
                if self.focus == 0 {
                    self.pick = (String::new(), 0);
                }
                for c in text.chars() {
                    let c = if c.is_whitespace() { ' ' } else { c };
                    if c.is_control() {
                        continue;
                    }
                    if self.focus >= 2 {
                        self.type_amount(c);
                    } else {
                        self.insert_char(c);
                    }
                }
            }
            return true;
        }
        if self.history_scroll.is_some() {
            self.history_key(&key);
            return true;
        }
        if matches!(key, Key::TabLeft | Key::TabRight) {
            if !self.tabs.is_empty() {
                let current = self
                    .account
                    .as_ref()
                    .and_then(|(p, _)| self.tabs.iter().position(|(id, _)| id == p))
                    .unwrap_or(0);
                let delta = if key == Key::TabRight {
                    1
                } else {
                    self.tabs.len() - 1
                };
                self.switch_tab((current + delta) % self.tabs.len());
            }
            return true;
        }
        if let Key::Click(x, 1) = key {
            if !self.tabs.is_empty() {
                let mut end = 0;
                for (index, label) in self.visible_tabs() {
                    end += label.chars().count() + 1;
                    if x <= end {
                        self.switch_tab(index);
                        break;
                    }
                }
                return true;
            }
        }
        if key == Key::History {
            self.history_scroll = Some(0);
            return true;
        }
        if self.counterpart.as_ref().is_some_and(|d| d.choosing) {
            self.choose_counterpart_key(key);
            return true;
        }
        if self.counterpart.is_some() {
            match key {
                Key::Clear => {
                    self.cancel_edit();
                    return true;
                }
                Key::Sync => {
                    self.msg = "save or cancel the counterpart before syncing".into();
                    return true;
                }
                Key::Click(_, y) if y != self.field_row() => return true,
                _ => {}
            }
        }
        if self.offer_recalc {
            self.accept_recalc(&key);
            return true;
        }
        if self.search.is_some() && self.search_key(&key) {
            return true;
        }
        if !matches!(key, Key::Char(_) | Key::Backspace) {
            self.select = false;
        }
        if let Some((from, _)) = &self.drag {
            let moved = self.sel != Some(*from);
            match key {
                Key::Drag(..) | Key::Release(..) => {}
                Key::Esc if moved => {
                    self.cancel_drag();
                    return true;
                }
                _ => self.end_drag(),
            }
        }
        let n = self.rows().len();
        let account_before = self.fields[0].clone();
        match key {
            Key::Esc => {
                if self.edit_form() {
                    self.cancel_edit();
                } else if self.sel.is_some() {
                    self.sel = None;
                } else {
                    return false;
                }
            }
            Key::Char(' ') if self.sel.is_some() && !self.edit_form() => {
                self.flag(self.sel.unwrap())
            }
            Key::Char('n') if self.sel.is_some() && !self.edit_form() => {
                self.start_insert(self.sel.unwrap())
            }
            Key::Char('t') if self.sel.is_some() && !self.edit_form() => {
                self.start_counterpart(true)
            }
            Key::Char('r') if self.sel.is_some() && !self.edit_form() => {
                self.start_counterpart(false)
            }
            Key::Char('/')
                if !self.edit_form()
                    && (self.sel.is_some()
                        || (self.focus >= 2 && self.fields[self.focus].is_empty())
                        || (self.focus == 1 && self.fields[1].is_empty())) =>
            {
                self.start_search()
            }
            Key::Char(c) => {
                if !self.edit_form() {
                    self.sel = None;
                }
                if self.select {
                    self.fields[self.focus].clear();
                    self.cur = usize::MAX;
                }
                self.select = false;
                if self.focus >= 2 {
                    self.type_amount(c);
                } else {
                    self.insert_char(c);
                }
            }
            Key::Backspace => {
                if !self.edit_form() && self.sel.is_some() {
                    self.sel = None;
                } else {
                    if self.select {
                        self.fields[self.focus].clear();
                        self.cur = usize::MAX;
                        self.select = false;
                    } else {
                        self.erase(true);
                    }
                }
            }
            Key::Sync => self.sync(),
            Key::Clear => self.clear(),
            Key::Prev => {
                if self.edit_form() {
                    self.set_focus(self.focus.saturating_sub(1));
                } else if let Some(i) = self.sel {
                    self.select_row(i.saturating_sub(1));
                } else if self.focus == 0 && self.account.is_none() && self.cycle_pick(false) {
                } else if self.focus > usize::from(self.fixed_account) {
                    self.set_focus(self.focus - 1);
                } else if n > 0 {
                    self.select_row(n - 1);
                }
            }
            Key::Next => {
                if self.edit_form() {
                    self.set_focus((self.focus + 1).min(3));
                } else if let Some(i) = self.sel {
                    if i + 1 < n {
                        self.select_row(i + 1);
                    } else {
                        self.sel = None;
                    }
                } else if self.cycle_pick(true) {
                } else {
                    self.set_focus((self.focus + 1).min(3));
                }
            }
            Key::PageUp => self.top = self.top.saturating_sub(self.view),
            Key::PageDown => {
                self.top += self.view;
                self.clamp_top();
            }
            Key::Wheel(d) => {
                self.top = (self.top as i64 + 3 * d as i64).max(0) as usize;
                self.clamp_top();
            }
            Key::Delete => {
                if let (Some(i), None) = (self.sel, self.editing) {
                    self.delete(i);
                } else {
                    self.erase(false);
                }
            }
            Key::Left | Key::Right | Key::Home | Key::End => {
                if self.sel.is_none() || self.edit_form() {
                    let n = self.fields[self.focus].chars().count();
                    self.cur = if self.date_field() {
                        let cur = self.cur().min(9);
                        match key {
                            Key::Left => match cur {
                                5 | 8 => cur - 2,
                                _ => cur.saturating_sub(1),
                            },
                            Key::Right => match cur {
                                3 | 6 => cur + 2,
                                _ => (cur + 1).min(9),
                            },
                            Key::Home => 0,
                            _ => 9,
                        }
                    } else {
                        match key {
                            Key::Left => self.cur().saturating_sub(1),
                            Key::Right => (self.cur() + 1).min(n),
                            Key::Home => 0,
                            _ => usize::MAX,
                        }
                    };
                }
            }
            Key::MoveUp | Key::MoveDown => {
                if let (Some(i), None) = (self.sel, self.editing) {
                    self.shift(i, key == Key::MoveUp);
                }
            }
            Key::Click(x, y) => {
                if y == self.field_row() {
                    // the fields, on the table's column grid
                    for i in 0..5 {
                        let start = cell_start(&self.w, i);
                        if x > start && x <= start + self.w[i] {
                            self.set_focus(i);
                        }
                    }
                    if !self.edit_form() {
                        self.sel = None;
                    }
                } else if let Some(i) = self.entry_at(y) {
                    if self.edit_form() {
                        self.cancel_edit();
                    }
                    self.select_row(i);
                    self.drag = Some((i, self.rows()[i].date.clone()));
                }
            }
            Key::Drag(_, y) => {
                if self.drag.is_some() {
                    if let Some(target) = self.entry_at(y) {
                        self.drag_to(target);
                    }
                }
            }
            Key::Release(..) => self.end_drag(),
            Key::Enter => match (self.editing, self.sel) {
                (None, Some(i)) => self.start_edit(i),
                _ => self.enter(),
            },
            Key::Idle
            | Key::History
            | Key::TabLeft
            | Key::TabRight
            | Key::Mark
            | Key::Copy
            | Key::Paste(_) => {}
        }
        if self.fields[0] != account_before {
            self.pick = (String::new(), 0); // new text: the first match is highlighted
        }
        true
    }
}

pub fn tui(file: Option<&str>) -> Result<(), String> {
    // Report invalid accounts before changing the terminal or starting a fetch.
    if let Some(path) = file {
        load_for_tui(&first_account(path)?)?;
    }
    let raw = Raw::enter().ok_or("not a terminal")?;
    let mut stdin = io::stdin().lock();
    let mut t = Tui::new();
    t.fixed_account = file.is_some();
    if file.is_none() {
        t.start_pull();
    }
    let mut paste = None;
    let mut size_checked = Instant::now();
    print!("\x1b[2J\x1b[3J");
    if let Some(path) = file {
        t.open_path(path)?;
    }
    loop {
        print!("{}", t.draw());
        io::stdout().flush().ok();
        // wait for a key; while waiting, a finished background pull gets its note shown
        let key = loop {
            match read_input(&mut stdin, &mut paste) {
                Key::Idle if t.pull_done() => {
                    t.msg = t.finish_pull().unwrap_or_else(|e| e);
                    break None;
                }
                Key::Idle => {
                    if size_checked.elapsed() >= Duration::from_millis(500) {
                        let (h, cols) = term_size();
                        size_checked = Instant::now();
                        if (h, cols) != (t.h, t.cols) {
                            t.resize(h, cols);
                            break None;
                        }
                    }
                    if t.pull_job.is_some() {
                        t.paint();
                    }
                }
                k => break Some(k),
            }
        };
        if let Some(k) = key {
            t.msg.clear();
            if !t.handle(k) {
                break;
            }
            if let Some(text) = t.clipboard.take() {
                print!("{}", clipboard_sequence(&text));
                io::stdout().flush().ok();
            }
        }
    }
    // Restore the terminal immediately; any remaining git work uses inline progress.
    drop(raw);
    let note = t.quit_sync();
    match note {
        None => Ok(()),
        Some(Err(e)) => Err(e),
        Some(Ok(n)) => {
            if io::stderr().is_terminal() {
                let color = if n.contains("push failed") {
                    "33"
                } else {
                    "2;37"
                };
                eprintln!("\x1b[{color}m{n}\x1b[0m");
            } else {
                eprintln!("{n}");
            }
            if n.contains("push failed") {
                return Err("the remote may have moved on; run `mdl fetch` and push again".into());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{cash_head, lint};
    use crate::render::{render, render_cols, wrap_words};

    fn without_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.next() == Some('[') {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn clipboard_encoding_and_copy_are_explicit() {
        assert_eq!(clipboard_sequence("f"), "\x1b]52;c;Zg==\x07");
        assert_eq!(clipboard_sequence("fo"), "\x1b]52;c;Zm8=\x07");
        assert_eq!(clipboard_sequence("foo"), "\x1b]52;c;Zm9v\x07");
        assert_eq!(clipboard_sequence("café"), "\x1b]52;c;Y2Fmw6k=\x07");
        let mut t = Tui::new();
        t.focus = 1;
        t.fields[1] = "café | payment".into();
        t.fields[2] = "123.45".into();
        let fields = t.fields.clone();
        t.handle(Key::Mark);
        assert!(t.clipboard.is_none());
        assert!(t.draw().contains("Description marked"));
        assert!(t.draw().contains("\x1b[?1000l"));
        t.handle(Key::Copy);
        assert_eq!(t.clipboard.take().as_deref(), Some("café | payment"));
        t.handle(Key::Right);
        assert!(t.clipboard.is_none());
        t.handle(Key::Copy);
        assert_eq!(t.clipboard.take().as_deref(), Some("123.45"));
        t.handle(Key::Delete);
        assert_eq!(t.fields, fields);
        t.handle(Key::Esc);
        assert!(t.marked.is_none());
        assert!(t.draw().contains("\x1b[?1000h"));
    }

    #[test]
    fn marking_statement_cells_keeps_the_ledger_unchanged() {
        let mut t = Tui::new();
        t.account = Some(("cash.md".into(), load("cash.md").unwrap()));
        t.sel = Some(1);
        let row = t.rows()[1].clone();
        t.handle(Key::Char('v'));
        assert_eq!(t.marked, Some(1));
        assert!(t.clipboard.is_none());
        assert_eq!(t.copy_text(1), row.desc);
        t.handle(Key::Right);
        t.handle(Key::Copy);
        assert_eq!(t.clipboard.take(), Some(fmt_col(row.debit)));
        t.handle(Key::Delete);
        assert_eq!(t.rows()[1].desc, row.desc);
        t.handle(Key::Esc);
        t.start_edit(1);
        t.cur = 0;
        t.handle(Key::Paste("pasted ".into()));
        assert_eq!(t.fields[1], format!("pasted {}", row.desc));
        t.handle(Key::Mark);
        assert_eq!(t.copy_text(1), t.fields[1]);
        assert_eq!(t.rows()[1].desc, row.desc);
    }

    #[test]
    fn bracketed_paste_survives_timeouts_and_does_not_execute_commands() {
        let mut paste = None;
        assert_eq!(read_input(&mut &b"\x1b[200~caf"[..], &mut paste), Key::Idle);
        let key = read_input(&mut &b"\xc3\xa9\n\x1b[201~"[..], &mut paste);
        assert_eq!(key, Key::Paste("café\n".into()));
        assert!(paste.is_none());
        let mut t = Tui::new();
        t.focus = 1;
        t.handle(key);
        assert_eq!(t.fields[1], "café ");
        assert_eq!(t.focus, 1);
        assert!(t.rows().is_empty());
        t.focus = 2;
        t.fields[2] = "10.00".into();
        t.select = true;
        t.handle(Key::Paste("123.45".into()));
        assert_eq!(t.fields[2], "123.45");
        assert_eq!(read_key(&mut &b"\x19"[..]), Key::Copy);
        assert_eq!(read_key(&mut &b"\x1b[99;9u"[..]), Key::Copy);
    }

    #[test]
    fn help_is_modal_and_tab_shortcuts_are_not_on_the_regular_screen() {
        let mut t = Tui::new();
        t.in_repo = false;
        t.resize(24, 100);
        t.tabs = vec![
            ("usd.md:checking".into(), "Checking".into()),
            ("usd.md:savings".into(), "Savings".into()),
        ];
        let normal = t.draw();
        assert!(!normal.contains("Ctrl-P"));
        let fields = t.fields.clone();
        t.handle(Key::Char('?'));
        assert!(t.draw().contains("Ctrl-P / Ctrl-N"));
        t.handle(Key::Char('x'));
        assert_eq!(t.fields, fields);
        t.handle(Key::Esc);
        assert_eq!(t.draw(), normal);
        t.focus = 1;
        t.fields[1] = "Question".into();
        t.handle(Key::Char('?'));
        assert!(!t.help);
        assert_eq!(t.fields[1], "Question?");
    }

    #[test]
    fn named_tabs_switch_preserve_selection_and_transfer_within_document() {
        let dir = std::env::temp_dir().join(format!("mdl-tabs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("usd.md");
        let path = file.to_str().unwrap();
        let sample = cash_head(5);
        fs::write(
            &file,
            format!(
                "# USD\n{}\n{}",
                sample.replace("# Cash", "## Checking"),
                sample.replace("# Cash", "## Savings")
            ),
        )
        .unwrap();
        let checking = format!("{path}:checking");
        let savings = format!("{path}:savings");
        let mut t = Tui::new();
        t.fixed_account = true;
        t.in_repo = false;
        t.accounts = vec![path.into(), checking.clone(), savings.clone()];
        t.open_path(path).unwrap();
        t.resize(24, 100);
        assert_eq!(t.account.as_ref().unwrap().0, checking);
        assert!(without_ansi(&t.draw()).contains("[Checking]  Savings"));
        assert_eq!(t.draw().matches("\r\n").count(), 23);
        assert_eq!(t.field_row(), 22);
        t.sel = Some(1);
        t.handle(Key::TabRight);
        assert_eq!(t.account.as_ref().unwrap().0, savings);
        t.handle(Key::TabLeft);
        assert_eq!(t.sel, Some(1));
        t.fields[1] = "Unfinished entry".into();
        t.handle(Key::TabRight);
        assert_eq!(t.account.as_ref().unwrap().0, checking);
        assert!(t.msg.contains("finish or cancel"));
        t.fields[1].clear();
        t.handle(Key::Click(16, 1));
        assert_eq!(t.account.as_ref().unwrap().0, savings);
        t.handle(Key::TabLeft);
        t.handle(Key::Char('t'));
        t.fields[0] = account_name(&savings);
        t.choose_counterpart_account();
        assert_eq!(t.account.as_ref().unwrap().0, savings, "{}", t.msg);
        t.submit_counterpart();
        assert!(t.counterpart.is_none(), "{}", t.msg);
        assert_eq!(t.account.as_ref().unwrap().0, checking);
        assert_eq!(load(&savings).unwrap().rows.len(), 6);
        assert_eq!(load(&checking).unwrap().rows.len(), 5);
        // The cached source can save again without restoring the old Savings table.
        t.flag(1);
        assert!(load(&checking).unwrap().rows[1].bold);
        assert_eq!(load(&savings).unwrap().rows.len(), 6);
        t.handle(Key::TabRight);
        assert_eq!(t.rows().len(), 6);
        t.handle(Key::Sync);
        assert_eq!(t.account.as_ref().unwrap().0, savings);
        t.resize(12, 30);
        assert!(without_ansi(&t.draw()).contains("[Savings]"));
        t.handle(Key::TabLeft);
        assert!(without_ansi(&t.draw()).contains("[Checking]"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transfer_counterparts_keep_the_source_and_convert_the_amount() {
        for (fixed, spanish) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = std::env::temp_dir().join(format!(
                "mdl-transfer-{fixed}-{spanish}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let source = dir.join("source.md").to_str().unwrap().to_string();
            let destination = dir.join("destination.md").to_str().unwrap().to_string();
            let original = cash_head(5);
            fs::write(&source, &original).unwrap();
            let destination_original = if spanish {
                original
                    .replace("Date", "fEcHa")
                    .replace("Description", "Descripción")
                    .replace("Debit", "Debe")
                    .replace("Credit", "Haber")
                    .replace("Balance", "Saldo")
            } else {
                original.clone()
            };
            let suffix = if spanish { "de source" } else { "from source" };
            let sale_desc = format!("Counter sale ({suffix})");
            let coffee_desc = format!("Coffee ({suffix})");
            fs::write(&destination, &destination_original).unwrap();
            let mut t = Tui::new();
            t.in_repo = false;
            t.fixed_account = fixed;
            t.accounts = vec![source.clone(), destination.clone()];
            t.open_path(&source).unwrap();
            t.sel = Some(1); // debit 150.00
            t.handle(Key::Char('t'));
            assert_eq!(
                (
                    t.focus,
                    t.fields[1].as_str(),
                    t.fields[2].as_str(),
                    t.fields[3].as_str()
                ),
                (0, "Counter sale", "", "150.00")
            );
            assert!(without_ansi(&t.draw()).contains("Transfer counterpart from"));
            assert_eq!(
                fs::read_to_string(&destination).unwrap(),
                destination_original
            );
            for c in "dest".chars() {
                t.handle(Key::Char(c));
            }
            assert_eq!(t.completions().len(), 1);
            t.handle(Key::Next); // autocomplete works even for a fixed-account session
            t.handle(Key::Enter);
            assert_eq!(t.account.as_ref().unwrap().0, destination);
            assert_eq!(t.fields[1], sale_desc);
            assert_eq!(
                (t.focus, t.select, t.fields[0].as_str()),
                (3, true, "2026-09-02")
            );
            for c in "150*40.50".chars() {
                t.handle(Key::Char(c));
            }
            t.handle(Key::Enter);
            assert!(t.counterpart.is_none());
            assert_eq!(
                (t.account.as_ref().unwrap().0.as_str(), t.sel),
                (source.as_str(), Some(1))
            );
            assert_eq!(fs::read_to_string(&source).unwrap(), original);
            let saved = load(&destination).unwrap();
            assert_eq!(saved.rows.len(), 6);
            let e = &saved.rows[2];
            assert_eq!(
                (
                    e.date.as_str(),
                    e.desc.as_str(),
                    e.debit,
                    e.credit,
                    e.balance
                ),
                ("2026-09-02", sale_desc.as_str(), 0, 607500, -592500)
            );
            assert_eq!(t.posts.len(), 1);
            assert_eq!(
                (t.posts[0].0.as_str(), t.posts[0].1.credit),
                (destination.as_str(), 607500)
            );
            assert!(without_ansi(&t.history_view()).contains("Account"));
            // Cancellation at either stage writes nothing and returns to the source row.
            let destination_before = fs::read_to_string(&destination).unwrap();
            t.handle(Key::Char('t'));
            t.handle(Key::Esc);
            assert_eq!(t.sel, Some(1));
            t.handle(Key::Char('t'));
            for c in "destination".chars() {
                t.handle(Key::Char(c));
            }
            t.handle(Key::Enter);
            t.handle(Key::Esc);
            assert_eq!(
                (t.account.as_ref().unwrap().0.as_str(), t.sel),
                (source.as_str(), Some(1))
            );
            assert_eq!(fs::read_to_string(&source).unwrap(), original);
            assert_eq!(
                fs::read_to_string(&destination).unwrap(),
                destination_before
            );
            // A credit creates a debit counterpart, with the suggested amount intact.
            t.sel = Some(2);
            t.handle(Key::Char('t'));
            for c in "destination".chars() {
                t.handle(Key::Char(c));
            }
            t.handle(Key::Enter);
            assert_eq!(
                (t.focus, t.fields[2].as_str(), t.fields[3].as_str()),
                (2, "12.00", "")
            );
            t.handle(Key::Enter);
            let saved = load(&destination).unwrap();
            assert_eq!(
                (
                    saved.rows[4].desc.as_str(),
                    saved.rows[4].debit,
                    saved.rows[4].credit
                ),
                (coffee_desc.as_str(), 1200, 0)
            );
            assert_eq!(fs::read_to_string(&source).unwrap(), original);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn reversal_is_an_editable_new_entry_and_transfer_rejects_invalid_destinations() {
        let dir = std::env::temp_dir().join(format!("mdl-reversal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.md").to_str().unwrap().to_string();
        let original = cash_head(5);
        fs::write(&source, &original).unwrap();
        let mut t = Tui::new();
        t.in_repo = false;
        t.accounts = vec![source.clone()];
        t.open_path(&source).unwrap();
        t.sel = Some(2); // credit 12.00
        t.handle(Key::Char('r'));
        assert_eq!(
            (
                t.focus,
                t.fields[0].as_str(),
                t.fields[1].as_str(),
                t.fields[2].as_str(),
                t.fields[3].as_str()
            ),
            (1, "2026-09-03", "(Coffee)", "12.00", "")
        );
        t.handle(Key::Esc);
        assert_eq!(fs::read_to_string(&source).unwrap(), original);
        t.handle(Key::Char('r'));
        t.handle(Key::Enter); // description -> populated debit
        t.fields[2] = "1/0".into();
        t.handle(Key::Enter);
        assert!(t.counterpart.is_some());
        assert_eq!(fs::read_to_string(&source).unwrap(), original);
        t.fields[2] = "12.00".into();
        t.handle(Key::Enter); // save
        let saved = load(&source).unwrap();
        assert_eq!((saved.rows.len(), t.sel, t.posts.len()), (6, Some(3), 1));
        assert_eq!(
            (saved.rows[2].desc.as_str(), saved.rows[2].credit),
            ("Coffee", 1200)
        );
        assert_eq!(
            (
                saved.rows[3].desc.as_str(),
                saved.rows[3].debit,
                saved.rows[3].balance
            ),
            ("(Coffee)", 1200, 15000)
        );
        let before = fs::read_to_string(&source).unwrap();
        t.handle(Key::Char('t'));
        for c in source.chars() {
            t.handle(Key::Char(c));
        }
        t.handle(Key::Enter);
        assert_eq!(t.msg, "choose a different destination account");
        assert!(t.counterpart.as_ref().unwrap().choosing);
        t.fields[0] = dir.join("missing.md").to_str().unwrap().to_string();
        t.handle(Key::Enter);
        assert!(t.counterpart.as_ref().unwrap().choosing);
        t.handle(Key::Esc);
        assert_eq!(fs::read_to_string(&source).unwrap(), before);
        // Non-transaction notes cannot produce a counterpart.
        t.account.as_mut().unwrap().1.rows[0].debit = 0;
        t.account.as_mut().unwrap().1.rows[0].credit = 0;
        t.sel = Some(0);
        for key in ['t', 'r'] {
            t.handle(Key::Char(key));
            assert!(t.counterpart.is_none());
            assert!(t.msg.contains("entry with an amount"));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn date_digits_stay_in_fixed_positions() {
        let mut t = Tui::new();
        t.editing = Some(0);
        t.fields[0] = "2026-10-05".into();
        t.set_focus(0);
        for expected in [1, 2, 3, 5, 6, 8, 9, 9] {
            t.handle(Key::Right);
            assert_eq!(t.cur(), expected);
            let frame = without_ansi(&t.draw());
            let field = frame.split("\r\n").nth(t.field_row() - 1).unwrap();
            assert!(field.starts_with("│ 2026-10-05"));
        }
        t.handle(Key::Home);
        for c in "2027-12-31".chars() {
            t.handle(Key::Char(c));
        }
        assert_eq!(t.fields[0], "2027-12-31");
        t.handle(Key::Left);
        t.handle(Key::Left);
        assert_eq!(t.cur(), 6);
        t.handle(Key::Delete);
        assert_eq!(t.fields[0], "2027-1 -31");
        t.handle(Key::Char('0'));
        t.handle(Key::Backspace);
        assert_eq!((t.fields[0].as_str(), t.cur()), ("2027-1 -31", 6));
        t.handle(Key::Char('1'));
        t.handle(Key::Char('x'));
        assert_eq!(t.fields[0], "2027-11-31");
        t.handle(Key::End);
        assert_eq!(t.cur(), 9);
    }

    #[test]
    fn command_line_account_stays_fixed() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-fixed-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.md");
        let path = file.to_str().unwrap();
        fs::write(&file, cash_head(3)).unwrap();
        let mut t = Tui::new();
        t.in_repo = false;
        t.fixed_account = true;
        t.resize(24, 80);
        t.open_path(path).unwrap();
        assert_eq!(t.fields[0], "sample");
        assert!(t.completions().is_empty());
        let frame = without_ansi(&t.draw());
        let field = frame.split("\r\n").nth(t.field_row() - 1).unwrap();
        assert!(field.starts_with("│ sample"));
        t.handle(Key::Click(cell_start(&t.w, 0) + 1, t.field_row()));
        assert_eq!(t.focus, 1);
        t.handle(Key::Char('x'));
        assert_eq!(t.fields[0], "sample");
        assert_eq!(t.fields[1], "x");
        t.handle(Key::Prev); // Up from description selects the last entry
        assert_eq!(t.sel, Some(2));
        t.handle(Key::Enter);
        t.handle(Key::Prev); // the date remains editable
        assert_eq!(t.focus, 0);
        assert_ne!(t.fields[0], "sample");
        t.handle(Key::Esc);
        assert_eq!((t.focus, t.fields[0].as_str()), (1, "sample"));
        t.handle(Key::Esc); // leave the row selection
        t.handle(Key::Char('n'));
        t.handle(Key::Enter);
        t.handle(Key::Char('1'));
        t.handle(Key::Enter); // save a new entry to the original path
        assert_eq!(load(path).unwrap().rows.len(), 4);
        assert_eq!((t.focus, t.fields[0].as_str()), (1, "sample"));
        t.handle(Key::Char('x'));
        t.handle(Key::Clear);
        assert_eq!(t.account.as_ref().unwrap().0, path);
        assert_eq!(
            (t.focus, t.fields[0].as_str(), t.fields[1].as_str()),
            (1, "sample", "")
        );
        assert!(!t.git_enabled());
        t.start_edit(0);
        t.set_focus(0);
        t.reload();
        assert_eq!((t.focus, t.fields[0].as_str()), (1, "sample"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn git_scope_follows_the_account() {
        let base = std::env::temp_dir().join(format!("mdl-tui-scope-{}", std::process::id()));
        let tree = base.join("repo");
        let work = tree.join("accounts");
        fs::create_dir_all(&work).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let output = process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&tree, &["init", "--quiet"]);
        git(&tree, &["config", "mdl.autocommit", "true"]);
        let inside = work.join("inside.md");
        let sibling = tree.join("sibling.md");
        let outside = base.join("outside.md");
        let nested = work.join("nested");
        fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init", "--quiet"]);
        let nested_file = nested.join("nested.md");
        for file in [&inside, &sibling, &outside, &nested_file] {
            fs::write(file, cash_head(3)).unwrap();
        }
        let mut t = Tui::new();
        t.dir = Box::leak(work.into_boxed_path());
        t.in_repo = true;
        t.last_pull = Some(Instant::now()); // no network needed for this test
        t.open_path(inside.to_str().unwrap()).unwrap();
        assert!(t.git_enabled());
        assert!(t.autocommit);
        for file in [&outside, &sibling, &nested_file] {
            t.open_path(file.to_str().unwrap()).unwrap();
            assert!(!t.git_enabled());
            assert!(!t.autocommit);
            t.sel = Some(1);
            t.handle(Key::MoveDown);
            assert_eq!(t.sel, Some(2));
            assert_eq!(
                load(file.to_str().unwrap()).unwrap().rows[2].desc,
                t.rows()[2].desc
            );
            assert!(t.git_indicator().0.is_empty());
            assert!(t.pull_job.is_none());
            assert!(t.quit_sync().is_none());
            t.sync();
            assert_eq!(t.msg, "git disabled for this account");
        }
        #[cfg(unix)]
        {
            let link = t.dir.join("linked.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            t.open_path(link.to_str().unwrap()).unwrap();
            assert!(!t.git_enabled());
        }
        t.open_path(inside.to_str().unwrap()).unwrap();
        assert!(t.git_enabled());
        assert!(t.autocommit);
        // A working directory without Git also leaves the file local.
        t.dir = Box::leak(base.clone().into_boxed_path());
        t.in_repo = false;
        t.open_path(outside.to_str().unwrap()).unwrap();
        assert!(!t.git_enabled());
        assert_eq!(t.save("local save").unwrap(), "");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn opens_an_explicit_account_path() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-open-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("outside.md");
        let path = file.to_str().unwrap();
        let mut doc = load("cash.md").unwrap();
        doc.rows[0].balance += 1;
        fs::write(&file, render(&doc.header, &doc.rows)).unwrap();
        let mut t = Tui::new();
        t.in_repo = false;
        t.accounts.clear(); // explicit paths need not be in the scanned account tree
        t.open_path(path).unwrap();
        assert_eq!(t.account.as_ref().unwrap().0, path);
        assert_eq!(t.fields[0], path.trim_end_matches(".md"));
        assert_eq!(t.focus, 1);
        assert_eq!(t.cur(), 0);
        assert_eq!(t.rows().len(), doc.rows.len());
        assert_eq!(t.rows()[0].balance, doc.rows[0].balance);
        assert!(t.offer_recalc);
        assert!(t.msg.contains("Enter: recalc and save"));
        assert!(!t.lines.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entry_panel_layout_and_mouse_focus() {
        let mut t = Tui::new();
        t.in_repo = false;
        t.account_w = 10;
        for (h, cols) in [(24, 80), (32, 120), (10, 80), (4, 80)] {
            t.resize(h, cols);
            let frame = t.draw();
            let plain = without_ansi(&frame);
            let lines: Vec<_> = plain.split("\r\n").collect();
            assert_eq!(lines.len(), h);
            assert!(lines.iter().all(|l| l.chars().count() <= cols));
            assert_eq!(plain.contains("╭─ New entry"), h >= 12);
            assert_eq!(plain.contains("╰"), h >= 12);
            assert!(lines[t.field_row() - 1].starts_with("│ "));
            t.handle(Key::Click(cell_start(&t.w, 3) + 1, t.field_row()));
            assert_eq!(t.focus, 3);
            assert!(t.draw().contains(&format!(
                "\x1b[{};{}H",
                t.field_row(),
                cell_start(&t.w, 3) + 1
            )));
            t.handle(Key::Click(3, h)); // footer isn't an input field
            assert_eq!(t.focus, 3);
        }
        t.resize(24, 80);
        t.editing = Some(11);
        assert!(without_ansi(&t.draw()).contains("Editing row 12"));
        assert!(without_ansi(&t.draw()).contains("Date"));
        t.insert = true;
        assert!(without_ansi(&t.draw()).contains("Insert below row 12"));
    }

    #[test]
    fn git_feedback_is_independent_and_does_not_overstate_success() {
        for (note, full, expected) in [
            ("up to date", false, GitStatus::Current),
            ("fast-forwarded to the upstream", false, GitStatus::Updated),
            ("merged the upstream", false, GitStatus::Updated),
            ("local commits not yet pushed", false, GitStatus::Pending),
            ("no upstream branch yet", false, GitStatus::Local),
            ("up to date; nothing to push", true, GitStatus::Synced),
            ("no upstream branch yet; pushed", true, GitStatus::Synced),
            (
                "fetch failed; working offline; nothing to push",
                true,
                GitStatus::Offline,
            ),
            (
                "up to date; push failed (offline)",
                true,
                GitStatus::Pending,
            ),
            (
                "no upstream branch yet; no remote configured",
                true,
                GitStatus::Local,
            ),
        ] {
            assert_eq!(GitStatus::from_note(note, full), expected, "{note}");
        }
        let mut t = Tui::new();
        t.resize(24, 80);
        t.in_repo = true;
        t.git_status.set(GitStatus::Synced);
        t.search = Some("office".into());
        t.msg = "No match".into();
        let frame = t.draw();
        assert!(frame.contains("/office   No match"));
        assert!(frame.contains("\x1b[32m✓ Synced"));
        t.record_git(&Err("merge conflict".into()), true);
        assert_eq!(t.git_status.get(), GitStatus::Failed);
        t.busy.set(Some(("Syncing…", Instant::now())));
        assert!(t.git_indicator().0.ends_with("Syncing…"));
        assert_eq!(t.git_indicator().1, 36);
        t.busy.set(None);
        assert_eq!(t.git_indicator().0, "! Sync failed");
    }

    #[test]
    fn account_resolution() {
        let a: Vec<String> = ["cash/ABC.md", "bank/XYZ.md", "bank/XYZ2.md", "caja.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(resolve_account("ABC", &a).unwrap(), "cash/ABC.md");
        assert_eq!(resolve_account("cash/ABC", &a).unwrap(), "cash/ABC.md");
        assert_eq!(resolve_account("cash/ABC.md", &a).unwrap(), "cash/ABC.md");
        assert_eq!(resolve_account("caja", &a).unwrap(), "caja.md");
        assert_eq!(resolve_account("XYZ", &a).unwrap(), "bank/XYZ.md"); // exact stem beats prefix
        assert_eq!(resolve_account("XYZ2", &a).unwrap(), "bank/XYZ2.md");
        assert_eq!(resolve_account("AB", &a).unwrap(), "cash/ABC.md"); // prefix
        assert_eq!(resolve_account("XY", &a).unwrap(), "bank/XYZ.md"); // both match: the shorter
        assert_eq!(resolve_account("bz2", &a).unwrap(), "bank/XYZ2.md"); // fuzzy: b, z, 2 in order
        assert_eq!(
            resolve_account("nope", &a).unwrap_err(),
            "nope: no such account"
        );
        let twice: Vec<String> = ["a/caja.md", "b/caja.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            resolve_account("caja", &twice).unwrap_err(),
            "ambiguous: a/caja, b/caja"
        );
    }

    #[test]
    fn fuzzy_ranking() {
        let a: Vec<String> = [
            "cash/ABC.md",
            "bank/XYZ.md",
            "bank/XYZ2.md",
            "caja.md",
            "notes/acu.md",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(account_matches("ca", &a), ["caja", "cash/ABC"]); // both at the start; the shorter first
        assert_eq!(account_matches("ab", &a), ["cash/ABC"]); // a word start beats nothing
        assert_eq!(account_matches("xyz", &a), ["bank/XYZ", "bank/XYZ2"]);
        assert_eq!(account_matches("z2", &a), ["bank/XYZ2"]);
        assert_eq!(account_matches("na", &a), ["notes/acu"]); // n, then an a after it: not bank
        assert_eq!(account_matches("an", &a), ["bank/XYZ", "bank/XYZ2"]); // a run inside a word
        assert!(account_matches("q", &a).is_empty());
        assert!(fuzzy_score("cash/ABC", "cA").unwrap() > fuzzy_score("cash/ABC", "sA").unwrap()); // the start of the name scores
        assert!(fuzzy_score("cash/ABC", "ABC").unwrap() > fuzzy_score("cash/ABC", "AC").unwrap());
        // a run beats a gap
    }

    /// Typing in the account field lists the matches on the status line; Tab moves the
    /// highlight, Enter opens the highlighted one, and an exact name needs no picking.
    #[test]
    fn tui_completes_the_account() {
        let mut t = Tui::new();
        t.in_repo = false;
        t.cols = 60;
        t.accounts = ["bank/main.md", "bank/savings.md", "cash/drawer.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let type_all =
            |t: &mut Tui, s: &str| s.chars().for_each(|c| assert!(t.handle(Key::Char(c))));

        // nothing typed: no strip; "sa" lists savings (a word start) before cash/drawer (s..a inside)
        assert_eq!(t.completion_strip(), None);
        type_all(&mut t, "sa");
        assert_eq!(t.completions(), ["bank/savings", "cash/drawer"]);
        assert_eq!(
            t.completion_strip().unwrap(),
            "\x1b[7mbank/savings\x1b[0m  cash/drawer"
        );
        assert!(t.draw().contains("\x1b[7mbank/savings\x1b[0m  cash/drawer"));

        // Tab moves the highlight and wraps; Shift-Tab goes back; the field keeps its text
        assert!(t.handle(Key::Next));
        assert_eq!((t.pick(), t.focus, t.fields[0].as_str()), (1, 0, "sa"));
        assert_eq!(
            t.completion_strip().unwrap(),
            "bank/savings  \x1b[7mcash/drawer\x1b[0m"
        );
        t.handle(Key::Next);
        assert_eq!(t.pick(), 0);
        t.handle(Key::Prev);
        assert_eq!(t.pick(), 1);
        // typing again starts over at the first match; Tab on a lone match completes it
        type_all(&mut t, "v");
        assert_eq!((t.pick(), t.completions().len()), (0, 1));
        t.handle(Key::Next);
        assert_eq!((t.fields[0].as_str(), t.focus), ("bank/savings", 0));
        t.handle(Key::Next);
        assert_eq!(t.focus, 1); // exact now: Tab went on to the description
        t.set_focus(0);
        t.fields[0] = "sa".into();
        t.handle(Key::Next);
        assert_eq!(t.pick(), 1);

        // a strip too wide for the screen is cut with an ellipsis
        t.cols = 20;
        assert_eq!(t.completion_strip().unwrap(), "bank/savings  …");
        t.cols = 60;

        // an exact name: no strip, and Tab goes on to the description, as before
        t.fields[0] = "drawer".into();
        assert_eq!(t.completion_strip(), None);
        t.handle(Key::Next);
        assert_eq!(t.focus, 1);
        t.set_focus(0);

        // no match: Enter says so and nothing opens
        t.fields[0] = "zzz".into();
        assert_eq!(t.completion_strip(), None);
        t.handle(Key::Enter);
        assert_eq!(
            (t.msg.as_str(), t.account.is_none(), t.fields[0].as_str()),
            ("zzz: no such account", true, "zzz")
        );

        // Enter opens the highlighted match: real files this time
        let dir = std::env::temp_dir().join(format!("mdl-tui-complete-{}", std::process::id()));
        for d in ["bank", "cash"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let files = ["bank/main.md", "bank/savings.md", "cash/drawer.md"];
        for f in files {
            fs::write(dir.join(f), cash_head(3)).unwrap();
        }
        t.accounts = files
            .iter()
            .map(|f| dir.join(f).to_str().unwrap().to_string())
            .collect();
        t.fields[0].clear();
        type_all(&mut t, "dr"); // the word start in cash/drawer outranks any d..r in the directory names
        assert!(t.completions()[0].ends_with("cash/drawer"));
        t.handle(Key::Enter);
        assert_eq!(
            (
                t.account.as_ref().map(|(p, _)| p.as_str()),
                t.focus,
                t.rows().len()
            ),
            (Some(dir.join("cash/drawer.md").to_str().unwrap()), 1, 3)
        );
        assert!(t.fields[0].ends_with("cash/drawer"));
        assert_eq!(t.completion_strip(), None); // the name is exact: nothing to pick
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_parsing() {
        assert_eq!(parse_mouse(b"[<0;30;24M"), Some(Key::Click(30, 24)));
        assert_eq!(parse_mouse(b"[<0;30;24m"), Some(Key::Release(30, 24)));
        assert!(parse_mouse(b"[<2;30;24M").is_none()); // right button
        assert_eq!(parse_mouse(b"[<32;30;24M"), Some(Key::Drag(30, 24)));
        assert!(parse_mouse(b"[<34;30;24M").is_none()); // right-button drag
        assert_eq!(parse_mouse(b"[<64;30;24M"), Some(Key::Wheel(-1)));
        assert_eq!(parse_mouse(b"[<65;30;24M"), Some(Key::Wheel(1)));
        assert!(parse_mouse(b"[A").is_none());
    }

    /// The TUI state machine, headless, on a scratch copy of the first rows of cash.md.
    #[test]
    fn tui_select_edit_delete() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.fields[0] = "cash".into();
        t.rebuild();
        assert_eq!(t.rows().len(), 5);
        assert_eq!(t.lines.len(), 1 + 3 + 5 + 3); // title, top border, header, separator, rows, separator, totals, bottom border
        assert_eq!(t.top, 0); // fits: nothing to scroll

        // Up from the account field selects the last entry; Up/Down walk; Down past the end returns
        t.handle(Key::Prev);
        assert_eq!(t.sel, Some(4));
        t.handle(Key::Prev);
        assert_eq!(t.sel, Some(3));
        assert!(t.draw().contains("\x1b[7m│ 2026-09-04 │ Counter sale"));
        assert!(t.draw().contains("row 4: Enter edit"));
        t.handle(Key::Next);
        t.handle(Key::Next);
        assert_eq!(t.sel, None);

        // a click on an entry line selects it: pad is 22 - 12 = 10 blank rows, entries start at row 15
        t.handle(Key::Click(5, 15));
        assert_eq!(t.sel, Some(0));
        t.handle(Key::Click(5, 17));
        assert_eq!(t.sel, Some(2));
        t.handle(Key::Click(5, 12)); // the title row: no entry
        assert_eq!(t.sel, Some(2));

        // Enter edits: date lands in the first field; Esc cancels and restores the account name
        t.handle(Key::Enter);
        assert_eq!((t.editing, t.focus), (Some(2), 1));
        assert_eq!(t.fields, ["2026-09-03", "Coffee", "", "12.00", ""]);
        t.handle(Key::Esc);
        let stem = path.trim_end_matches(".md").to_string();
        assert_eq!(
            (t.editing, t.sel, t.fields[0].as_str()),
            (None, Some(2), stem.as_str())
        );

        // edit for real: change the credit, submit from the last field
        t.handle(Key::Enter);
        t.fields[3] = "11.00".into();
        t.focus = 3;
        t.handle(Key::Enter);
        assert_eq!(t.editing, None);
        assert_eq!(t.msg, "row 3 updated");
        assert_eq!(t.rows()[4].balance, 27800);
        assert!(fs::read_to_string(&file).unwrap().contains("|  278.00 |"));

        // Changing the date moves the entry and keeps it selected.
        t.handle(Key::Enter);
        t.fields[0] = "2026-09-20".into();
        t.focus = 3;
        t.handle(Key::Enter);
        assert_eq!((t.editing, t.sel), (None, Some(4)));
        assert_eq!(t.msg, "row 5 updated");
        let saved = load(file.to_str().unwrap()).unwrap();
        assert_eq!(
            (
                saved.rows[4].date.as_str(),
                saved.rows[4].desc.as_str(),
                saved.rows[4].balance
            ),
            ("2026-09-20", "Coffee", 27800)
        );

        // Delete the moved entry; selection clamps to the remaining last row
        t.handle(Key::Delete);
        assert_eq!(t.msg, "row 5 deleted");
        assert_eq!((t.rows().len(), t.sel), (4, Some(3)));
        assert!(!fs::read_to_string(&file).unwrap().contains("Coffee"));
        // typing leaves statement mode and goes to the focused field
        t.handle(Key::Char('x'));
        assert_eq!(
            (t.sel, t.fields[0].as_str()),
            (None, format!("{stem}x").as_str())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn date_edit_uses_balance_at_destination() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-date-balance-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.sel = Some(2);
        t.handle(Key::Enter);
        t.handle(Key::Prev);
        assert_eq!(t.focus, 0);
        t.fields[0] = "2026-08-31".into();
        t.fields[3].clear();
        t.fields[4] = "100".into();
        t.focus = 4;
        t.handle(Key::Enter);
        assert_eq!((t.editing, t.sel), (None, Some(0)));
        assert_eq!(
            (t.rows()[0].debit, t.rows()[0].credit, t.rows()[0].balance),
            (10000, 0, 10000)
        );
        assert_eq!(load(&path).unwrap().rows[0].desc, "Coffee");
        // Moving forward must exclude the entry's old amount from the target balance.
        t.handle(Key::Enter);
        t.fields[0] = "2026-09-20".into();
        t.fields[2].clear();
        t.fields[4] = "100".into();
        t.focus = 4;
        t.handle(Key::Enter);
        assert_eq!((t.editing, t.sel), (None, Some(4)));
        assert_eq!(t.rows()[4].balance, 10000);
        assert_eq!(load(&path).unwrap().rows[4].balance, 10000);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tui_viewport_scrolls() {
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 12;
        t.view = 10;
        let mut rows = vec![];
        for i in 0..30 {
            rows.push(Entry {
                date: format!("2026-09-{:02}", i % 28 + 1),
                desc: format!("fila {i}"),
                debit: 100,
                credit: 0,
                balance: 100 * (i + 1),
                bold: false,
            });
        }
        let doc = Doc {
            source_table: Default::default(),
            lines: vec![],
            start: 0,
            end: 0,
            header: ["F", "D", "De", "H", "S"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            rows,
        };
        t.account = Some(("x.md".into(), doc));
        t.rebuild();
        assert_eq!(t.lines.len(), 37);
        assert_eq!(t.top, 27); // bottom-aligned
        assert!(t.draw().contains("fila 29"));
        t.handle(Key::Wheel(-1));
        assert_eq!(t.top, 24);
        t.handle(Key::PageUp);
        assert_eq!(t.top, 14);
        t.handle(Key::PageUp);
        t.handle(Key::PageUp);
        assert_eq!(t.top, 0);
        t.handle(Key::PageDown);
        t.handle(Key::PageDown);
        t.handle(Key::PageDown);
        assert_eq!(t.top, 27);
        // selecting a row off screen scrolls to it
        t.handle(Key::Prev); // selects the last row (on screen)
        for _ in 0..20 {
            t.handle(Key::Prev);
        }
        assert_eq!(t.sel, Some(9));
        assert!(t.top <= 4 + 9 && t.top + t.view > 4 + 9);
        // a click on the visible row maps through `top`
        let y = 4 + 9 - t.top + 1;
        t.handle(Key::Click(3, y + 1));
        assert_eq!(t.sel, Some(10));
    }

    #[test]
    fn tui_moves_the_selection() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-move-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        t.handle(Key::Prev); // Supplier payment, row 5
        t.handle(Key::MoveUp);
        assert_eq!(t.msg, "row 5 moved up to row 4, now 2026-09-04");
        assert_eq!(t.sel, Some(3));
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("| 2026-09-04 | Supplier payment"));
        t.handle(Key::MoveDown); // same day both ways now: no date note
        assert_eq!(t.msg, "row 4 moved down to row 5");
        t.handle(Key::MoveDown);
        assert_eq!(t.msg, "row 5: already last");
        t.handle(Key::Enter); // editing: Shift keys do nothing
        t.handle(Key::MoveUp);
        assert_eq!((t.editing, t.sel), (Some(4), Some(4)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_sequences() {
        let mut input: &[u8] = b"\x08\x7f\x1b[A\x1b[1;2A\x1b[1;2B\x1b[3~\x1b[5~\x1b[<0;5;20M\x1b";
        assert_eq!(read_key(&mut input), Key::History);
        assert_eq!(read_key(&mut input), Key::Backspace);
        assert_eq!(read_key(&mut input), Key::Prev);
        assert_eq!(read_key(&mut input), Key::MoveUp);
        assert_eq!(read_key(&mut input), Key::MoveDown);
        assert_eq!(read_key(&mut input), Key::Delete);
        assert_eq!(read_key(&mut input), Key::PageUp);
        assert_eq!(read_key(&mut input), Key::Click(5, 20));
        assert_eq!(read_key(&mut input), Key::Esc);
        assert_eq!(read_key(&mut input), Key::Idle); // nothing more to read
    }

    #[test]
    fn session_history_tracks_adds_and_inserts() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-posts-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cash = dir.join("cash.md");
        let bank = dir.join("bank.md");
        fs::write(&cash, cash_head(3)).unwrap();
        fs::write(&bank, cash_head(3)).unwrap();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((
            cash.to_str().unwrap().into(),
            load(cash.to_str().unwrap()).unwrap(),
        ));
        t.fields = [
            "cash".into(),
            "Lunch".into(),
            "12.00".into(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(t.posts.len(), 1);
        assert_eq!(t.posts[0].1.desc, "Lunch");

        t.start_insert(0);
        t.fields[1] = "Receipt".into();
        t.fields[2] = "3.00".into();
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(t.posts.len(), 2);
        assert_eq!(t.posts[1].1.desc, "Receipt");
        t.start_edit(1);
        t.fields[1] = "Revised receipt".into();
        t.focus = 3;
        t.handle(Key::Enter);
        assert_eq!(t.posts.len(), 2); // edits do not post another entry

        t.clear();
        assert_eq!(t.posts.len(), 2);
        t.account = Some((
            bank.to_str().unwrap().into(),
            load(bank.to_str().unwrap()).unwrap(),
        ));
        t.fields = [
            "bank".into(),
            "Transfer".into(),
            "5.00".into(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(t.posts.len(), 3);
        t.fields[1].clear();
        t.fields[2] = "1.00".into();
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(t.posts.len(), 3); // rejected entries are absent
        t.handle(Key::History);
        let history = without_ansi(&t.history_view());
        assert!(history.find("Transfer").unwrap() < history.find("Receipt").unwrap());
        assert!(history.find("Receipt").unwrap() < history.find("Lunch").unwrap());
        assert!(history.contains("bank"));
        assert!(history.contains("cash"));
        let fields = t.fields.clone();
        t.handle(Key::Char('x'));
        assert_eq!(t.fields, fields); // modal keys never edit the form
        t.resize(6, 30);
        t.posts.extend([t.posts[0].clone(), t.posts[0].clone()]);
        t.handle(Key::Next);
        assert_eq!(t.history_scroll, Some(1));
        t.handle(Key::PageDown);
        assert_eq!(t.history_scroll, Some(2));
        t.handle(Key::Prev);
        assert_eq!(t.history_scroll, Some(1));
        t.handle(Key::Esc);
        assert!(t.history_scroll.is_none());
        assert_eq!(t.fields, fields);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_uses_the_main_screen_and_preserves_the_form() {
        let mut t = Tui::new();
        t.in_repo = false;
        t.resize(24, 100);
        t.handle(Key::History);
        assert!(without_ansi(&t.draw()).contains("No entries posted yet"));
        let row = Entry {
            date: "2026-09-27".into(),
            desc: "A long description with café".into(),
            debit: 12345,
            credit: 0,
            balance: 12345,
            bold: false,
        };
        t.posts = vec![("bank/account.md".into(), row); 30];
        t.fields = [
            "2026-09-27".into(),
            "Unsaved draft".into(),
            "1+2".into(),
            String::new(),
            String::new(),
        ];
        t.editing = Some(2);
        t.focus = 2;
        t.cur = 1;
        let fields = t.fields.clone();
        let frame = t.draw();
        let plain = without_ansi(&frame);
        assert!(plain.contains("Session history"));
        assert!(plain.contains("│ Account"));
        assert!(plain.contains("Debit"));
        assert!(plain.contains("Credit"));
        assert!(plain.contains("123.45"));
        assert!(!plain.contains("Balance"));
        assert!(!plain.contains("Unsaved draft"));
        assert!(!frame.contains("\x1b[30;47m"));
        assert!(!frame.contains("\x1b[?25h"));
        for key in [
            Key::Enter,
            Key::Char('x'),
            Key::Delete,
            Key::Clear,
            Key::Click(3, 5),
        ] {
            t.handle(key);
        }
        assert_eq!(t.fields, fields);
        assert_eq!((t.editing, t.focus, t.cur), (Some(2), 2, 1));
        for fixed in [false, true] {
            t.fixed_account = fixed;
            for (h, cols) in [(24, 100), (10, 60), (6, 30), (4, 21)] {
                t.resize(h, cols);
                let plain = without_ansi(&t.draw());
                let lines: Vec<_> = plain.split("\r\n").collect();
                assert_eq!(lines.len(), h);
                assert!(lines.iter().all(|line| line.chars().count() <= cols));
                if cols == 100 {
                    assert_eq!(plain.contains("Account"), !fixed);
                }
            }
        }
        t.handle(Key::Next);
        assert_eq!(t.history_scroll, Some(1));
        t.handle(Key::Wheel(-1));
        assert_eq!(t.history_scroll, Some(0));
        t.handle(Key::History);
        assert!(t.history_scroll.is_none());
        assert_eq!(t.fields, fields);
        assert_eq!((t.editing, t.focus, t.cur), (Some(2), 2, 1));
    }

    #[test]
    fn tui_drags_an_entry() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-drag-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        // 10 blank rows, title 11, blank 12, header 13, separator 14, entries 15..19, totals below
        assert_eq!(t.entry_at(14), None);
        assert_eq!(t.entry_at(19), Some(4));
        t.handle(Key::Click(5, 19)); // press on Supplier payment
        assert_eq!(t.drag.as_ref(), Some(&(4, "2026-09-05".to_string())));
        t.handle(Key::Drag(5, 18));
        t.handle(Key::Drag(5, 17)); // up to row 3
        assert_eq!(t.sel, Some(2));
        assert_eq!(t.rows()[2].desc, "Supplier payment");
        assert_eq!(t.rows()[2].date, "2026-09-03");
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("| 2026-09-05 | Supplier payment")); // not saved yet
        t.handle(Key::Drag(5, 13)); // the header: ignored
        assert_eq!(t.sel, Some(2));
        t.handle(Key::Release(5, 17));
        assert_eq!(t.msg, "row 5 moved to row 3, now 2026-09-03");
        assert!(t.drag.is_none());
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("| 2026-09-03 | Supplier payment"));
        assert!(lint(t.rows()).is_empty());
        // press and release in place: a plain selection, nothing written
        let before = fs::metadata(&file).unwrap().modified().unwrap();
        t.msg.clear(); // the loop does this before every key
        t.handle(Key::Click(5, 15));
        t.handle(Key::Release(5, 15));
        assert_eq!((t.sel, t.msg.as_str()), (Some(0), ""));
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), before);
        // Esc during a drag puts the entry back and keeps it selected; nothing written
        let disk = fs::read_to_string(&file).unwrap();
        t.handle(Key::Click(5, 15));
        t.handle(Key::Drag(5, 16));
        assert_eq!(t.rows()[1].desc, "Opening balance");
        t.handle(Key::Esc);
        assert_eq!(
            (t.msg.as_str(), t.sel, t.drag.is_none()),
            ("drag cancelled", Some(0), true)
        );
        assert_eq!(t.rows()[0].desc, "Opening balance");
        assert_eq!(fs::read_to_string(&file).unwrap(), disk);
        // Esc on a drag that has not moved is an ordinary Esc: back to the form
        t.handle(Key::Click(5, 15));
        t.handle(Key::Esc);
        assert_eq!((t.sel, t.drag.is_none()), (None, true));
        // any other key finishes the drag and saves it
        t.handle(Key::Click(5, 15));
        t.handle(Key::Drag(5, 16));
        t.handle(Key::Next);
        assert!(t.msg.starts_with("row 1 moved to row 2"));
        assert_ne!(fs::read_to_string(&file).unwrap(), disk);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_space_flags_a_row() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-flag-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        assert_eq!(t.lines[0].0, "Cash"); // title without the `# `
        t.handle(Key::Prev);
        t.handle(Key::Char(' '));
        assert_eq!(t.msg, "row 5 flagged");
        assert!(t.rows()[4].bold);
        assert!(t
            .draw()
            .contains("\x1b[1m\x1b[7m│ 2026-09-05 │ Supplier payment"));
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("| **Supplier payment**"));
        // editing keeps the flag; a second Space clears it
        t.handle(Key::Enter);
        t.focus = 3;
        t.handle(Key::Enter);
        assert!(t.rows()[4].bold);
        t.handle(Key::Char(' '));
        assert_eq!(t.msg, "row 5 unflagged");
        assert!(!fs::read_to_string(&file).unwrap().contains("**"));
        // in the form, Space is just a space
        t.handle(Key::Esc);
        t.handle(Key::Char(' '));
        assert!(t.fields[0].ends_with(' '));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_enter_with_no_amount_adds_a_note() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-note-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        let stem = path.trim_end_matches(".md").to_string();
        // Enter through the empty debit, credit and balance: a note, the balance unchanged
        t.fields = [
            stem.clone(),
            "Reconciled with the bank".into(),
            String::new(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.handle(Key::Enter);
        t.handle(Key::Enter);
        assert_eq!(t.focus, 4);
        t.handle(Key::Enter);
        let e = t.rows().last().unwrap();
        assert_eq!(
            (
                t.rows().len(),
                e.debit,
                e.credit,
                e.balance,
                e.desc.as_str()
            ),
            (6, 0, 0, 27700, "Reconciled with the bank")
        );
        assert!(lint(t.rows()).is_empty());
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("| Reconciled with the bank |        |        |  277.00 |"));
        // editing it into a payment, and an insert of a note below row 2
        t.sel = Some(5);
        t.handle(Key::Enter);
        assert_eq!(t.editing, Some(5));
        t.fields[2] = "10".into();
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(
            (t.rows()[5].debit, t.rows()[5].balance, t.editing),
            (1000, 28700, None)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Leaving the screen commits eligible changes and respects autopush; a clean tree
    /// leaves without touching git.
    #[test]
    fn tui_quit_syncs() {
        use std::process::Command;
        let sh = |dir: &Path, args: &[&str]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                o.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&o.stderr)
            );
        };
        let base = std::env::temp_dir().join(format!("mdl-tui-quit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (remote, a, b) = (base.join("remote.git"), base.join("a"), base.join("b"));
        fs::create_dir_all(&remote).unwrap();
        sh(
            &remote,
            &["-c", "init.defaultBranch=main", "init", "--bare", "--quiet"],
        );
        let clone = |dst: &Path| {
            sh(
                &base,
                &[
                    "clone",
                    "--quiet",
                    remote.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ],
            );
            sh(dst, &["config", "user.email", "t@example.com"]);
            sh(dst, &["config", "user.name", "t"]);
            sh(dst, &["config", "commit.gpgsign", "false"]);
        };
        clone(&a);
        // Explicit edit opens the local file and leaves pending work for mdl sync.
        fs::write(a.join("caja.md"), cash_head(3)).unwrap();
        let mut fixed = Tui::new();
        fixed.dir = Box::leak(a.clone().into_boxed_path());
        fixed.in_repo = true;
        fixed.fixed_account = true;
        fixed
            .open_path(a.join("caja.md").to_str().unwrap())
            .unwrap();
        assert!(fixed.git_enabled());
        assert!(fixed.pull_job.is_none());
        assert!(git::fetched_ago(&a).is_none());
        assert!(fixed.quit_sync().is_none());
        assert!(git::pending(&a).unwrap().is_empty());
        assert_eq!(git::unpushed(&a), 0);

        let mut t = Tui::new();
        t.dir = Box::leak(a.clone().into_boxed_path());
        t.in_repo = true;
        // New accounts need explicit enrollment. Auto-push is off by default.
        assert!(t.quit_sync().is_none());
        sh(&a, &["add", "caja.md"]);
        sh(&a, &["commit", "--quiet", "-m", "Enroll caja"]);
        assert_eq!(git::push(&a), "pushed");
        fs::write(a.join("caja.md"), cash_head(4)).unwrap();
        assert!(t
            .quit_sync()
            .unwrap()
            .unwrap()
            .contains("automatic push disabled"));
        assert_eq!(git::unpushed(&a), 1);
        assert!(t.quit_sync().is_none());
        sh(&a, &["config", "mdl.autopush", "true"]);
        assert!(t.quit_sync().unwrap().unwrap().ends_with("pushed"));
        // clean and pushed: nothing to do, no note
        assert!(t.quit_sync().is_none());
        // the remote moved on and a local edit is pending: fetched, committed, pushed
        clone(&b);
        fs::write(b.join("banco.md"), cash_head(2)).unwrap();
        sh(&b, &["add", "banco.md"]);
        sh(&b, &["commit", "--quiet", "-m", "Enroll banco"]);
        assert_eq!(push_pending(&b, "from b").unwrap().1, "pushed");
        fs::write(a.join("caja.md"), cash_head(5)).unwrap();
        assert_eq!(
            t.quit_sync().unwrap().unwrap(),
            "fast-forwarded to the upstream; committed: mdl: update caja; pushed"
        );
        assert!(a.join("banco.md").exists());
        assert_eq!(git::unpushed(&a), 0);
        assert!(t.quit_sync().is_none());
        // not a repository: never touched
        t.in_repo = false;
        assert!(t.quit_sync().is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn amount_views() {
        assert_eq!(
            amount_view("150", 10, true, usize::MAX),
            ("150       ".to_string(), 3)
        );
        assert_eq!(
            amount_view("150.", 10, true, usize::MAX),
            ("    150.  ".to_string(), 8)
        );
        assert_eq!(
            amount_view("150.5", 10, true, usize::MAX),
            ("    150.5 ".to_string(), 9)
        );
        assert_eq!(
            amount_view("-0.5", 10, true, usize::MAX),
            ("     -0.5 ".to_string(), 9)
        );
        assert_eq!(
            amount_view("150.50", 10, false, usize::MAX),
            ("    150.50".to_string(), 6)
        );
        assert_eq!(
            amount_view("", 10, false, usize::MAX),
            ("          ".to_string(), 0)
        );
        assert_eq!(
            amount_view("", 10, true, usize::MAX),
            ("          ".to_string(), 0)
        );
        // the cursor inside: before the 3rd digit, on the point, on the 1st decimal
        assert_eq!(amount_view("150.50", 10, true, 2).1, 6);
        assert_eq!(amount_view("150.50", 10, true, 3).1, 7);
        assert_eq!(amount_view("150.50", 10, true, 4).1, 8);
        assert_eq!(amount_view("150", 10, true, 1).1, 1);
    }

    #[test]
    fn tui_balance_to_reach() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-balance-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        let stem = path.trim_end_matches(".md").to_string();
        let type_all =
            |t: &mut Tui, s: &str| s.chars().for_each(|c| assert!(t.handle(Key::Char(c))));
        assert_eq!(t.rows().last().unwrap().balance, 27700);

        // Enter through an empty debit and credit reaches the balance field; Tab never does
        t.fields = [
            stem.clone(),
            "Reconciled".into(),
            String::new(),
            String::new(),
            String::new(),
        ];
        t.focus = 1;
        t.handle(Key::Next);
        t.handle(Key::Next);
        t.handle(Key::Next);
        assert_eq!(t.focus, 3);
        t.handle(Key::Enter);
        assert_eq!(t.focus, 4);
        assert!(t.draw().contains("balance to reach: Enter adds"));
        // a lower balance is a credit of the difference
        type_all(&mut t, "270");
        t.handle(Key::Enter);
        let e = t.rows().last().unwrap();
        assert_eq!(
            (
                t.rows().len(),
                e.debit,
                e.credit,
                e.balance,
                e.desc.as_str()
            ),
            (6, 0, 700, 27000, "Reconciled")
        );
        assert_eq!((t.focus, t.fields[4].as_str()), (0, ""));

        // a higher one is a debit; Enter submits the target balance
        t.fields = [
            stem.clone(),
            "Reconciled 2".into(),
            String::new(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.handle(Key::Enter);
        t.handle(Key::Enter);
        assert_eq!(t.focus, 4);
        type_all(&mut t, "300.25");
        t.handle(Key::Enter);
        let e = t.rows().last().unwrap();
        assert_eq!(
            (t.rows().len(), e.debit, e.credit, e.balance),
            (7, 3025, 0, 30025)
        );

        // the same balance, or an amount as well, is refused
        t.fields = [
            stem.clone(),
            "x".into(),
            String::new(),
            String::new(),
            "300.25".into(),
        ];
        t.focus = 4;
        t.handle(Key::Enter);
        assert_eq!(
            (t.rows().len(), t.msg.as_str()),
            (7, "the balance is 300.25 already")
        );
        t.fields = [
            stem.clone(),
            "x".into(),
            "1.00".into(),
            String::new(),
            "5".into(),
        ];
        t.focus = 4;
        t.handle(Key::Enter);
        assert_eq!(
            (t.rows().len(), t.msg.as_str()),
            (7, "an amount or a balance to reach, not both")
        );

        // a click on the balance cell focuses it
        t.handle(Key::Click(cell_start(&t.w, 4) + 1, t.field_row()));
        assert_eq!(t.focus, 4);

        // editing row 3 (Coffee, after a balance of 150.00): a balance of 100 makes it a credit of 50
        t.fields = [
            stem.clone(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];
        t.focus = 0;
        for _ in 0..5 {
            t.handle(Key::Prev);
        }
        assert_eq!(t.sel, Some(2));
        t.handle(Key::Enter);
        t.fields[3].clear();
        t.fields[4] = "100".into();
        t.focus = 4;
        t.handle(Key::Enter);
        let e = &t.rows()[2];
        assert_eq!(
            (e.debit, e.credit, e.balance, t.editing),
            (0, 5000, 10000, None)
        );

        // `n` below row 3: a balance of 130 is a debit of 30
        t.handle(Key::Char('n'));
        t.fields[1] = "Adjustment".into();
        t.fields[4] = "130".into();
        t.focus = 4;
        t.handle(Key::Enter);
        let e = &t.rows()[3];
        assert_eq!(
            (e.desc.as_str(), e.debit, e.balance, t.sel),
            ("Adjustment", 3000, 13000, Some(3))
        );
        assert_eq!(lint(t.rows()), Vec::<String>::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_cursor_in_fields() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-cursor-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        t.fields[0] = path.trim_end_matches(".md").to_string();
        t.focus = 1;
        let type_all =
            |t: &mut Tui, s: &str| s.chars().for_each(|c| assert!(t.handle(Key::Char(c))));

        // text: Left, insert, Home, End, Backspace and Delete at the cursor (chars, not bytes)
        type_all(&mut t, "Vnta cfé");
        for _ in 0..7 {
            t.handle(Key::Left);
        }
        t.handle(Key::Char('e'));
        assert_eq!((t.fields[1].as_str(), t.cur()), ("Venta cfé", 2));
        t.handle(Key::End);
        t.handle(Key::Left);
        t.handle(Key::Left);
        t.handle(Key::Char('a'));
        assert_eq!((t.fields[1].as_str(), t.cur()), ("Venta café", 8));
        t.handle(Key::Home);
        t.handle(Key::Delete);
        t.handle(Key::Right);
        t.handle(Key::Backspace);
        assert_eq!((t.fields[1].as_str(), t.cur()), ("nta café", 0));
        t.handle(Key::Backspace); // nothing before the cursor
        assert_eq!(t.fields[1], "nta café");
        t.handle(Key::End);
        assert!(t.draw().contains("nta café"));

        // amounts: fix a digit without retyping; Enter submits
        t.handle(Key::Next);
        assert_eq!((t.focus, t.cur()), (2, 0));
        type_all(&mut t, "1234.5");
        for _ in 0..3 {
            t.handle(Key::Left);
        }
        t.handle(Key::Backspace);
        t.handle(Key::Char('9'));
        assert_eq!((t.fields[2].as_str(), t.cur(), t.focus), ("1294.5", 3, 2));
        t.handle(Key::Home);
        t.handle(Key::Char('7'));
        assert_eq!((t.fields[2].as_str(), t.cur()), ("71294.5", 1));
        t.handle(Key::Delete);
        assert_eq!(t.fields[2], "7294.5");
        t.handle(Key::End);
        t.handle(Key::Char('0'));
        t.handle(Key::Enter);
        assert_eq!((t.rows().len(), t.rows()[5].debit, t.focus), (6, 729450, 0));

        // a point with nothing in front gets its 0; invalid amounts are caught on Enter
        t.fields[1] = "x".into();
        t.focus = 2;
        t.cur = usize::MAX;
        type_all(&mut t, "50");
        t.handle(Key::Home);
        t.handle(Key::Char('.'));
        assert_eq!((t.fields[2].as_str(), t.cur()), ("0.50", 2));
        t.handle(Key::Char('1'));
        assert_eq!(t.fields[2], "0.150");
        t.handle(Key::Enter);
        assert!(t.msg.contains("bad amount"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_amount_entry() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-amount-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.rebuild();
        let stem = path.trim_end_matches(".md").to_string();
        t.fields[0] = stem.clone();
        t.fields[1] = "d1".into();
        t.focus = 2;
        let type_all =
            |t: &mut Tui, s: &str| s.chars().for_each(|c| assert!(t.handle(Key::Char(c))));

        type_all(&mut t, "150");
        assert_eq!((t.fields[2].as_str(), t.focus), ("150", 2));
        type_all(&mut t, ".5");
        assert_eq!((t.fields[2].as_str(), t.focus), ("150.5", 2));
        type_all(&mut t, "0");
        assert_eq!(t.rows().len(), 5); // decimals alone never submit
        t.handle(Key::Enter);
        assert_eq!((t.rows().len(), t.rows()[5].debit, t.focus), (6, 15050, 0));
        assert!(fs::read_to_string(&file).unwrap().contains("| d1 "));

        // Enter on an empty debit goes to the credit; on a filled one it submits
        t.fields = [
            stem.clone(),
            "d2".into(),
            String::new(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.handle(Key::Enter);
        assert_eq!(t.focus, 3);
        t.focus = 2;
        type_all(&mut t, "3");
        t.handle(Key::Enter);
        assert_eq!((t.rows().len(), t.rows()[6].debit, t.focus), (7, 300, 0));

        // coming back to a filled amount: Backspace clears it whole, typing replaces it
        t.fields = [
            stem.clone(),
            "d3".into(),
            "150.50".into(),
            "12.00".into(),
            String::new(),
        ];
        t.set_focus(3);
        assert!(t.select);
        t.handle(Key::Backspace);
        assert_eq!(t.fields[3], "");
        t.handle(Key::Backspace); // nothing left: harmless
        t.set_focus(2);
        type_all(&mut t, "15");
        assert_eq!(t.fields[2], "15");
        t.handle(Key::Backspace); // after typing, Backspace is one character again
        assert_eq!(t.fields[2], "1");
        t.fields[2] = "150.50".into();
        t.set_focus(3);
        t.set_focus(2);
        assert!(t.select);
        t.handle(Key::Next); // moving away disarms without touching the value
        assert_eq!(t.fields[2], "150.50");
        t.set_focus(2);
        // arithmetic characters are accepted; letters are ignored
        type_all(&mut t, "9x.-");
        assert_eq!(t.fields[2], "9.-");
        t.fields[2].clear();
        type_all(&mut t, "-.5");
        assert_eq!(t.fields[2], "-0.5"); // a leading point gets its zero
        type_all(&mut t, "0");
        t.handle(Key::Enter); // negative debit refused
        assert_eq!((t.fields[2].as_str(), t.focus), ("-0.50", 2));
        assert!(t.msg.contains("positive"));

        // leaving by Tab normalises too, and 0 clears
        t.fields[2].clear();
        type_all(&mut t, "7");
        t.handle(Key::Next);
        assert_eq!((t.fields[2].as_str(), t.focus), ("7.00", 3));
        t.handle(Key::Prev); // back on the filled debit: armed, the 0 replaces it
        type_all(&mut t, "0");
        assert_eq!(t.fields[2], "0");
        t.handle(Key::Next); // and 0 normalises to empty
        assert_eq!((t.fields[2].as_str(), t.focus), ("", 3));
        assert!(t.draw().contains("\x1b[0m          \x1b[0m")); // empty debit, right-aligned view

        // Enter submits the credit
        type_all(&mut t, "12.34");
        t.handle(Key::Enter);
        let last = t.rows().last().unwrap();
        assert_eq!(
            (t.rows().len(), last.credit, last.desc.as_str(), t.focus),
            (8, 1234, "d3", 0)
        );

        // editing a credit row into a debit: Enter on the debit shows the credit first
        t.handle(Key::Prev); // select the last row (credit 12.34)
        t.handle(Key::Enter); // edit; focus on the description
        t.set_focus(2);
        type_all(&mut t, "5");
        t.handle(Key::Enter);
        assert_eq!(
            (t.editing, t.focus, t.fields[3].as_str()),
            (Some(7), 3, "12.34")
        );
        t.fields[3].clear();
        t.handle(Key::Prev);
        t.handle(Key::Enter); // credit now empty: submits the edit
        assert_eq!(
            (t.editing, t.rows()[7].debit, t.rows()[7].credit),
            (None, 500, 0)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_skips_attic() {
        let dir = std::env::temp_dir().join(format!("mdl-scan-{}", std::process::id()));
        for d in ["cash", "Attic/old", "attic", ".hidden", "target"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in [
            "cash/ABC.md",
            "Attic/old/X.md",
            "Attic/Y.md",
            "attic/Z.md",
            ".hidden/H.md",
            "target/T.md",
            "top.md",
            "notes.txt",
        ] {
            fs::write(dir.join(f), "").unwrap();
        }
        let mut found = vec![];
        scan_accounts(&dir, &mut found);
        let mut names: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(dir.to_str().unwrap())
                    .unwrap()
                    .trim_start_matches('/')
                    .to_string()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["cash/ABC.md", "top.md"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_inserts_below() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-insert-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.fields[0] = "cash".into();
        t.rebuild();
        for _ in 0..4 {
            t.handle(Key::Prev);
        }
        assert_eq!(t.sel, Some(1)); // Counter sale, 2026-09-02

        // `n`: the fields hold a new entry with that date, cursor in the description
        t.handle(Key::Char('n'));
        assert_eq!((t.editing, t.insert, t.focus), (Some(1), true, 1));
        assert_eq!(t.fields, ["2026-09-02", "", "", "", ""]);
        assert!(t.draw().contains("new row below row 2: Enter saves"));
        for c in "Extra".chars() {
            t.handle(Key::Char(c));
        }
        t.handle(Key::Next);
        t.handle(Key::Char('1'));
        t.handle(Key::Char('0'));
        t.handle(Key::Enter); // a filled debit submits
        let rows = t.rows();
        assert_eq!(
            (
                rows.len(),
                rows[2].desc.as_str(),
                rows[2].date.as_str(),
                rows[2].debit,
                rows[2].balance,
                rows[3].balance
            ),
            (6, "Extra", "2026-09-02", 1000, 16000, 14800)
        );
        assert_eq!(
            (t.editing, t.insert, t.sel, t.msg.as_str()),
            (None, false, Some(2), "row 3 added")
        );
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("| 2026-09-02 | Extra"));

        // the new row is selected, so `n` chains; a date out of order is refused, Esc cancels
        t.handle(Key::Char('n'));
        assert_eq!((t.editing, t.fields[0].as_str()), (Some(2), "2026-09-02"));
        t.fields = [
            "2026-09-06".into(),
            "Late".into(),
            String::new(),
            "5.00".into(),
            String::new(),
        ];
        t.focus = 3;
        t.handle(Key::Enter);
        assert_eq!(
            (t.editing, t.msg.as_str()),
            (Some(2), "date 2026-09-06 is after row 4 (2026-09-03)")
        );
        t.handle(Key::Esc);
        assert_eq!(
            (t.editing, t.insert, t.sel, t.rows().len()),
            (None, false, Some(2), 6)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches() {
        let rows = load("cash.md").unwrap().rows;
        let sale = &rows[1]; // 2026-09-02 Counter sale 150.00 | 150.00
        assert!(entry_matches(sale, "150"));
        assert!(entry_matches(sale, "15"));
        assert!(!entry_matches(sale, "50"));
        assert!(entry_matches(sale, "COUNTER"));
        assert!(entry_matches(sale, "09-02"));
        assert!(!entry_matches(sale, "x"));
        assert!(entry_matches(sale, "-")); // a date
        let e = Entry {
            date: "2026-01-01".into(),
            desc: "x".into(),
            debit: 0,
            credit: 8000,
            balance: -8000,
            bold: false,
        };
        assert!(entry_matches(&e, "80"));
        assert!(entry_matches(&e, "-80"));
        assert!(!entry_matches(&e, "0."));
    }

    #[test]
    fn tui_clears_and_searches() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-search-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        fs::write(&file, cash_head(5)).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut t = Tui::new();
        t.in_repo = false;
        t.h = 24;
        t.view = 22;
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.fields = [
            "cash".into(),
            "something".into(),
            "1.00".into(),
            String::new(),
            String::new(),
        ];
        t.focus = 2;
        t.rebuild();
        t.handle(Key::Prev);
        t.handle(Key::Prev);
        assert_eq!((t.sel, t.focus), (None, 0));
        t.handle(Key::Prev);
        assert_eq!(t.sel, Some(4));

        // Ctrl-L: no account, empty fields, cursor in the account field
        t.handle(Key::Clear);
        assert_eq!(
            (t.account.is_none(), t.sel, t.focus, t.lines.len()),
            (true, None, 0, 0)
        );
        assert_eq!(t.fields, ["", "", "", "", ""]);
        t.draw();

        // `/` in a description with text is a character; on an empty one it opens the prompt
        t.account = Some((path.clone(), load(&path).unwrap()));
        t.fields[0] = "cash".into();
        t.rebuild();
        t.focus = 1;
        t.fields[1] = "a".into();
        t.handle(Key::Char('/'));
        assert_eq!((t.search.is_none(), t.fields[1].as_str()), (true, "a/"));
        t.fields[1].clear();
        t.handle(Key::Char('/'));
        assert_eq!((t.search.as_deref(), t.sel), (Some(""), None));
        assert!(t.draw().contains("\x1b[23;2H"));

        // typing searches upward from the bottom: "sa" is the Counter sale of row 4, then row 2
        t.handle(Key::Char('s'));
        t.handle(Key::Char('a'));
        assert_eq!(t.sel, Some(3));
        assert!(t.draw().contains("/sa   Enter/Up older"));
        t.handle(Key::Enter);
        assert_eq!((t.sel, t.msg.as_str()), (Some(1), ""));
        t.handle(Key::Enter);
        assert_eq!((t.sel, t.msg.as_str()), (Some(3), "wrapped"));
        t.msg.clear();
        t.handle(Key::Next);
        assert_eq!((t.sel, t.msg.as_str()), (Some(1), "wrapped"));
        t.msg.clear();
        t.handle(Key::Next);
        assert_eq!((t.sel, t.msg.as_str()), (Some(3), ""));

        // no match keeps the selection; an empty query restores the one the search began with
        t.handle(Key::Char('z'));
        assert_eq!((t.sel, t.msg.as_str()), (Some(3), "no match"));
        t.msg.clear();
        for _ in 0..3 {
            t.handle(Key::Backspace);
        }
        assert_eq!((t.search.as_deref(), t.sel), (Some(""), None));

        // amounts: "35" is the balance after row 4; Esc keeps it selected, Enter then edits
        t.handle(Key::Char('3'));
        t.handle(Key::Char('5'));
        assert_eq!(t.sel, Some(3));
        t.handle(Key::Esc);
        assert_eq!((t.search.is_none(), t.sel), (true, Some(3)));
        t.handle(Key::Enter);
        assert_eq!(t.editing, Some(3));
        t.handle(Key::Esc);
        assert_eq!((t.editing, t.sel), (None, Some(3)));

        // a search from a selected row starts there; Backspace on an empty prompt closes it
        t.handle(Key::Char('/'));
        t.handle(Key::Char('1'));
        t.handle(Key::Char('5'));
        assert_eq!(t.sel, Some(1));
        t.handle(Key::Backspace);
        t.handle(Key::Backspace);
        t.handle(Key::Backspace);
        assert_eq!((t.search.is_none(), t.sel), (true, Some(3)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn calculations_in_amount_fields() {
        let dir = std::env::temp_dir().join(format!("mdl-tui-calc-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cash.md");
        let path = file.to_str().unwrap();
        fs::write(&file, cash_head(5)).unwrap();
        let mut t = Tui::new();
        t.in_repo = false;
        t.fixed_account = true;
        t.open_path(path).unwrap();
        let type_all = |t: &mut Tui, s: &str| {
            s.chars().for_each(|c| {
                t.handle(Key::Char(c));
            })
        };
        for (focus, expression, value) in [
            (2, "40.50*1000", 4050000),
            (3, "(100+200)/3", 10000),
            (4, "1-1", 0),
        ] {
            t.fields[1] = "Calculation".into();
            t.set_focus(focus);
            let count = t.rows().len();
            type_all(&mut t, expression);
            assert_eq!(t.rows().len(), count);
            assert!(t.search.is_none());
            t.handle(Key::Enter);
            assert_eq!(t.rows().len(), count + 1, "{}", t.msg);
            let row = t.rows().last().unwrap();
            assert_eq!(
                match focus {
                    2 => row.debit,
                    3 => row.credit,
                    _ => row.balance,
                },
                value
            );
            assert_eq!(row.desc, "Calculation");
            assert!(!fs::read_to_string(&file).unwrap().contains(expression));
        }
        // Descriptions never supply amounts, including old # expressions.
        t.fields[1] = "#10/0 historical text".into();
        t.handle(Key::Enter);
        assert_eq!((t.focus, t.fields[2].as_str()), (2, ""));
        type_all(&mut t, "10/0");
        let count = t.rows().len();
        t.handle(Key::Enter);
        assert_eq!(t.msg, "division by zero");
        t.handle(Key::Next);
        assert_eq!(
            (t.focus, t.fields[2].as_str(), t.rows().len()),
            (2, "10/0", count)
        );
        t.handle(Key::Backspace);
        type_all(&mut t, "3");
        t.handle(Key::Next);
        assert_eq!((t.focus, t.fields[2].as_str()), (3, "3.33"));
        t.handle(Key::Enter);
        assert_eq!(t.rows().last().unwrap().debit, 333);
        assert!(lint(t.rows()).is_empty());
        // Editing an existing row uses the same evaluator.
        t.start_edit(t.rows().len() - 1);
        t.set_focus(2);
        type_all(&mut t, "(2+3)*4");
        t.handle(Key::Enter);
        assert!(t.editing.is_none());
        assert_eq!(load(path).unwrap().rows.last().unwrap().debit, 2000);
        for expression in ["2+", "(1+2", "1.2.3", "999999999999999999999999999999999"] {
            t.focus = 2;
            t.fields[2] = expression.into();
            t.handle(Key::Enter);
            assert_eq!(t.fields[2], expression);
            assert_eq!(t.focus, 2);
            assert!(!t.msg.is_empty());
        }
        let expression = "100.25+200.50+300.75";
        let (shown, cur) = amount_view(expression, 10, true, usize::MAX);
        assert_eq!(shown.chars().count(), 10);
        assert!(cur < 10);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrapping_and_layout() {
        assert_eq!(
            wrap_words("Pago proveedor de larga descripción", 14),
            ["Pago proveedor", "de larga", "descripción"]
        );
        assert_eq!(wrap_words("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("", 4), [""]);

        let header: Vec<String> = ["Fecha", "Descripción", "Debe", "Haber", "Saldo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let rows = vec![
            Entry {
                date: "2026-09-01".into(),
                desc: "Saldo  inicial".into(),
                debit: 0,
                credit: 0,
                balance: 0,
                bold: false,
            },
            Entry {
                date: "2026-09-03".into(),
                desc: "Venta mostrador con una descripción bastante larga".into(),
                debit: 15000,
                credit: 0,
                balance: 15000,
                bold: false,
            },
        ];
        // natural widths never wrap, and keep internal spacing (file round-trip)
        assert!(render(&header, &rows).contains("| Saldo  inicial "));
        assert_eq!(render(&header, &rows).lines().count(), 4);

        let g = grid(&rows, false);
        let w = tui_widths(&header, &g, 80, 8);
        assert_eq!(w, [10, 28, 10, 10, 6]); // 16 + 10 + 10 + 10 + 6 = 52 fixed, 28 left
        let t = render_cols(&header, &g, &w);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|l| l.chars().count() == 80));
        assert!(lines[3].starts_with("| 2026-09-03 | Venta mostrador con una      |"));
        assert!(lines[4].starts_with("|            | descripción bastante larga   |"));
        assert_eq!(cell_start(&w, 1), 15);
        assert_eq!(cell_start(&w, 2), 46);

        // wide terminal: the description fits its longest entry, and is at least DESC_MIN
        assert_eq!(tui_widths(&header, &g, 200, 8)[1], 50);
        assert_eq!(tui_widths(&header, &g[..1], 200, 8)[1], 48);

        assert_eq!(field_view("hello", 10, usize::MAX), ("hello".into(), 5));
        assert_eq!(
            field_view("hello world", 6, usize::MAX),
            ("world".into(), 5)
        );
        assert_eq!(field_view("hello world", 6, 7), ("world".into(), 1));
        assert_eq!(field_view("hello world", 6, 0), ("hello ".into(), 0)); // scrolled to the cursor
        assert_eq!(field_view("hello world", 6, 3), ("lo wor".into(), 0));
        assert_eq!(byte_at("añb", 2), 3);
        assert_eq!(byte_at("añb", 9), 4);
    }
}

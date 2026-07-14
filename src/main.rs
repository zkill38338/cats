// cats — a minimalist, brutalist terminal text editor.
//
// open:   cats file.txt
// keys:   Ctrl+S save   Ctrl+O save as   Ctrl+F find   Ctrl+Q quit
//         Ctrl+Z undo   Ctrl+Y redo      Ctrl+A select all
//         Ctrl+C copy   Ctrl+X cut       Ctrl+V paste
//         Shift+arrows or mouse drag to select; type/delete replaces selection.

use std::cmp::min;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::style::{Attribute, Print, SetAttribute};
use crossterm::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, queue};
use unicode_width::UnicodeWidthChar;

const TAB_STOP: usize = 4;
const UNDO_LIMIT: usize = 1000;
const MSG_TTL: Duration = Duration::from_secs(5);
const OSC52_MAX: usize = 1_000_000;
const HINT: &str = "^S save  ^O save as  ^F find  ^R replace  ^Z undo  ^Q quit  |  shift/mouse select";

const S_SEL: u8 = 1;
const S_MATCH: u8 = 2;
const S_CUR: u8 = 4;

static KBD_ENHANCED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Pos {
    row: usize,
    col: usize, // in chars, not bytes or display columns
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditKind {
    None,
    InsertChar,
    Backspace,
    Delete,
    Newline,
    Paste,
    Cut,
    Replace,
}

struct Snapshot {
    lines: Vec<String>,
    cursor: Pos,
}

#[derive(Clone)]
enum PromptKind {
    SaveAs,
    Find,
    Confirm(PathBuf),
    ReplaceSearch,
    ReplaceWith,
    ReplaceConfirm,
}

struct Prompt {
    kind: PromptKind,
    input: String,
    cursor: usize, // char index into input
}

struct FindState {
    matches: Vec<Pos>,
    qlen: usize,
    current: usize,
    origin_cursor: Pos,
    origin_row_off: usize,
    origin_col_off: usize,
}

struct Editor {
    lines: Vec<String>,
    filename: Option<PathBuf>,
    line_ending: &'static str,
    final_newline: bool,
    cursor: Pos,
    anchor: Option<Pos>, // selection anchor; selection = anchor..cursor
    row_off: usize,
    col_off: usize, // in display columns
    sticky_col: Option<usize>,
    screen_w: u16,
    screen_h: u16,
    dirty: bool,
    should_quit: bool,
    quit_pending: bool,
    status: String,
    status_at: Instant,
    clipboard: String,
    pending_osc52: Option<String>,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    last_edit: EditKind,
    prompt: Option<Prompt>,
    find: Option<FindState>,
    search_query: String,
    replace_with: String,
    last_click_at: Option<Instant>,
    last_click_pos: Option<Pos>,
    click_count: u32,
    wrap: bool,      // soft wrap (display only; the buffer is untouched)
    wrap_off: usize, // visual-row offset within lines[row_off] when wrapped
}

// ---------- small helpers ----------

fn char_to_byte(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map(|(i, _)| i).unwrap_or(s.len())
}

#[derive(PartialEq, Clone, Copy)]
enum CharClass {
    Ws,
    Word,
    Other,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Ws
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Other
    }
}

fn parse_content(content: &str) -> (Vec<String>, &'static str, bool) {
    let line_ending = if content.contains("\r\n") { "\r\n" } else { "\n" };
    let normalized = content.replace("\r\n", "\n");
    let final_newline = normalized.is_empty() || normalized.ends_with('\n');
    let mut ls: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    if normalized.ends_with('\n') {
        ls.pop();
    }
    if ls.is_empty() {
        ls.push(String::new());
    }
    (ls, line_ending, final_newline)
}

// Atomic save: write a temp file in the same directory, fsync, then rename over
// the target, so a crash mid-save can never leave a truncated file.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| String::from("file"));
    let tmp = dir.join(format!(".{}.cats-tmp-{}", name, std::process::id()));
    let perms = fs::metadata(&target).ok().map(|m| m.permissions());
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    if let Some(p) = perms {
        let _ = fs::set_permissions(&tmp, p);
    }
    match fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn cw(c: char, at: usize) -> usize {
    if c == '\t' {
        TAB_STOP - (at % TAB_STOP)
    } else {
        UnicodeWidthChar::width(c).unwrap_or(1)
    }
}

fn disp_col(line: &str, col: usize) -> usize {
    let mut x = 0;
    for c in line.chars().take(col) {
        x += cw(c, x);
    }
    x
}

fn col_at_disp(line: &str, target: usize) -> usize {
    let mut x = 0;
    let mut i = 0;
    for c in line.chars() {
        let w = cw(c, x);
        if x + w > target {
            return if w > 0 && target >= x + (w + 1) / 2 { i + 1 } else { i };
        }
        x += w;
        i += 1;
    }
    i
}

// Char indices where each visual row of a soft-wrapped line begins. Always
// starts with 0; a trailing empty segment is added when the line exactly fills
// its last row, so the end-of-line cursor position has a row to live on.
//
// Breaks at word boundaries: a word that would overflow moves whole to the
// next row. Spaces may hang invisibly past the right edge so continuation
// rows never start with one. A word wider than the row char-wraps.
fn wrap_segments(line: &str, tw: usize) -> Vec<usize> {
    let mut starts = vec![0usize];
    if tw == 0 {
        return starts;
    }
    let chars: Vec<char> = line.chars().collect();
    let mut x = 0usize;
    let mut i = 0usize;
    let mut seg_start = 0usize;
    let mut last_break: Option<usize> = None; // char index a new row may start at
    while i < chars.len() {
        let c = chars[i];
        let w = cw(c, x);
        if x > 0 && x + w > tw && c != ' ' {
            let bp = match last_break {
                Some(b) if b > seg_start && b <= i => b,
                _ => i, // no usable break: char-wrap mid-word
            };
            starts.push(bp);
            seg_start = bp;
            last_break = None;
            x = 0;
            i = bp; // re-measure the carried-over chars from the new row start
            continue;
        }
        if c == ' ' || c == '\t' {
            last_break = Some(i + 1);
        }
        x += w;
        i += 1;
    }
    if x >= tw {
        starts.push(chars.len());
    }
    starts
}

// Display x of `col` within the visual row that starts at char index `from`.
fn seg_x(line: &str, from: usize, col: usize) -> usize {
    let b = char_to_byte(line, from);
    let mut x = 0;
    for c in line[b..].chars().take(col.saturating_sub(from)) {
        x += cw(c, x);
    }
    x
}

fn str_width(s: &str) -> usize {
    s.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(1)).sum()
}

fn fit(s: &str, w: usize) -> String {
    let mut out = String::new();
    let mut x = 0;
    for c in s.chars() {
        let cwv = UnicodeWidthChar::width(c).unwrap_or(1);
        if x + cwv > w {
            break;
        }
        out.push(c);
        x += cwv;
    }
    out
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        s.push(T[(n >> 18 & 63) as usize] as char);
        s.push(T[(n >> 12 & 63) as usize] as char);
        s.push(if chunk.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        s.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    s
}

// System clipboard via pbcopy/pbpaste (macOS). Falls back to OSC 52 / the
// internal clipboard on systems without them.
fn system_clipboard_set(text: &str) -> bool {
    let child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            if let Some(mut si) = c.stdin.take() {
                let _ = si.write_all(text.as_bytes());
            }
            c.wait().map(|s| s.success()).unwrap_or(false)
        }
        Err(_) => false,
    }
}

fn system_clipboard_get() -> Option<String> {
    let out = Command::new("pbpaste").stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn emit_run<O: Write>(out: &mut O, st: u8, text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    queue!(out, SetAttribute(Attribute::Reset))?;
    if st & (S_SEL | S_CUR) != 0 {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    }
    if st & (S_MATCH | S_CUR) != 0 {
        queue!(out, SetAttribute(Attribute::Underlined))?;
    }
    if st & S_CUR != 0 {
        queue!(out, SetAttribute(Attribute::Bold))?;
    }
    queue!(out, Print(text))?;
    Ok(())
}

fn restore_terminal() {
    let mut out = io::stdout();
    if KBD_ENHANCED.load(Ordering::Relaxed) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, Show);
    let _ = terminal::disable_raw_mode();
}

struct TermGuard;

impl TermGuard {
    fn new() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
        if terminal::supports_keyboard_enhancement().unwrap_or(false) {
            if execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)).is_ok() {
                KBD_ENHANCED.store(true, Ordering::Relaxed);
            }
        }
        Ok(TermGuard)
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

// ---------- editor ----------

impl Editor {
    fn open(path: Option<PathBuf>) -> io::Result<Editor> {
        let mut line_ending = "\n";
        let mut final_newline = true;
        let mut lines = vec![String::new()];
        if let Some(p) = &path {
            if p.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is a directory", p.display()),
                ));
            }
            if p.exists() {
                let content = fs::read_to_string(p)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {}", p.display(), e)))?;
                let (ls, le, fin) = parse_content(&content);
                lines = ls;
                line_ending = le;
                final_newline = fin;
            }
        }
        Ok(Editor {
            lines,
            filename: path,
            line_ending,
            final_newline,
            cursor: Pos { row: 0, col: 0 },
            anchor: None,
            row_off: 0,
            col_off: 0,
            sticky_col: None,
            screen_w: 80,
            screen_h: 24,
            dirty: false,
            should_quit: false,
            quit_pending: false,
            status: String::new(),
            status_at: Instant::now(),
            clipboard: String::new(),
            pending_osc52: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit: EditKind::None,
            prompt: None,
            find: None,
            search_query: String::new(),
            replace_with: String::new(),
            last_click_at: None,
            last_click_pos: None,
            click_count: 0,
            wrap: true,
            wrap_off: 0,
        })
    }

    fn from_text(content: &str) -> Editor {
        let mut ed = Editor::open(None).expect("empty editor");
        let (ls, le, fin) = parse_content(content);
        ed.lines = ls;
        ed.line_ending = le;
        ed.final_newline = fin;
        ed.dirty = true; // exists nowhere on disk yet
        ed
    }

    fn text_rows(&self) -> usize {
        (self.screen_h as usize).saturating_sub(2)
    }

    fn gutter_w(&self) -> usize {
        self.lines.len().to_string().len() + 1
    }

    fn text_width(&self) -> usize {
        (self.screen_w as usize).saturating_sub(self.gutter_w())
    }

    // (row, segment) of the cursor in wrap mode
    fn cursor_vis(&self, tw: usize) -> (usize, usize) {
        let starts = wrap_segments(&self.lines[self.cursor.row], tw);
        let k = starts.partition_point(|&st| st <= self.cursor.col).saturating_sub(1);
        (self.cursor.row, k)
    }

    fn vis_forward(&self, mut r: usize, mut s: usize, n: usize, tw: usize) -> (usize, usize) {
        let mut h = wrap_segments(&self.lines[r], tw).len();
        for _ in 0..n {
            if s + 1 < h {
                s += 1;
            } else if r + 1 < self.lines.len() {
                r += 1;
                s = 0;
                h = wrap_segments(&self.lines[r], tw).len();
            } else {
                break;
            }
        }
        (r, s)
    }

    fn vis_backward(&self, mut r: usize, mut s: usize, n: usize, tw: usize) -> (usize, usize) {
        for _ in 0..n {
            if s > 0 {
                s -= 1;
            } else if r > 0 {
                r -= 1;
                s = wrap_segments(&self.lines[r], tw).len() - 1;
            } else {
                break;
            }
        }
        (r, s)
    }

    fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.wrap_off = 0;
        self.col_off = 0;
        self.sticky_col = None;
        self.last_edit = EditKind::None;
        self.scroll_into_view();
        self.set_status(if self.wrap {
            "Soft wrap on"
        } else {
            "Soft wrap off — long lines pan, « » mark hidden text (Ctrl+W to re-enable)"
        });
    }

    fn scroll_view(&mut self, delta: isize) {
        if self.wrap {
            let tw = self.text_width().max(1);
            let r0 = min(self.row_off, self.lines.len() - 1);
            let h0 = wrap_segments(&self.lines[r0], tw).len();
            let s0 = min(self.wrap_off, h0 - 1);
            let (r, s) = if delta < 0 {
                self.vis_backward(r0, s0, delta.unsigned_abs(), tw)
            } else {
                self.vis_forward(r0, s0, delta as usize, tw)
            };
            self.row_off = r;
            self.wrap_off = s;
        } else if delta < 0 {
            self.row_off = self.row_off.saturating_sub(delta.unsigned_abs());
        } else {
            self.row_off = min(self.row_off + delta as usize, self.lines.len().saturating_sub(1));
        }
    }

    fn line_len(&self, r: usize) -> usize {
        self.lines[r].chars().count()
    }

    fn set_status(&mut self, s: &str) {
        self.status = s.to_string();
        self.status_at = Instant::now();
    }

    fn selection(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        if a == self.cursor {
            return None;
        }
        Some(if a < self.cursor { (a, self.cursor) } else { (self.cursor, a) })
    }

    fn range_text(&self, s: Pos, e: Pos) -> String {
        if s.row == e.row {
            let l = &self.lines[s.row];
            l[char_to_byte(l, s.col)..char_to_byte(l, e.col)].to_string()
        } else {
            let mut t = String::new();
            let first = &self.lines[s.row];
            t.push_str(&first[char_to_byte(first, s.col)..]);
            for r in s.row + 1..e.row {
                t.push('\n');
                t.push_str(&self.lines[r]);
            }
            t.push('\n');
            let last = &self.lines[e.row];
            t.push_str(&last[..char_to_byte(last, e.col)]);
            t
        }
    }

    fn delete_range(&mut self, s: Pos, e: Pos) {
        if s.row == e.row {
            let b0 = char_to_byte(&self.lines[s.row], s.col);
            let b1 = char_to_byte(&self.lines[s.row], e.col);
            self.lines[s.row].replace_range(b0..b1, "");
        } else {
            let tail = {
                let el = &self.lines[e.row];
                el[char_to_byte(el, e.col)..].to_string()
            };
            let b0 = char_to_byte(&self.lines[s.row], s.col);
            self.lines[s.row].truncate(b0);
            self.lines[s.row].push_str(&tail);
            self.lines.drain(s.row + 1..=e.row);
        }
        self.cursor = s;
        self.anchor = None;
        self.dirty = true;
    }

    fn insert_text(&mut self, at: Pos, text: &str) -> Pos {
        let mut it = text.split('\n');
        let first = it.next().unwrap_or("");
        let rest: Vec<&str> = it.collect();
        let b = char_to_byte(&self.lines[at.row], at.col);
        let tail = self.lines[at.row].split_off(b);
        self.lines[at.row].push_str(first);
        let end;
        if rest.is_empty() {
            end = Pos { row: at.row, col: at.col + first.chars().count() };
            self.lines[at.row].push_str(&tail);
        } else {
            for (k, seg) in rest.iter().enumerate() {
                self.lines.insert(at.row + 1 + k, (*seg).to_string());
            }
            let lr = at.row + rest.len();
            end = Pos { row: lr, col: self.lines[lr].chars().count() };
            self.lines[lr].push_str(&tail);
        }
        self.dirty = true;
        end
    }

    // ---------- undo ----------

    fn push_undo(&mut self, kind: EditKind) {
        let coalesce = matches!(kind, EditKind::InsertChar | EditKind::Backspace | EditKind::Delete);
        if coalesce && self.last_edit == kind && !self.undo_stack.is_empty() {
            self.redo_stack.clear();
            return;
        }
        self.undo_stack.push(Snapshot { lines: self.lines.clone(), cursor: self.cursor });
        if self.undo_stack.len() > UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.last_edit = kind;
    }

    fn undo(&mut self) {
        match self.undo_stack.pop() {
            Some(snap) => {
                self.redo_stack.push(Snapshot { lines: std::mem::take(&mut self.lines), cursor: self.cursor });
                self.lines = snap.lines;
                self.cursor = snap.cursor;
                self.clamp_cursor();
                self.anchor = None;
                self.dirty = true;
                self.last_edit = EditKind::None;
                self.sticky_col = None;
                self.scroll_into_view();
                self.set_status(&format!("Undo ({} left)", self.undo_stack.len()));
            }
            None => self.set_status("Nothing to undo"),
        }
    }

    fn redo(&mut self) {
        match self.redo_stack.pop() {
            Some(snap) => {
                self.undo_stack.push(Snapshot { lines: std::mem::take(&mut self.lines), cursor: self.cursor });
                self.lines = snap.lines;
                self.cursor = snap.cursor;
                self.clamp_cursor();
                self.anchor = None;
                self.dirty = true;
                self.last_edit = EditKind::None;
                self.sticky_col = None;
                self.scroll_into_view();
                self.set_status(&format!("Redo ({} left)", self.redo_stack.len()));
            }
            None => self.set_status("Nothing to redo"),
        }
    }

    fn clamp_cursor(&mut self) {
        self.cursor.row = min(self.cursor.row, self.lines.len() - 1);
        self.cursor.col = min(self.cursor.col, self.line_len(self.cursor.row));
    }

    // ---------- editing ----------

    fn insert_char(&mut self, c: char) {
        let kind = if self.selection().is_some() { EditKind::Replace } else { EditKind::InsertChar };
        self.push_undo(kind);
        if let Some((s, e)) = self.selection() {
            self.delete_range(s, e);
        }
        let b = char_to_byte(&self.lines[self.cursor.row], self.cursor.col);
        self.lines[self.cursor.row].insert(b, c);
        self.cursor.col += 1;
        self.dirty = true;
        self.anchor = None;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    fn insert_newline(&mut self) {
        self.push_undo(EditKind::Newline);
        if let Some((s, e)) = self.selection() {
            self.delete_range(s, e);
        }
        let b = char_to_byte(&self.lines[self.cursor.row], self.cursor.col);
        let tail = self.lines[self.cursor.row].split_off(b);
        self.lines.insert(self.cursor.row + 1, tail);
        self.cursor = Pos { row: self.cursor.row + 1, col: 0 };
        self.dirty = true;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    fn backspace(&mut self) {
        if let Some((s, e)) = self.selection() {
            self.push_undo(EditKind::Replace);
            self.delete_range(s, e);
        } else if self.cursor.col > 0 {
            self.push_undo(EditKind::Backspace);
            let b0 = char_to_byte(&self.lines[self.cursor.row], self.cursor.col - 1);
            let b1 = char_to_byte(&self.lines[self.cursor.row], self.cursor.col);
            self.lines[self.cursor.row].replace_range(b0..b1, "");
            self.cursor.col -= 1;
        } else if self.cursor.row > 0 {
            self.push_undo(EditKind::Backspace);
            let cur = self.lines.remove(self.cursor.row);
            let prev = self.cursor.row - 1;
            let plen = self.line_len(prev);
            self.lines[prev].push_str(&cur);
            self.cursor = Pos { row: prev, col: plen };
        } else {
            return;
        }
        self.dirty = true;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    fn delete_forward(&mut self) {
        if let Some((s, e)) = self.selection() {
            self.push_undo(EditKind::Replace);
            self.delete_range(s, e);
        } else if self.cursor.col < self.line_len(self.cursor.row) {
            self.push_undo(EditKind::Delete);
            let b0 = char_to_byte(&self.lines[self.cursor.row], self.cursor.col);
            let b1 = char_to_byte(&self.lines[self.cursor.row], self.cursor.col + 1);
            self.lines[self.cursor.row].replace_range(b0..b1, "");
        } else if self.cursor.row + 1 < self.lines.len() {
            self.push_undo(EditKind::Delete);
            let next = self.lines.remove(self.cursor.row + 1);
            self.lines[self.cursor.row].push_str(&next);
        } else {
            return;
        }
        self.dirty = true;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    // A selection ending at column 0 of a row doesn't count that row as selected.
    fn selected_rows(&self) -> (usize, usize) {
        match self.selection() {
            Some((s, e)) => (s.row, if e.col == 0 && e.row > s.row { e.row - 1 } else { e.row }),
            None => (self.cursor.row, self.cursor.row),
        }
    }

    fn indent_lines(&mut self) {
        let (first, last) = self.selected_rows();
        self.push_undo(EditKind::Replace);
        for r in first..=last {
            self.lines[r].insert(0, '\t');
        }
        if let Some(a) = self.anchor.as_mut() {
            if a.row >= first && a.row <= last {
                a.col += 1;
            }
        }
        if self.cursor.row >= first && self.cursor.row <= last {
            self.cursor.col += 1;
        }
        self.dirty = true;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    fn dedent_lines(&mut self) {
        let (first, last) = self.selected_rows();
        // one leading tab, or up to TAB_STOP leading spaces, per line
        let mut plan: Vec<(usize, usize)> = Vec::new();
        for r in first..=last {
            let line = &self.lines[r];
            let n = if line.starts_with('\t') {
                1
            } else {
                line.chars().take_while(|c| *c == ' ').count().min(TAB_STOP)
            };
            if n > 0 {
                plan.push((r, n));
            }
        }
        if plan.is_empty() {
            return;
        }
        self.push_undo(EditKind::Replace);
        for &(r, n) in &plan {
            let b = char_to_byte(&self.lines[r], n);
            self.lines[r].replace_range(0..b, "");
            if let Some(a) = self.anchor.as_mut() {
                if a.row == r {
                    a.col = a.col.saturating_sub(n);
                }
            }
            if self.cursor.row == r {
                self.cursor.col = self.cursor.col.saturating_sub(n);
            }
        }
        self.dirty = true;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    fn insert_block(&mut self, text: &str, kind: EditKind) {
        self.push_undo(kind);
        if let Some((s, e)) = self.selection() {
            self.delete_range(s, e);
        }
        let end = self.insert_text(self.cursor, text);
        self.cursor = end;
        self.anchor = None;
        self.sticky_col = None;
        self.scroll_into_view();
    }

    // ---------- clipboard ----------

    fn copy(&mut self) {
        let (text, what) = match self.selection() {
            Some((s, e)) => (self.range_text(s, e), "selection"),
            None => (self.lines[self.cursor.row].clone() + "\n", "line"),
        };
        let n = text.chars().count();
        self.clipboard = text;
        if !system_clipboard_set(&self.clipboard) {
            self.pending_osc52 = Some(self.clipboard.clone());
        }
        self.set_status(&format!("Copied {} ({} chars)", what, n));
    }

    fn cut(&mut self) {
        if let Some((s, e)) = self.selection() {
            self.clipboard = self.range_text(s, e);
            self.push_undo(EditKind::Cut);
            self.delete_range(s, e);
        } else {
            self.clipboard = self.lines[self.cursor.row].clone() + "\n";
            self.push_undo(EditKind::Cut);
            if self.lines.len() == 1 {
                self.lines[0].clear();
            } else {
                self.lines.remove(self.cursor.row);
            }
            self.cursor.row = min(self.cursor.row, self.lines.len() - 1);
            self.cursor.col = 0;
            self.dirty = true;
        }
        if !system_clipboard_set(&self.clipboard) {
            self.pending_osc52 = Some(self.clipboard.clone());
        }
        self.sticky_col = None;
        self.scroll_into_view();
        self.set_status("Cut");
    }

    fn clipboard_text(&self) -> String {
        system_clipboard_get()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.clipboard.clone())
    }

    fn paste_clip(&mut self) {
        let text = self.clipboard_text();
        if text.is_empty() {
            self.set_status("Clipboard empty");
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_block(&text, EditKind::Paste);
    }

    // ---------- movement / selection ----------

    fn pre_extend(&mut self, shift: bool) {
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
    }

    fn after_move(&mut self) {
        self.sticky_col = None;
        self.last_edit = EditKind::None;
        self.scroll_into_view();
    }

    fn move_left_one(&mut self) {
        if self.cursor.col > 0 {
            self.cursor.col -= 1;
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
            self.cursor.col = self.line_len(self.cursor.row);
        }
    }

    fn move_right_one(&mut self) {
        if self.cursor.col < self.line_len(self.cursor.row) {
            self.cursor.col += 1;
        } else if self.cursor.row + 1 < self.lines.len() {
            self.cursor.row += 1;
            self.cursor.col = 0;
        }
    }

    fn move_word(&mut self, dir: i8) {
        use char_class as cl;
        use CharClass as Cl;
        let chars: Vec<char> = self.lines[self.cursor.row].chars().collect();
        if dir > 0 {
            let mut i = self.cursor.col;
            if i >= chars.len() {
                if self.cursor.row + 1 < self.lines.len() {
                    self.cursor.row += 1;
                    self.cursor.col = 0;
                }
                return;
            }
            while i < chars.len() && cl(chars[i]) == Cl::Ws {
                i += 1;
            }
            if i < chars.len() {
                let c0 = cl(chars[i]);
                while i < chars.len() && cl(chars[i]) == c0 {
                    i += 1;
                }
            }
            self.cursor.col = i;
        } else {
            if self.cursor.col == 0 {
                if self.cursor.row > 0 {
                    self.cursor.row -= 1;
                    self.cursor.col = self.line_len(self.cursor.row);
                }
                return;
            }
            let mut i = self.cursor.col;
            while i > 0 && cl(chars[i - 1]) == Cl::Ws {
                i -= 1;
            }
            if i > 0 {
                let c0 = cl(chars[i - 1]);
                while i > 0 && cl(chars[i - 1]) == c0 {
                    i -= 1;
                }
            }
            self.cursor.col = i;
        }
    }

    fn arrow_h(&mut self, dir: i8, shift: bool, word: bool) {
        if !shift {
            if let Some((s, e)) = self.selection() {
                self.anchor = None;
                self.cursor = if dir < 0 { s } else { e };
                if !word {
                    self.after_move();
                    return;
                }
            }
            self.anchor = None;
        } else if self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
        if word {
            self.move_word(dir);
        } else if dir < 0 {
            self.move_left_one();
        } else {
            self.move_right_one();
        }
        self.after_move();
    }

    fn arrow_v(&mut self, delta: isize, shift: bool) {
        self.pre_extend(shift);
        if self.wrap {
            // move by visual rows, like Obsidian/VS Code
            let tw = self.text_width().max(1);
            let (cr, cs) = self.cursor_vis(tw);
            let starts = wrap_segments(&self.lines[cr], tw);
            let x0 = self
                .sticky_col
                .unwrap_or_else(|| seg_x(&self.lines[cr], starts[cs], self.cursor.col));
            let (nr, ns) = if delta < 0 {
                self.vis_backward(cr, cs, delta.unsigned_abs(), tw)
            } else {
                self.vis_forward(cr, cs, delta as usize, tw)
            };
            let nstarts = wrap_segments(&self.lines[nr], tw);
            let from = nstarts[ns];
            let to = if ns + 1 < nstarts.len() { nstarts[ns + 1] } else { self.line_len(nr) };
            let b0 = char_to_byte(&self.lines[nr], from);
            let b1 = char_to_byte(&self.lines[nr], to);
            let mut col = from + col_at_disp(&self.lines[nr][b0..b1], x0);
            if ns + 1 < nstarts.len() && col >= to {
                // stay on this visual row rather than spilling onto the next
                col = to.saturating_sub(1).max(from);
            }
            self.cursor = Pos { row: nr, col: min(col, self.line_len(nr)) };
            self.sticky_col = Some(x0);
        } else {
            let rx = self.sticky_col.unwrap_or_else(|| disp_col(&self.lines[self.cursor.row], self.cursor.col));
            let nr = (self.cursor.row as isize + delta).clamp(0, (self.lines.len() - 1) as isize) as usize;
            self.cursor.row = nr;
            self.cursor.col = col_at_disp(&self.lines[nr], rx);
            self.sticky_col = Some(rx);
        }
        self.last_edit = EditKind::None;
        self.scroll_into_view();
    }

    fn move_home(&mut self, shift: bool) {
        self.pre_extend(shift);
        self.cursor.col = 0;
        self.after_move();
    }

    fn move_end(&mut self, shift: bool) {
        self.pre_extend(shift);
        self.cursor.col = self.line_len(self.cursor.row);
        self.after_move();
    }

    fn move_doc(&mut self, end: bool, shift: bool) {
        self.pre_extend(shift);
        self.cursor = if end {
            let r = self.lines.len() - 1;
            Pos { row: r, col: self.line_len(r) }
        } else {
            Pos { row: 0, col: 0 }
        };
        self.after_move();
    }

    fn select_word_at(&mut self, p: Pos) {
        let chars: Vec<char> = self.lines[p.row].chars().collect();
        if chars.is_empty() {
            self.cursor = Pos { row: p.row, col: 0 };
            self.anchor = None;
            return;
        }
        let i = min(p.col, chars.len() - 1);
        let c0 = char_class(chars[i]);
        let mut a = i;
        while a > 0 && char_class(chars[a - 1]) == c0 {
            a -= 1;
        }
        let mut b = i + 1;
        while b < chars.len() && char_class(chars[b]) == c0 {
            b += 1;
        }
        self.anchor = Some(Pos { row: p.row, col: a });
        self.cursor = Pos { row: p.row, col: b };
    }

    fn select_line_at(&mut self, row: usize) {
        self.anchor = Some(Pos { row, col: 0 });
        self.cursor = if row + 1 < self.lines.len() {
            Pos { row: row + 1, col: 0 }
        } else {
            Pos { row, col: self.line_len(row) }
        };
    }

    fn select_all(&mut self) {
        self.anchor = Some(Pos { row: 0, col: 0 });
        let r = self.lines.len() - 1;
        self.cursor = Pos { row: r, col: self.line_len(r) };
        self.last_edit = EditKind::None;
        self.scroll_into_view();
    }

    fn scroll_into_view(&mut self) {
        let tr = self.text_rows().max(1);
        let tw = self.text_width().max(1);
        if self.wrap {
            self.col_off = 0;
            self.row_off = min(self.row_off, self.lines.len() - 1);
            let ah = wrap_segments(&self.lines[self.row_off], tw).len();
            self.wrap_off = min(self.wrap_off, ah - 1);
            let (cr, cs) = self.cursor_vis(tw);
            if (cr, cs) < (self.row_off, self.wrap_off) {
                self.row_off = cr;
                self.wrap_off = cs;
                return;
            }
            let (mut r, mut s) = (self.row_off, self.wrap_off);
            for _ in 0..tr {
                if (r, s) == (cr, cs) {
                    return; // already visible
                }
                let (nr, ns) = self.vis_forward(r, s, 1, tw);
                if (nr, ns) == (r, s) {
                    break;
                }
                r = nr;
                s = ns;
            }
            let (nr, ns) = self.vis_backward(cr, cs, tr - 1, tw);
            self.row_off = nr;
            self.wrap_off = ns;
            return;
        }
        self.wrap_off = 0;
        if self.cursor.row < self.row_off {
            self.row_off = self.cursor.row;
        }
        if self.cursor.row >= self.row_off + tr {
            self.row_off = self.cursor.row + 1 - tr;
        }
        let rx = disp_col(&self.lines[self.cursor.row], self.cursor.col);
        if rx < self.col_off {
            self.col_off = rx;
        }
        if rx >= self.col_off + tw {
            self.col_off = rx + 1 - tw;
        }
    }

    fn center_cursor(&mut self) {
        let tr = self.text_rows().max(1);
        if self.wrap {
            let tw = self.text_width().max(1);
            let (cr, cs) = self.cursor_vis(tw);
            let (r, s) = self.vis_backward(cr, cs, tr / 2, tw);
            self.row_off = r;
            self.wrap_off = s;
        } else {
            self.row_off = self.cursor.row.saturating_sub(tr / 2);
        }
        self.scroll_into_view();
    }

    // ---------- file ops ----------

    fn save(&mut self) {
        let path = match &self.filename {
            Some(p) => p.clone(),
            None => {
                self.save_as();
                return;
            }
        };
        let mut data = self.lines.join(self.line_ending);
        if self.final_newline {
            data.push_str(self.line_ending);
        }
        match write_atomic(&path, data.as_bytes()) {
            Ok(()) => {
                self.dirty = false;
                self.quit_pending = false;
                self.set_status(&format!("Wrote {} lines to {}", self.lines.len(), path.display()));
            }
            Err(e) => self.set_status(&format!("Save failed: {}", e)),
        }
    }

    fn save_as(&mut self) {
        let pre = self.filename.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let cur = pre.chars().count();
        self.prompt = Some(Prompt { kind: PromptKind::SaveAs, input: pre, cursor: cur });
    }

    fn quit(&mut self) {
        if self.dirty && !self.quit_pending {
            self.quit_pending = true;
            self.set_status("Unsaved changes! Ctrl+Q again to discard, Ctrl+S to save");
        } else {
            self.should_quit = true;
        }
    }

    // ---------- find ----------

    fn find_open(&mut self) {
        self.open_search(PromptKind::Find);
    }

    fn replace_open(&mut self) {
        self.open_search(PromptKind::ReplaceSearch);
    }

    fn open_search(&mut self, kind: PromptKind) {
        let prefill = self
            .selection()
            .filter(|(s, e)| s.row == e.row)
            .map(|(s, e)| self.range_text(s, e))
            .unwrap_or_default();
        self.find = Some(FindState {
            matches: Vec::new(),
            qlen: 0,
            current: 0,
            origin_cursor: self.cursor,
            origin_row_off: self.row_off,
            origin_col_off: self.col_off,
        });
        let cur = prefill.chars().count();
        self.prompt = Some(Prompt { kind, input: prefill, cursor: cur });
        if cur > 0 {
            self.update_find();
        }
    }

    // Case-insensitive when the query is all-lowercase (smartcase).
    fn compute_matches(&self, query: &str) -> (Vec<Pos>, usize) {
        let q: Vec<char> = query.chars().collect();
        let mut out = Vec::new();
        if q.is_empty() {
            return (out, 0);
        }
        let ci = !query.chars().any(|c| c.is_uppercase());
        for (r, line) in self.lines.iter().enumerate() {
            let cs: Vec<char> = line.chars().collect();
            if cs.len() < q.len() {
                continue;
            }
            let mut i = 0;
            while i + q.len() <= cs.len() {
                let mut ok = true;
                for j in 0..q.len() {
                    let eq = if ci {
                        cs[i + j].to_lowercase().eq(q[j].to_lowercase())
                    } else {
                        cs[i + j] == q[j]
                    };
                    if !eq {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    out.push(Pos { row: r, col: i });
                    i += q.len();
                } else {
                    i += 1;
                }
            }
        }
        (out, q.len())
    }

    fn update_find(&mut self) {
        let query = match &self.prompt {
            Some(p) => p.input.clone(),
            None => return,
        };
        self.search_query = query.clone();
        let (matches, qlen) = self.compute_matches(&query);
        let action = {
            let f = match self.find.as_mut() {
                Some(f) => f,
                None => return,
            };
            f.qlen = qlen;
            f.matches = matches;
            if f.matches.is_empty() {
                Err((f.origin_cursor, f.origin_row_off, f.origin_col_off))
            } else {
                let o = f.origin_cursor;
                f.current = f.matches.iter().position(|p| *p >= o).unwrap_or(0);
                Ok(f.matches[f.current])
            }
        };
        match action {
            Ok(t) => {
                self.cursor = t;
                self.anchor = None;
                self.center_cursor();
            }
            Err((c, ro, co)) => {
                self.cursor = c;
                self.row_off = ro;
                self.col_off = co;
                self.anchor = None;
            }
        }
    }

    fn find_nav(&mut self, dir: isize) {
        let t = {
            let f = match self.find.as_mut() {
                Some(f) => f,
                None => return,
            };
            if f.matches.is_empty() {
                return;
            }
            let n = f.matches.len() as isize;
            f.current = ((f.current as isize + dir).rem_euclid(n)) as usize;
            f.matches[f.current]
        };
        self.cursor = t;
        self.anchor = None;
        self.center_cursor();
    }

    fn close_find(&mut self, accept: bool) {
        if let Some(f) = self.find.take() {
            if accept {
                if let Some(&p) = f.matches.get(f.current) {
                    self.anchor = Some(p);
                    self.cursor = Pos { row: p.row, col: p.col + f.qlen };
                    self.scroll_into_view();
                    self.set_status(&format!("Match {} of {}", f.current + 1, f.matches.len()));
                }
            } else {
                self.cursor = f.origin_cursor;
                self.row_off = f.origin_row_off;
                self.col_off = f.origin_col_off;
                self.anchor = None;
            }
        }
        self.prompt = None;
    }

    // ---------- replace ----------

    fn replace_done(&mut self, msg: &str) {
        self.find = None;
        self.prompt = None;
        self.set_status(msg);
    }

    fn replace_one(&mut self) {
        let hit = self
            .find
            .as_ref()
            .and_then(|f| f.matches.get(f.current).map(|&p| (p, f.qlen)));
        let (p, qlen) = match hit {
            Some(v) => v,
            None => {
                self.replace_done("No matches");
                return;
            }
        };
        self.push_undo(EditKind::Replace);
        self.delete_range(p, Pos { row: p.row, col: p.col + qlen });
        let rep = self.replace_with.clone();
        let end = self.insert_text(p, &rep);
        self.cursor = end;
        self.anchor = None;
        let query = self.search_query.clone();
        let (matches, ql) = self.compute_matches(&query);
        let cur = self.cursor;
        let next = {
            let f = match self.find.as_mut() {
                Some(f) => f,
                None => return,
            };
            f.matches = matches;
            f.qlen = ql;
            match f.matches.iter().position(|m| *m >= cur) {
                Some(i) => {
                    f.current = i;
                    Some(f.matches[i])
                }
                None => None,
            }
        };
        match next {
            Some(t) => {
                self.cursor = t;
                self.center_cursor();
            }
            None => self.replace_done("Replace done — no more matches"),
        }
    }

    fn replace_skip(&mut self) {
        let next = {
            let f = match self.find.as_mut() {
                Some(f) => f,
                None => return,
            };
            if f.current + 1 < f.matches.len() {
                f.current += 1;
                Some(f.matches[f.current])
            } else {
                None
            }
        };
        match next {
            Some(t) => {
                self.cursor = t;
                self.anchor = None;
                self.center_cursor();
            }
            None => self.replace_done("Replace done"),
        }
    }

    fn replace_all(&mut self) {
        let hits = match self.find.as_ref() {
            Some(f) if !f.matches.is_empty() => (f.matches.clone(), f.qlen),
            _ => {
                self.replace_done("No matches");
                return;
            }
        };
        let (matches, qlen) = hits;
        self.push_undo(EditKind::Replace);
        let rep = self.replace_with.clone();
        // back to front so earlier match positions stay valid
        for &p in matches.iter().rev() {
            self.delete_range(p, Pos { row: p.row, col: p.col + qlen });
            self.insert_text(p, &rep);
        }
        self.clamp_cursor();
        let n = matches.len();
        self.find = None;
        self.prompt = None;
        self.scroll_into_view();
        self.set_status(&format!("Replaced {} occurrence{}", n, if n == 1 { "" } else { "s" }));
    }

    // ---------- input ----------

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.handle_key(k.code, k.modifiers)
            }
            Event::Mouse(me) => self.handle_mouse(me),
            Event::Paste(s) => self.handle_paste(&s),
            Event::Resize(w, h) => {
                self.screen_w = w;
                self.screen_h = h;
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, code: KeyCode, m: KeyModifiers) {
        if self.prompt.is_some() {
            self.prompt_key(code, m);
            return;
        }
        // SUPER is the Command key, passed through by terminals that support the
        // kitty keyboard protocol (Ghostty, kitty, WezTerm, iTerm2). For letter
        // shortcuts it acts as Ctrl; for arrows it follows macOS conventions.
        let cmd = m.contains(KeyModifiers::SUPER);
        let ctrl = m.contains(KeyModifiers::CONTROL) || cmd;
        let shift = m.contains(KeyModifiers::SHIFT);
        let alt = m.contains(KeyModifiers::ALT);
        let is_quit = matches!(code, KeyCode::Char(c) if ctrl && c.to_ascii_lowercase() == 'q');
        if !is_quit {
            self.quit_pending = false;
        }
        match code {
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'q' => self.quit(),
                's' => {
                    if shift {
                        self.save_as()
                    } else {
                        self.save()
                    }
                }
                'o' => self.save_as(),
                'f' => self.find_open(),
                'r' => self.replace_open(),
                'z' => {
                    if shift {
                        self.redo()
                    } else {
                        self.undo()
                    }
                }
                'y' => self.redo(),
                'a' => self.select_all(),
                'c' => self.copy(),
                'x' => self.cut(),
                'v' => self.paste_clip(),
                'w' => self.toggle_wrap(),
                _ => {}
            },
            // macOS terminals often send Option+Left/Right as Esc-b / Esc-f
            KeyCode::Char('b') if alt => self.arrow_h(-1, shift, true),
            KeyCode::Char('f') if alt => self.arrow_h(1, shift, true),
            KeyCode::Char('z') if alt => self.toggle_wrap(),
            KeyCode::Char(c) => self.insert_char(c),
            KeyCode::Enter => self.insert_newline(),
            KeyCode::Tab if shift => self.dedent_lines(),
            KeyCode::BackTab => self.dedent_lines(),
            KeyCode::Tab => {
                if matches!(self.selection(), Some((s, e)) if s.row != e.row) {
                    self.indent_lines();
                } else {
                    self.insert_char('\t');
                }
            }
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left if cmd => self.move_home(shift),
            KeyCode::Right if cmd => self.move_end(shift),
            KeyCode::Up if cmd => self.move_doc(false, shift),
            KeyCode::Down if cmd => self.move_doc(true, shift),
            KeyCode::Left => self.arrow_h(-1, shift, ctrl || alt),
            KeyCode::Right => self.arrow_h(1, shift, ctrl || alt),
            KeyCode::Up => self.arrow_v(-1, shift),
            KeyCode::Down => self.arrow_v(1, shift),
            KeyCode::PageUp => {
                let pg = self.text_rows().max(1) as isize;
                self.arrow_v(-pg, shift);
            }
            KeyCode::PageDown => {
                let pg = self.text_rows().max(1) as isize;
                self.arrow_v(pg, shift);
            }
            KeyCode::Home => {
                if ctrl {
                    self.move_doc(false, shift)
                } else {
                    self.move_home(shift)
                }
            }
            KeyCode::End => {
                if ctrl {
                    self.move_doc(true, shift)
                } else {
                    self.move_end(shift)
                }
            }
            KeyCode::Esc => self.anchor = None,
            _ => {}
        }
    }

    fn prompt_key(&mut self, code: KeyCode, m: KeyModifiers) {
        let ctrl = m.contains(KeyModifiers::CONTROL) || m.contains(KeyModifiers::SUPER);
        let kind = self.prompt.as_ref().unwrap().kind.clone();
        if let PromptKind::Confirm(path) = kind {
            match code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.prompt = None;
                    self.filename = Some(path);
                    self.save();
                }
                _ => {
                    self.prompt = None;
                    self.set_status("Save cancelled");
                }
            }
            return;
        }
        if matches!(kind, PromptKind::ReplaceConfirm) {
            match code {
                KeyCode::Char(c) if c.to_ascii_lowercase() == 'y' => self.replace_one(),
                KeyCode::Char(c) if c.to_ascii_lowercase() == 'n' => self.replace_skip(),
                KeyCode::Char(c) if c.to_ascii_lowercase() == 'a' => self.replace_all(),
                KeyCode::Up => self.find_nav(-1),
                KeyCode::Down => self.find_nav(1),
                KeyCode::Esc | KeyCode::Enter => self.replace_done("Replace done"),
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Esc => {
                match kind {
                    PromptKind::Find | PromptKind::ReplaceSearch | PromptKind::ReplaceWith => {
                        self.close_find(false)
                    }
                    _ => {
                        self.prompt = None;
                        self.set_status("Cancelled");
                    }
                }
                return;
            }
            KeyCode::Enter => {
                match kind {
                    PromptKind::SaveAs => {
                        let input = self.prompt.as_ref().unwrap().input.trim().to_string();
                        self.prompt = None;
                        if input.is_empty() {
                            self.set_status("Save cancelled");
                            return;
                        }
                        let path = PathBuf::from(input);
                        if path.exists() && self.filename.as_ref() != Some(&path) {
                            self.prompt = Some(Prompt { kind: PromptKind::Confirm(path), input: String::new(), cursor: 0 });
                        } else {
                            self.filename = Some(path);
                            self.save();
                        }
                    }
                    PromptKind::Find => self.close_find(true),
                    PromptKind::ReplaceSearch => {
                        let has = self.find.as_ref().map(|f| !f.matches.is_empty()).unwrap_or(false);
                        if has {
                            self.prompt = Some(Prompt {
                                kind: PromptKind::ReplaceWith,
                                input: String::new(),
                                cursor: 0,
                            });
                        } else {
                            self.set_status("No matches");
                        }
                    }
                    PromptKind::ReplaceWith => {
                        self.replace_with = self.prompt.as_ref().unwrap().input.clone();
                        self.prompt = Some(Prompt {
                            kind: PromptKind::ReplaceConfirm,
                            input: String::new(),
                            cursor: 0,
                        });
                        self.find_nav(0); // recenter on the current match
                    }
                    _ => {}
                }
                return;
            }
            KeyCode::Up if matches!(kind, PromptKind::Find | PromptKind::ReplaceSearch) => {
                self.find_nav(-1);
                return;
            }
            KeyCode::Down if matches!(kind, PromptKind::Find | PromptKind::ReplaceSearch) => {
                self.find_nav(1);
                return;
            }
            _ => {}
        }
        let clip_first: String = self.clipboard_text().split('\n').next().unwrap_or("").to_string();
        let mut changed = false;
        {
            let p = self.prompt.as_mut().unwrap();
            match code {
                KeyCode::Char('v') if ctrl => {
                    if !clip_first.is_empty() {
                        let b = char_to_byte(&p.input, p.cursor);
                        p.input.insert_str(b, &clip_first);
                        p.cursor += clip_first.chars().count();
                        changed = true;
                    }
                }
                KeyCode::Char(c) if !ctrl => {
                    let b = char_to_byte(&p.input, p.cursor);
                    p.input.insert(b, c);
                    p.cursor += 1;
                    changed = true;
                }
                KeyCode::Backspace => {
                    if p.cursor > 0 {
                        let b0 = char_to_byte(&p.input, p.cursor - 1);
                        let b1 = char_to_byte(&p.input, p.cursor);
                        p.input.replace_range(b0..b1, "");
                        p.cursor -= 1;
                        changed = true;
                    }
                }
                KeyCode::Delete => {
                    if p.cursor < p.input.chars().count() {
                        let b0 = char_to_byte(&p.input, p.cursor);
                        let b1 = char_to_byte(&p.input, p.cursor + 1);
                        p.input.replace_range(b0..b1, "");
                        changed = true;
                    }
                }
                KeyCode::Left => p.cursor = p.cursor.saturating_sub(1),
                KeyCode::Right => p.cursor = min(p.cursor + 1, p.input.chars().count()),
                KeyCode::Home => p.cursor = 0,
                KeyCode::End => p.cursor = p.input.chars().count(),
                _ => {}
            }
        }
        if changed && matches!(kind, PromptKind::Find | PromptKind::ReplaceSearch) {
            self.update_find();
        }
    }

    fn pos_at(&self, x: u16, y: u16) -> Pos {
        let gut = self.gutter_w();
        let tw = self.text_width().max(1);
        if self.wrap {
            let r0 = min(self.row_off, self.lines.len() - 1);
            let h0 = wrap_segments(&self.lines[r0], tw).len();
            let s0 = min(self.wrap_off, h0 - 1);
            let (r, s) = self.vis_forward(r0, s0, y as usize, tw);
            let starts = wrap_segments(&self.lines[r], tw);
            let from = starts[s];
            let to = if s + 1 < starts.len() { starts[s + 1] } else { self.line_len(r) };
            let b0 = char_to_byte(&self.lines[r], from);
            let b1 = char_to_byte(&self.lines[r], to);
            let target = (x as usize).saturating_sub(gut);
            let col = min(from + col_at_disp(&self.lines[r][b0..b1], target), to);
            return Pos { row: r, col };
        }
        let row = min(self.row_off + y as usize, self.lines.len() - 1);
        let sx = x as usize;
        let mut target = self.col_off + sx.saturating_sub(gut);
        if self.col_off > 0 && sx <= gut {
            target = self.col_off - 1; // dragging at the left edge pans back
        } else if sx + 1 >= self.screen_w as usize {
            target = self.col_off + tw; // dragging at the right edge pans forward
        }
        Pos { row, col: col_at_disp(&self.lines[row], target) }
    }

    fn handle_mouse(&mut self, me: MouseEvent) {
        if self.prompt.is_some() {
            return;
        }
        self.quit_pending = false;
        match me.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if (me.row as usize) >= self.text_rows() {
                    return;
                }
                let p = self.pos_at(me.column, me.row);
                let quick = self.last_click_pos == Some(p)
                    && self.last_click_at.map(|t| t.elapsed() < Duration::from_millis(450)).unwrap_or(false);
                self.click_count = if quick { self.click_count % 3 + 1 } else { 1 };
                self.last_click_at = Some(Instant::now());
                self.last_click_pos = Some(p);
                self.sticky_col = None;
                self.last_edit = EditKind::None;
                match self.click_count {
                    2 => self.select_word_at(p),
                    3 => self.select_line_at(p.row),
                    _ => {
                        self.cursor = p;
                        self.anchor = Some(p);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let p = self.pos_at(me.column, me.row);
                self.cursor = p;
                self.scroll_into_view();
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.anchor == Some(self.cursor) {
                    self.anchor = None;
                }
            }
            MouseEventKind::ScrollUp => self.scroll_view(-3),
            MouseEventKind::ScrollDown => self.scroll_view(3),
            MouseEventKind::ScrollLeft => {
                if !self.wrap {
                    self.col_off = self.col_off.saturating_sub(4);
                }
            }
            MouseEventKind::ScrollRight => {
                if !self.wrap {
                    self.col_off += 4;
                }
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, s: &str) {
        let text = s.replace("\r\n", "\n").replace('\r', "\n");
        if self.prompt.is_some() {
            let kind = self.prompt.as_ref().unwrap().kind.clone();
            if matches!(kind, PromptKind::Confirm(_)) {
                return;
            }
            let first: String = text.split('\n').next().unwrap_or("").to_string();
            {
                let p = self.prompt.as_mut().unwrap();
                let b = char_to_byte(&p.input, p.cursor);
                p.input.insert_str(b, &first);
                p.cursor += first.chars().count();
            }
            if matches!(kind, PromptKind::Find) {
                self.update_find();
            }
            return;
        }
        self.insert_block(&text, EditKind::Paste);
    }

    // ---------- rendering ----------

    fn draw_line<O: Write>(&self, out: &mut O, r: usize, tw: usize, sel: Option<(Pos, Pos)>) -> io::Result<()> {
        let line = &self.lines[r];
        let sel_span = sel.and_then(|(s, e)| {
            if r < s.row || r > e.row {
                return None;
            }
            let a = if r == s.row { s.col } else { 0 };
            let b = if r == e.row { e.col } else { usize::MAX };
            Some((a, b))
        });
        let eol_sel = matches!(sel_span, Some((_, b)) if b == usize::MAX);
        let mut fspans: Vec<(usize, usize, bool)> = Vec::new();
        if let Some(f) = &self.find {
            let start = f.matches.partition_point(|p| p.row < r);
            let mut k = start;
            while k < f.matches.len() && f.matches[k].row == r {
                fspans.push((f.matches[k].col, f.matches[k].col + f.qlen, k == f.current));
                k += 1;
            }
        }
        let mut style: u8 = 0;
        let mut run = String::new();
        let mut x = 0usize; // display column within the full line
        let mut emitted = 0usize; // display columns written to screen
        for (i, c) in line.chars().enumerate() {
            let cwv = cw(c, x);
            if (cwv == 0 && x <= self.col_off) || (cwv > 0 && x + cwv <= self.col_off) {
                x += cwv;
                continue;
            }
            if emitted >= tw {
                break;
            }
            let mut st = 0u8;
            if let Some((a, b)) = sel_span {
                if i >= a && i < b {
                    st |= S_SEL;
                }
            }
            for &(a, b, cur) in &fspans {
                if i >= a && i < b {
                    st |= if cur { S_CUR } else { S_MATCH };
                }
            }
            if st != style {
                emit_run(out, style, &run)?;
                run.clear();
                style = st;
            }
            if cwv == 0 {
                run.push(c);
            } else if x < self.col_off {
                // wide char / tab straddling the left edge: pad with spaces
                let vis = min(x + cwv - self.col_off, tw - emitted);
                for _ in 0..vis {
                    run.push(' ');
                }
                emitted += vis;
            } else if emitted + cwv > tw {
                for _ in 0..(tw - emitted) {
                    run.push(' ');
                }
                emitted = tw;
            } else if c == '\t' {
                for _ in 0..cwv {
                    run.push(' ');
                }
                emitted += cwv;
            } else if (c as u32) < 0x20 || c == '\u{7f}' {
                run.push('?');
                emitted += 1;
            } else {
                run.push(c);
                emitted += cwv;
            }
            x += cwv;
        }
        emit_run(out, style, &run)?;
        if eol_sel && emitted < tw {
            emit_run(out, S_SEL, " ")?;
        }
        Ok(())
    }

    // Draw chars [from, to) of a logical line as one wrapped visual row.
    fn draw_segment<O: Write>(
        &self,
        out: &mut O,
        r: usize,
        from: usize,
        to: usize,
        is_last: bool,
        tw: usize,
        sel: Option<(Pos, Pos)>,
    ) -> io::Result<()> {
        let line = &self.lines[r];
        let sel_span = sel.and_then(|(s, e)| {
            if r < s.row || r > e.row {
                return None;
            }
            let a = if r == s.row { s.col } else { 0 };
            let b = if r == e.row { e.col } else { usize::MAX };
            Some((a, b))
        });
        let eol_sel = matches!(sel_span, Some((_, b)) if b == usize::MAX);
        let mut fspans: Vec<(usize, usize, bool)> = Vec::new();
        if let Some(f) = &self.find {
            let start = f.matches.partition_point(|p| p.row < r);
            let mut k = start;
            while k < f.matches.len() && f.matches[k].row == r {
                fspans.push((f.matches[k].col, f.matches[k].col + f.qlen, k == f.current));
                k += 1;
            }
        }
        let b0 = char_to_byte(line, from);
        let b1 = char_to_byte(line, to);
        let mut style: u8 = 0;
        let mut run = String::new();
        let mut x = 0usize;
        for (off, c) in line[b0..b1].chars().enumerate() {
            if x >= tw {
                break; // hanging spaces clip at the edge
            }
            let i = from + off;
            let cwv = cw(c, x);
            let mut st = 0u8;
            if let Some((a, b)) = sel_span {
                if i >= a && i < b {
                    st |= S_SEL;
                }
            }
            for &(a, b, cur) in &fspans {
                if i >= a && i < b {
                    st |= if cur { S_CUR } else { S_MATCH };
                }
            }
            if st != style {
                emit_run(out, style, &run)?;
                run.clear();
                style = st;
            }
            if cwv == 0 {
                run.push(c);
            } else if c == '\t' {
                for _ in 0..cwv {
                    run.push(' ');
                }
            } else if (c as u32) < 0x20 || c == '\u{7f}' {
                run.push('?');
            } else {
                run.push(c);
            }
            x += cwv;
        }
        emit_run(out, style, &run)?;
        if is_last && eol_sel && x < tw {
            emit_run(out, S_SEL, " ")?;
        }
        Ok(())
    }

    fn render<O: Write>(&mut self, out: &mut O) -> io::Result<()> {
        let w = self.screen_w as usize;
        let h = self.screen_h as usize;
        if w == 0 || h < 2 {
            return Ok(());
        }
        let tr = self.text_rows();
        let gut = self.gutter_w();
        let tw = w.saturating_sub(gut);
        self.row_off = min(self.row_off, self.lines.len().saturating_sub(1));
        queue!(out, Hide)?;
        if let Some(t) = self.pending_osc52.take() {
            if !t.is_empty() && t.len() <= OSC52_MAX {
                write!(out, "\x1b]52;c;{}\x07", b64(t.as_bytes()))?;
            }
        }
        let sel = self.selection();
        let mut text_cursor: Option<(u16, u16)> = None;
        if self.wrap {
            self.col_off = 0;
            let wtw = tw.max(1);
            let mut r = self.row_off;
            let mut starts = wrap_segments(&self.lines[r], wtw);
            self.wrap_off = min(self.wrap_off, starts.len() - 1);
            let mut s = self.wrap_off;
            let (ccr, ccs) = self.cursor_vis(wtw);
            let mut done = false;
            for i in 0..tr {
                queue!(out, MoveTo(0, i as u16), SetAttribute(Attribute::Reset))?;
                if !done {
                    if s == 0 {
                        let num = format!("{:>width$} ", r + 1, width = gut.saturating_sub(1));
                        if r == self.cursor.row {
                            queue!(out, Print(num))?;
                        } else {
                            queue!(out, SetAttribute(Attribute::Dim), Print(num), SetAttribute(Attribute::Reset))?;
                        }
                    } else {
                        queue!(out, Print(" ".repeat(gut)))?;
                    }
                    let from = starts[s];
                    let to = if s + 1 < starts.len() { starts[s + 1] } else { self.line_len(r) };
                    if tw > 0 {
                        self.draw_segment(out, r, from, to, s + 1 == starts.len(), tw, sel)?;
                    }
                    if r == ccr && s == ccs {
                        let x = seg_x(&self.lines[r], from, self.cursor.col);
                        text_cursor = Some(((gut + x) as u16, i as u16));
                    }
                    if s + 1 < starts.len() {
                        s += 1;
                    } else if r + 1 < self.lines.len() {
                        r += 1;
                        s = 0;
                        starts = wrap_segments(&self.lines[r], wtw);
                    } else {
                        done = true;
                    }
                }
                queue!(out, SetAttribute(Attribute::Reset), Clear(ClearType::UntilNewLine))?;
            }
        } else {
            self.wrap_off = 0;
            for i in 0..tr {
                let r = self.row_off + i;
                queue!(out, MoveTo(0, i as u16), SetAttribute(Attribute::Reset))?;
                if r < self.lines.len() {
                    let num = format!("{:>width$} ", r + 1, width = gut.saturating_sub(1));
                    if r == self.cursor.row {
                        queue!(out, Print(num))?;
                    } else {
                        queue!(out, SetAttribute(Attribute::Dim), Print(num), SetAttribute(Attribute::Reset))?;
                    }
                    if tw > 0 {
                        self.draw_line(out, r, tw, sel)?;
                    }
                }
                queue!(out, SetAttribute(Attribute::Reset), Clear(ClearType::UntilNewLine))?;
                // « » markers: text hidden beyond the pan edges
                if r < self.lines.len() && tw > 0 {
                    let lw = disp_col(&self.lines[r], self.line_len(r));
                    if self.col_off > 0 && lw > 0 {
                        queue!(out, MoveTo(gut as u16, i as u16), SetAttribute(Attribute::Dim), Print("«"), SetAttribute(Attribute::Reset))?;
                    }
                    if lw > self.col_off + tw {
                        queue!(out, MoveTo((w - 1) as u16, i as u16), SetAttribute(Attribute::Dim), Print("»"), SetAttribute(Attribute::Reset))?;
                    }
                }
            }
            let rx = disp_col(&self.lines[self.cursor.row], self.cursor.col);
            if self.cursor.row >= self.row_off
                && self.cursor.row < self.row_off + tr
                && rx >= self.col_off
                && rx < self.col_off + tw.max(1)
            {
                text_cursor = Some(((gut + rx - self.col_off) as u16, (self.cursor.row - self.row_off) as u16));
            }
        }
        // status bar
        let name = self
            .filename
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| String::from("[no name]"));
        let left = format!(" cats  {}{}", name, if self.dirty { " *" } else { "" });
        let right = format!(" Ln {}, Col {}  {}L ", self.cursor.row + 1, self.cursor.col + 1, self.lines.len());
        let rw = str_width(&right);
        let bar = if rw + 1 >= w {
            let l = fit(&left, w);
            let pad = w.saturating_sub(str_width(&l));
            format!("{}{}", l, " ".repeat(pad))
        } else {
            let l = fit(&left, w - rw);
            let pad = w - rw - str_width(&l);
            format!("{}{}{}", l, " ".repeat(pad), right)
        };
        queue!(
            out,
            MoveTo(0, (h - 2) as u16),
            SetAttribute(Attribute::Reset),
            SetAttribute(Attribute::Reverse),
            Print(bar),
            SetAttribute(Attribute::Reset)
        )?;
        // message / prompt row
        let mut prompt_cursor_x: Option<usize> = None;
        queue!(out, MoveTo(0, (h - 1) as u16), SetAttribute(Attribute::Reset), Clear(ClearType::UntilNewLine))?;
        if let Some(p) = &self.prompt {
            let prefix = match &p.kind {
                PromptKind::SaveAs => String::from("Save as: "),
                PromptKind::Find | PromptKind::ReplaceSearch => {
                    let label = if matches!(p.kind, PromptKind::Find) { "Find" } else { "Replace" };
                    let (n, cur) = self.find.as_ref().map(|f| (f.matches.len(), f.current)).unwrap_or((0, 0));
                    if p.input.is_empty() {
                        format!("{}: ", label)
                    } else if n == 0 {
                        format!("{} (no matches): ", label)
                    } else {
                        format!("{} ({}/{}): ", label, cur + 1, n)
                    }
                }
                PromptKind::ReplaceWith => String::from("Replace with: "),
                PromptKind::ReplaceConfirm => {
                    let (n, cur) = self.find.as_ref().map(|f| (f.matches.len(), f.current)).unwrap_or((0, 0));
                    format!("Replace? y = yes  n = skip  a = all  Esc = done  ({}/{})", min(cur + 1, n), n)
                }
                PromptKind::Confirm(path) => format!("Overwrite {}? (Enter = yes, Esc = no)", path.display()),
            };
            queue!(out, Print(fit(&format!("{}{}", prefix, p.input), w)))?;
            if !matches!(p.kind, PromptKind::Confirm(_) | PromptKind::ReplaceConfirm) {
                let before: String = p.input.chars().take(p.cursor).collect();
                let cx = str_width(&prefix) + str_width(&before);
                prompt_cursor_x = Some(min(cx, w.saturating_sub(1)));
            }
        } else if !self.status.is_empty() && self.status_at.elapsed() < MSG_TTL {
            queue!(out, Print(fit(&self.status, w)))?;
        } else {
            queue!(out, SetAttribute(Attribute::Dim), Print(fit(HINT, w)), SetAttribute(Attribute::Reset))?;
        }
        // place the terminal cursor
        if let Some(x) = prompt_cursor_x {
            queue!(out, MoveTo(x as u16, (h - 1) as u16), Show)?;
        } else if self.prompt.is_none() {
            if let Some((cx, cy)) = text_cursor {
                queue!(out, MoveTo(cx, cy), Show)?;
            }
        }
        out.flush()
    }
}

// ---------- entry ----------

fn run(mut ed: Editor) -> io::Result<()> {
    let _guard = TermGuard::new()?;
    let (w, h) = terminal::size()?;
    ed.screen_w = w;
    ed.screen_h = h;
    let mut out = io::BufWriter::new(io::stdout());
    while !ed.should_quit {
        ed.render(&mut out)?;
        if event::poll(Duration::from_millis(200))? {
            // drain the whole burst (fast typing, drags, paste) before redrawing
            loop {
                ed.handle_event(event::read()?);
                if ed.should_quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
    }
    Ok(())
}

const LOGO: &str = r" ______     ______     ______   ______
/\  ___\   /\  __ \   /\__  _\ /\  ___\
\ \ \____  \ \  __ \  \/_/\ \/ \ \___  \
 \ \_____\  \ \_\ \_\    \ \_\  \/\_____\
  \/_____/   \/_/\/_/     \/_/   \/_____/";

const USAGE: &str = "cats — a minimalist terminal text editor
made by zizkill, Jul 2026

usage: cats [FILE]
       cmd | cats [-]    edit piped input, then Ctrl+S to save it somewhere

keys:
  Ctrl+S  save          Ctrl+O  save as
  Ctrl+F  find          Ctrl+R  find & replace
  Ctrl+Q  quit          Ctrl+A  select all
  Ctrl+Z  undo          Ctrl+Y  redo
  Ctrl+C  copy          Ctrl+X  cut          Ctrl+V  paste
  Tab / Shift+Tab       indent / dedent selected lines
  Ctrl+W  toggle soft wrap (also Alt+Z); wrap is on by default
  Esc     clear selection

  Shift+arrows or mouse drag to select; type or delete over a selection.
  Double-click selects a word, triple-click a line. Saves are atomic.
  Ctrl/Alt+arrows move by word. Home/End, PageUp/PageDown, Ctrl+Home/End.
  In find: type to search, Up/Down to cycle matches, Enter keep, Esc cancel.
  In replace: y replaces, n skips, a replaces all, Esc finishes.";

fn main() {
    let mut file: Option<PathBuf> = None;
    let mut read_stdin = false;
    for a in env::args().skip(1) {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{}\n\n{}", LOGO, USAGE);
                return;
            }
            "-V" | "--version" => {
                println!("{}\n\ncats {} — made by zizkill, Jul 2026", LOGO, env!("CARGO_PKG_VERSION"));
                return;
            }
            "-" => read_stdin = true,
            _ => {
                if file.is_none() {
                    file = Some(PathBuf::from(a));
                }
            }
        }
    }
    let ed = if read_stdin || (file.is_none() && !io::stdin().is_terminal()) {
        let mut content = String::new();
        if let Err(e) = io::stdin().read_to_string(&mut content) {
            eprintln!("cats: stdin: {}", e);
            std::process::exit(1);
        }
        let mut e = Editor::from_text(&content);
        e.filename = file; // `cmd | cats - out.txt` sets the save target
        e.set_status("Editing piped input — Ctrl+S to save");
        e
    } else {
        match Editor::open(file) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("cats: {}", err);
                std::process::exit(1);
            }
        }
    };
    std::panic::set_hook(Box::new(|info| {
        restore_terminal();
        eprintln!("{}", info);
    }));
    if let Err(err) = run(ed) {
        restore_terminal();
        eprintln!("cats: {}", err);
        std::process::exit(1);
    }
}

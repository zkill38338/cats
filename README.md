# cats

A minimalist, brutalist terminal text editor. Open a file the way you'd `cat` it — but edit it.

```
cats file.txt
```

One file of Rust. No config, no plugins, no modes. It opens instantly, edits like a
modern editor, and gets out of the way.

## Install

```
curl -fsSL https://raw.githubusercontent.com/zkill38338/cats/main/install.sh | sh
```

Downloads the right prebuilt binary for your platform (macOS arm64/x86_64,
Linux x86_64/arm64) from the latest release. No dependencies. Or build from
source — see below.

## Keys

| Key | Action |
| --- | --- |
| `Ctrl+S` | Save |
| `Ctrl+O` (or `Ctrl+Shift+S`) | Save as |
| `Ctrl+F` | Find (incremental; `Up`/`Down` cycle matches, `Enter` keep, `Esc` cancel) |
| `Ctrl+R` | Find & replace (`y` replace, `n` skip, `a` all, `Esc` done) |
| `Ctrl+Q` | Quit (asks once if unsaved) |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo |
| `Ctrl+C` / `Ctrl+X` / `Ctrl+V` | Copy / cut / paste (no selection = whole line) |
| `Ctrl+A` | Select all |
| `Tab` / `Shift+Tab` | Indent / dedent the selected lines |
| `Ctrl+W` (or `Alt+Z`) | Toggle soft wrap (on by default) |
| `Shift+arrows`, mouse drag | Select text (multi-line); type or delete over it |
| `Ctrl/Alt+arrows` | Move by word |
| `Home` / `End`, `PageUp` / `PageDown`, `Ctrl+Home` / `Ctrl+End` | Jump around |

In terminals that pass the Command key through to programs (Ghostty, kitty,
WezTerm, iTerm2 — not Terminal.app), ⌘ works as an alias for Ctrl on every
shortcut, and ⌘+arrows follow macOS conventions (line start/end, top/bottom).

Mouse: click to place the cursor, drag to select, double-click to select a
word, triple-click to select a line, wheel to scroll.
Copy/cut/paste use the real system clipboard on macOS (via pbcopy/pbpaste),
so Ctrl+C in cats pastes anywhere, and text copied in any app pastes in with
Ctrl+V — in any terminal, including Terminal.app. On other systems it falls
back to OSC 52 plus an internal clipboard.

Long lines soft-wrap onto the rows below at word boundaries by default —
display only, the file is never modified. `Ctrl+W` switches to panning mode, where dim `«` `»` markers
show when text extends past the screen edges and dragging a selection against
an edge scrolls sideways.

Pipe into it like the name suggests: `curl example.com | cats` (or `cats -`)
opens the piped text in the editor; `Ctrl+S` asks where to save it.

Saves are atomic — cats writes a temp file, fsyncs, and renames it over the
original, so a crash or full disk can never leave you with a half-written file.
File permissions and line endings (LF/CRLF) are preserved.

Supertest.

## Build

```
cargo build --release
cp target/release/cats /usr/local/bin/   # or anywhere on your PATH
```

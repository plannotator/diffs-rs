# Embedding the diff engine

`diffs_rs::engine::Engine` owns one review, its view state, source storage, and background workers.
The `diffs` binary and [`examples/embedded_viewer.rs`](../examples/embedded_viewer.rs) use this same implementation.
The API is pre-1.0 and can change between minor versions.

## Dependency setup

The host must use Ratatui 0.30.

```toml
[dependencies]
diffs-rs = { version = "0.2", default-features = false }
ratatui = { version = "0.30.2", default-features = false, features = ["crossterm"] }
```

The default `dev-tty` feature makes Crossterm read keyboard input from `/dev/tty`, which the standalone viewer needs when a patch arrives on stdin.
Crossterm features are shared by the whole build, so a host that reads its own input should use `default-features = false`.
Enable the `clipboard` feature only if the host wants the native macOS clipboard.
Diagnostic crate features are not required for embedding.

The patched syntax engine comes from the forked crates `diffs-syntect`, `diffs-fancy-regex` and `diffs-two-face`. They are ordinary dependencies of `diffs-rs`, so the host needs no `[patch]` section.
Their library names stay `syntect`, `fancy_regex` and `two_face`. A host that also depends on upstream Syntect gets a second, separate copy whose types do not interoperate with the fork's.
Do not substitute upstream Syntect, Fancy Regex or two-face to make dependency resolution succeed.
The Git patch parser is the stock `libgit2-sys` crate with its bundled libgit2. The build fails if `LIBGIT2_NO_VENDOR` asks it to link a system libgit2.

## Ownership

The host owns the terminal, raw mode, alternate screen, mouse capture, signal handling, keyboard reader, outer layout, and application quit behavior.
The engine never reads the global keyboard, changes terminal modes, writes terminal output directly, or exits the process.
Only the host should read Crossterm input in the process.

Open with `Engine::open(input, options, wake_sender)`.
`Input` accepts a patch path, an owned file stream with a label, or the existing `LocalInput` file-pair or pinned-Git comparison.
Opening starts background work. Inspect `status()` as input arrives; successful `open()` does not mean the input has been parsed or verified.
Commands issued before the first file arrives return `InputEffect::Ignored`.

`Input::Stream` reads from the file's current offset and takes exclusive control of its shared read cursor and status flags until close.
Caller-held duplicates must not read, seek, or change those flags concurrently.
The patch reader temporarily enables nonblocking input and restores the original nonblocking bit when it finishes or closes.
It supports cancellation while waiting for a FIFO writer, an idle stream, or an incomplete line.
The safe descriptor-set implementation rejects descriptors at or above `FD_SETSIZE` before changing flags.
This is a Unix implementation. macOS arm64 is the most tested system; Linux runs in CI.
On Windows the library builds and the reader reads without changing any flags: a read blocks until
bytes arrive or the input ends, and cancellation is checked between reads.
So if a stream's writer is idle, cancelling, `Engine::close`, and dropping the engine all wait until that writer sends bytes or closes the stream.

## Host loop

Use a bounded `std::sync::mpsc::sync_channel(1)` for wake notifications.
Each notification is a hint that work may be ready, not one notification per reply.
The example implements this order:

1. Clear the pending wake token before draining work.
2. Call `engine.poll()`. Each call drains a bounded number of replies so the host can handle input.
3. Redraw when `engine.needs_draw()` or the host's layout/focus has changed.
4. Call `engine.draw(frame, viewer_area)` inside the host's Ratatui draw closure. Propagate both backend and engine draw errors. After successful terminal output, call `engine.after_draw()` before processing further input or replies. This starts visible work after the text frame has been written and completes redraw bookkeeping.
5. Handle host commands first, then route viewer events or commands.
6. Wait for host input, a wake notification, or a bounded periodic tick.

The example uses a 100 ms maximum idle tick because progressive file publication also has a redraw deadline.
A host that waits only for wake tokens can miss that deadline after clearing a token early.
Continue polling and drawing when the viewer lacks keyboard focus; otherwise colors and source readiness cannot become visible.

The draw rectangle is intersected with the frame. Engine drawing does not change cells outside that intersection.
The supplied rectangle controls reflow. Terminal resize events request a redraw but do not replace the pane dimensions with the full terminal dimensions.
Supply the current rectangle on every draw, including when a pane moves without changing size.

### Without chrome

By default the engine draws a label row at the top of its rectangle, a footer with status and key hints at the bottom, and a help overlay on `?`.
Set `Options { chrome: false, .. }` when the host owns those rows:

- The diff, its file headers and the Files sidebar fill the whole rectangle. The rectangle needs at least 40 columns × 8 rows instead of 40 × 10.
- `Command::Help` and the `?` key are ignored, so the help overlay never opens.
- `draw_with_controls` ignores its `ReadingControls`; the host shows its own hints and notices.
- The loading, failure and too-small placeholders name no keys.

Read the state the footer would have shown from `status()`: `loading`, `coloring`, `preparing_source`, `source_failed` and `error`, and `files` for the count.
The review label, layout and theme are the host's own inputs and `options()`.
`chrome` is fixed for the engine's lifetime, and `replace()` keeps it.

### Terminal background

By default the engine paints its whole rectangle with the theme's background (#0a0a0a dark, #ffffff light) and its own text color.
A host whose other screens use the terminal's own colors can call `engine.set_terminal_background(true)?`:

- Empty rows, plain context lines, gaps, metadata and "no newline" rows, file headers, the Files sidebar, and with chrome the label row, footer and help draw with `Color::Reset` as background.
- Plain text, including syntax tokens the theme leaves uncolored, uses the terminal's default foreground. Other syntax colors stay.
- Added and deleted lines, changed words, hunk headers, the empty half of a split row, and the Files keyboard cursor row keep explicit colors. They come from the palette of `Options::appearance`, so set the appearance that matches the terminal: `Dark` for a dark terminal, `Light` for a light one.
- The engine cannot know the terminal's exact background, so those colors are mixed for it: hunk headers are stronger than on the theme's own background, and the dark tints start from a slightly lighter base than #0a0a0a, so they read on black, #1e1e1e or a blue-grey alike.
- Gutter markers, the cursor and selection indicators, and the search match keep their own colors and underlines.

It is off by default. It can be set before the first file arrives, stays set across `replace()`, and follows the `t` theme toggle.
It is a method rather than an `Options` field so that adding it does not break hosts that build `Options` without `..Options::default()`.

### Theme files

`engine.set_theme(Some(CustomTheme::from_json(&json)?))?` colors the diff and its syntax with a VS Code or Shiki theme file (its `colors` and `tokenColors`) instead of the built-in Pierre theme; `set_theme(None)` goes back to it.
The file must be plain JSON: VS Code's comments and trailing commas are not supported.

`set_theme` does not change the appearance. Set `Options::appearance` from `theme.appearance()` when it is `Some`: it reads the theme's `type` (`dark`, `hc` and `hcDark` are dark; `light` and `hcLight` are light) and is `None` when the type is missing or unknown.

- The diff's colors come from the keys Pierre's come from (`editor.background`, `editor.foreground`, `gitDecoration.*`, `editorLineNumber.foreground`, `sideBar.background`, `terminal.ansiBlue` / `ansiMagenta`). Many themes leave out the Git ones, so added and deleted lines fall back to `editorGutter.addedBackground` / `deletedBackground`, then `terminal.ansiGreen` / `ansiRed`, and the accent to `editorGutter.modifiedBackground`, then `terminal.ansiBlue`. Colors a theme has none of come from the built-in theme, and short colors such as `#fff` count.
- Added and deleted lines are tinted from those colors, as with Pierre; the theme's `diffEditor.*` backgrounds are not read. A color counts for added lines only when it is green, cyan or blue (LCh hue 95° to 305°), and for deleted lines only when it is orange, red, pink or magenta (320° to 77°). Grays count as neither, and so do the hues between those ranges (77° to 95°, golden yellows; 305° to 320°, violets), so a theme whose Git color is white, gray or a golden text color uses the next key, while a theme for color blindness keeps its blue and orange. Pale yellows and blue violets fall inside the added range and are used as given. When the color is close to the theme's background, the tint is mixed further, so changed lines stand out about as much as with Pierre.
- A color with alpha (`#rrggbbaa`, `#rgba`) is drawn blended over `editor.background`, as in VS Code, except the added and deleted colors: their alpha is ignored, both where they tint changed lines and where they are drawn as text (the `+` and `−` signs, file statuses, change counts and sidebar badges). `sideBar.background` is used only when it is about as light as `editor.background`, because the header's text is the editor's.
- `from_json` fails only when the file is not JSON (VS Code's comments and trailing commas included) or has no `colors` object, and its message says which. Token entries it can't read are left out. So is an entry that would take the scope atoms (the dot-separated parts of scope names) that theme files have added past 8,192 for the whole process: the highlighter keeps every atom it reads in one table of 65,533 that it shares with the grammars, and panics when a grammar can't add to it. The 65 Shiki themes use 760 atoms together.
- `Options::appearance` still sets how strongly the tints are mixed and which built-in palette fills the colors a theme lacks, so set the one that matches the theme's `type`. The `t` toggle switches it while the theme stays.
- It works with the terminal background on or off, can be set before the first file arrives, and stays set across `replace()`. Lines colored with the previous theme are colored again.
- It is a method for the same reason as the terminal background: `Options` stays as it is.

### Horizontal scrolling

Without wrapping, a line wider than its pane is clipped at the right, and only `Command::Left` and `Command::Right` scroll it sideways.
`reveal`, `select_range` and a search jump scroll to show what they point at, the start of the line or the match, only when it is out of view.
Nothing else moves the view sideways: a resize, a layout, ratio, tab-width, line-number, wrapping or whitespace change, or expanding context keeps the horizontal scroll.
The scroll is only lowered, when the frame is drawn, if the lines shown no longer reach it.
A host that never sends `Left` or `Right` therefore always shows lines from their first column, wherever the person clicked before.

Turning wrapping on keeps the cursor's source line on its screen row, on the part that holds the text the cursor was on.
Turning it off keeps the top row at the top, on its first screen row, and the cursor on its row; turning it straight back on returns to the wrapped view it left.
Near the end of the diff, a reflow or turning wrapping off adds no empty rows under the last row: if there were none, the top is raised to the last full page when needed.

A host that scrolls sideways itself can call `engine.set_keep_text_in_view(true)`, as the standalone viewer does.
A reflow then scrolls to keep the text last clicked, or the first column shown on the cursor's line, in view, and turning wrapping off keeps the cursor's line on its screen row instead of the top row.
It can be set before the first file arrives and stays set across `replace()`.

### Layout and the line between the sides

`Options::layout` picks the layout the review opens with, and `set_layout(layout)` changes it later:
`Split`, `Unified`, or `Auto`, which splits a pane 120 columns wide or wider.
It keeps the source line under the cursor on its screen row, as `Command::ToggleLayout` does, and `options().layout` reports it.

A split row shares its width between the old side, left of a one-cell line, and the new side.
`set_split_ratio(SplitRatio::from_permille(old))` gives the old side `old` thousandths of the width beside the line, from `SplitRatio::MIN` (100) to `SplitRatio::MAX` (900); the new side takes the rest.
The default, `SplitRatio::EVEN`, draws exactly as before, so a host that never calls it sees no change.

- Each side keeps at least `SplitRatio::MIN_SIDE_WIDTH` (20) cells, its gutter included. A pane too narrow for two such sides is split evenly.
- `split_ratio()` returns the ratio as it was set. A narrow pane draws the line nearer the middle without changing it, and draws the ratio again when it widens.
- The source line under the cursor keeps its screen row. Wrapped rows are measured again at the new widths, and horizontal scrolling reaches the end of the widest line on either side.
- Clicks and `row_at` take the side the line divides: a cell left of the line is old, right of it new, and the line itself counts toward the narrower side, or toward the new side when both are as wide.
- It can be set before the first file arrives or while the diff is unified, and stays set across `replace()`.

To let the person drag the line, find it with `split_line()`: its screen column in the last frame, or `None` before the first draw, while unified, and while the pane is too small.
It is drawn on rows of code; headings, hunk headings and gaps run across it.
While the pointer moves, set `split_ratio_at(column)`, the ratio that draws the line at that column, or as near as the limits allow.
A ratio is kept in thousandths, so on a row wider than about a thousand cells some columns cannot hold the line; the ratio then draws it at the nearest column that can.
It answers from the last frame's pane, so a burst of drag events before the next frame ends where the last event points.

```rust,ignore
// A press on the line starts a drag; each drag event moves it.
if engine.split_line() == Some(mouse.column) {
    dragging = true;
} else if dragging {
    if let Some(ratio) = engine.split_ratio_at(mouse.column) {
        engine.set_split_ratio(ratio)?;
    }
}
```

### Tabs, changed text and whitespace

Three settings change how the diff is drawn while the review is open.
Each has a getter, can be set before the first file arrives, and stays set across `replace()`.
At their defaults the engine draws exactly as before, so a host that never calls them sees no change.

`set_tab_width(TabWidth::new(cells))` draws a tab up to the next multiple of `cells`, from `TabWidth::MIN` (1) to `TabWidth::MAX` (16); `TabWidth::new` keeps a value between them.
The default is `TabWidth::DEFAULT` (4).
It applies wherever code is measured or drawn, on both sides of a split row: wrapping, horizontal scrolling, clicks and `row_at`, changed-word emphasis and search matches.
The source line under the cursor keeps its screen row, as when the pane is resized.

`set_inline_changes(mode)` chooses how the changed text inside a replaced line is emphasized.
The names follow `lineDiffType` in Pierre's `@pierre/diffs`:

- `InlineChanges::Word`, the default: changed words, numbers and punctuation.
- `InlineChanges::WordAlt`: as `Word`, and two changes with only one unchanged character between them, such as the space in `old value` → `new thing`, are emphasized as one. This is Pierre's default.
- `InlineChanges::Char`: changed characters, one grapheme at a time. A pair in which either line has more than 1,000 characters is compared by word.
- `InlineChanges::None`: no emphasis; the line backgrounds still mark the change.

Nothing moves. The emphasis of the visible lines is computed again on the worker thread, as after a theme change.

`set_whitespace(whitespace)` hides changes that only touch whitespace:

- `Whitespace::Show`, the default: every change, as the patch has it.
- `Whitespace::IgnoreChange`, as `git diff -b`: a change in the amount of whitespace, and whitespace at the end of a line, are hidden. Whitespace added where there was none, as in `a+b` → `a + b`, still shows.
- `Whitespace::IgnoreAll`, as `git diff -w` and GitHub's "Hide whitespace": lines that are equal once all whitespace is removed match.

The engine reads the patch, not the two files.
In each block of removed and added lines it pairs a removed line with an added line that matches, keeping the order of both sides and pairing as many lines as it can.
A pair is drawn as an unchanged line, with both line numbers and no sign, background or emphasis; unified, it shows the new text, as Git does.
A hunk whose every change is such a pair shows only its heading, followed by `· whitespace only`.

What it does not do, compared with running `git diff -w` on the files:

- A removed or added line with no partner in its block, blank lines included, stays a change.
- Lines are paired only inside one block of changes. A line moved across unchanged lines, or into another hunk, still shows as removed and added.
- A hunk with a real change keeps all of its lines and its context; Git would recount the context around what is left.
- Files stay as the patch has them: a file whose only changes are whitespace keeps its heading, and the added and removed counts do not change.
- The lines of a hidden hunk are not displayed, so `reveal`, `select_range` and search do not reach them.
- Search reads the review in unified order, so it finds a pair by its new text only.

The cursor keeps its source line on its screen row.
When the line no longer has a row of its own, the cursor goes to the row that shows it: the unchanged row of its pair, or the heading of its hidden hunk.
A selection is kept by its line numbers, and an open selection keeps extending.
`cursor_row`, `row_at`, `selected_source` and a search match's `location()` report a pair like a context line, with both numbers, in either layout.
A `SearchRead` taken before the change is out of date and its `find` fails; search again.
To know what the setting hides without repeating its rule, ask the engine: `hunk_is_whitespace_only(file, hunk)` says whether a hunk is drawn as its heading alone, and `DiffRow::whitespace_only`, from `cursor_row` and `row_at`, marks such a heading and every row drawn as an unchanged pair.
Unified, a pair takes the height of the line it draws, so wrapping it leaves no empty rows under it.

Hiding reads the removed and added lines of the files that have arrived once, on the calling thread, and each later file as it arrives.
Files with no removed line next to an added line cost nothing.

```rust,ignore
engine.set_tab_width(TabWidth::new(8))?;
engine.set_inline_changes(InlineChanges::WordAlt)?;
engine.set_whitespace(Whitespace::IgnoreAll)?;
assert_eq!(engine.whitespace(), Whitespace::IgnoreAll);
```

## Commands and selection

`handle_event(event, focused)` applies the viewer's default bindings.
Unfocused key events are ignored. Mouse coordinates are absolute terminal cells; events outside the last drawn pane are ignored.
The host decides whether a click changes outer focus and can withhold pointer events from the viewer.
`execute(Command)` bypasses key mapping for host-owned controls.
The default help/footer describe the standalone bindings; hosts that remap them must provide corresponding user guidance.

`selected_source()` returns an optional `SourceLocation`:

- `review` identifies this open occurrence within the process. It changes on replacement and is not a persistent revision identifier.
- `file` is the stable file occurrence within that review. `file(index)` exposes its paths, status and change counts.
- `side` identifies the selected original side.
- `old_line` and `new_line` are one-based original source coordinates of the selected record. A replacement's old and new records remain separate. A shared context record can carry both numbers.

Headers, gap controls, metadata-only rows, absent replacement halves and wrapped alignment padding return no source location.
Displayed escapes, tab cells and wrapped row offsets are not raw byte offsets. This API does not expose byte-column selections.
Use the review identity with stored host selections so an old selection cannot attach to a new review with the same path or file ordinal.

`execute(Command::SelectLines)` begins or fixes a source-line range. `ClearSelection` clears it.
Both commands are ignored while help or the file tree owns focus, or the diff pane is empty.
`selection()` returns its `SourceRange`; `selection_extending()` reports whether navigation extends it.
The range stores coordinates, not source ownership. Reflow preserves it. Explicit side changes, another file, and review replacement clear it.
Withdrawal of an affected checked source also clears it.

The default mouse route supports Shift-click within the same file and side. The host still controls event routing and keyboard bindings.
The standalone maps `V` and Escape to these commands. `handle_event` alone does not add those keyboard bindings.
Headers and padding never become endpoints. Ranges can span unavailable patch-only gaps; `source_read` rejects those gaps during streaming.

### Host-driven position and selection

`reveal(file, side, line)` scrolls an original source line into view and puts the cursor on it, on that side.
`select_range(range)` makes a fixed selection over `range.first..=range.last`, as if the user had selected it and finished.
The cursor ends on `range.last`; `selection()`, `selected_source()` and `source_read()` then report it as they would a user selection, and `selection_extending()` is false.
Both give the diff keyboard focus and close the help overlay.

Both return an error, and change nothing, when the line is not displayed: the file is not in the review, the line is outside the file or on the other side only, or it sits in a gap that the patch does not supply and nobody has revealed.
Checked context counts once it is revealed. For `select_range` only the two endpoints must be displayed. As with a user selection, the lines between them can cross a gap, and `source_read` then rejects the range.
`select_range` also rejects a range from another review or with `first` of 0 or greater than `last`.
Moving the cursor to another file or side clears the selection, as it does for a user selection.

### Gutter markers

`set_markers(&[Marker])` replaces every marker with a new set; an empty slice clears them.
A `Marker` is a `SourceRange` plus a Ratatui `Style`:

```rust
use diffs_rs::{engine::{Marker, Side}, reading::SourceRange};
use ratatui::style::{Color, Style};

engine.set_markers(&[Marker {
    range: SourceRange { review: engine.review_id(), file: 0, side: Side::New, first: 12, last: 14 },
    style: Style::new().fg(Color::Yellow),
}])?;
```

Each visible row whose source line on `range.side` falls in the range shows `▌` in the first gutter cell, patched with `style`. Continuation rows of a wrapped line show it too.
In the split layout a marker shows on its own side's half. A unified row shows both line numbers, so a marker on either side applies.
The cursor `▎` and selection `┃` indicators take precedence in that cell. Where markers overlap, the later one in the slice wins.
The set is indexed per file and side when it is replaced, so each drawn row costs one lookup however many markers exist.

Markers for lines that are not displayed, or for files that have not arrived yet, draw nothing until they are. Markers can be set before the first file arrives.
`set_markers` rejects the whole set, keeping the previous one, if any range belongs to another review or has `first` of 0 or greater than `last`. It also fails after `close()`.
`replace()` and `close()` drop the markers. Set them again for the new review with its `review_id()`.

### File marks

`set_file_marks(&[FileMark])` replaces every file mark with a new set. A `FileMark` decorates the Files sidebar row of a file:

```rust
use diffs_rs::engine::{Badge, BadgeColor, FileMark};

engine.set_file_marks(&[FileMark {
    path: "src/lib.rs",
    badge: Some(Badge { text: "✓", color: BadgeColor::Added }),
    dimmed: true,
}])?;
```

- `path` is the file's `file(index).path`: the new path, or the old path of a deleted file. Every file with that path gets the mark, so a path that appears twice in a `git log -p` patch is marked twice.
- `badge` is one or two terminal cells of printable text. `BadgeColor` names a theme color (`Text`, `Muted`, `Accent`, `Added`, `Deleted`, `Modified`, `Renamed`), so the badge follows the dark and light themes.
- `dimmed` draws the row's name, status and counts in the muted color. The badge keeps its color.

From the first call, every row keeps a badge column of three cells (a gap and two badge cells) between its counts and the divider, so rows with and without a badge stay aligned. Long names are shortened to make room; the badge is never cut.
The column stays, even for an empty set, until `replace()` or `close()`. Call `set_file_marks(&[])` when the review opens if the first badge should not shift the rows.
A folder row shows a badge when every file under it has the same badge, text and color, and is dimmed when every file under it is dimmed. The engine computes this, collapsed folders included, because the host does not see the tree's folders. While a patch is loading, folders count the files that have arrived.

Marks for paths that are not in the review draw nothing, and marks can be set before the first file arrives. Later marks for the same path win.
`set_file_marks` redraws the sidebar only; the diff does not reflow. It costs one hash of each path in the set plus one pass over the files already in the tree, so it can run on every toggle.
It rejects the whole set, keeping the previous one, if a badge is empty, wider than two cells or contains control characters. It also fails after `close()`.
`replace()` and `close()` drop the marks and the badge column. The standalone viewer never sets marks.

### Insets

An inset is a run of blank rows that the engine keeps between the rows of the diff, so the host can draw something there: a review comment under the line it is about, for example. The code is never covered, it moves down.

`set_insets(&[Inset])` replaces every inset with a new set; an empty slice removes them.

```rust
use diffs_rs::engine::{Inset, InsetAnchor, InsetSpan, Side};

let review = engine.review_id();
let line = InsetAnchor::Line { side: Side::New, line: 12 };
engine.set_insets(&[
    // Three rows under new line 12 of file 0, across the diff.
    Inset::new(review, 1, 0, line, 3),
    // Two rows under the heading of file 1.
    Inset::new(review, 2, 1, InsetAnchor::FileHeading, 2),
    // Under the same row as inset 1, side by side in the split layout.
    Inset::new(review, 3, 0, line, 4).with_span(InsetSpan::Side(Side::Old)),
    Inset::new(review, 4, 0, line, 2).with_span(InsetSpan::Side(Side::New)),
])?;
```

`Inset::new(review, id, file, anchor, height)` makes an inset across the diff; `with_span` places it in one side's column. The struct is `#[non_exhaustive]`: its fields can be read and set, but it is built only this way, so fields added later do not break hosts.

- `id` is the host's name for the inset. Each inset in a set needs its own; the engine reports insets by it.
- `anchor` is `Line { side, line }`, the row that shows original line `line` on `side`, or `FileHeading`. An inset hangs under its row, after the last screen row of a wrapped line. In the split layout a row can show an old and a new line; insets on either hang under that row.
- `span` says which columns of a split diff the inset takes: `InsetSpan::Full`, from the old side's code to the right edge, or `InsetSpan::Side(side)`, that side's code column only. Unified, every inset takes the code column.
- `height` is the number of screen rows to keep. An inset of height 0 keeps none.

The insets under the same row are laid out in the order of the slice, in blocks:

- Unified, every inset is a block of its own: they stack.
- Split, a `Full` inset is a block of its own, across both sides. A run of `Side` insets with no `Full` one between them is one block: the old side's insets stack in the left column and the new side's in the right one, both from the block's first row. The block is as tall as its taller column; the cells beside the end of the shorter one are blank.

```text
[Side(Old) a, Side(New) b, Full c, Side(New) d]

  a a │ b b     a and b side by side; the block is as tall as a
  a a │
  c c c c c     c across both sides
      │ d d     d in the right column, the left one blank
```

The engine draws only the background on an inset's rows, the line between the sides in the split layout, and, while the cursor is on the inset, the cursor's `▎` in the gutter: a side inset's side, or for a full inset the side of the line it hangs under. Markers, the selection and search matches never show there.

#### Drawing into insets

After `draw`, `inset_areas()` lists the insets on screen in the last frame, top to bottom, as `InsetArea`s:

- `area` is the inset's rows on screen, over the columns it takes. Unified, the code column. Split, for a `Full` inset from the old side's code across the line between the sides to the right edge, and for a `Side` inset that side's code column. Two side insets of a block that share screen rows are reported as two areas, the left one first.
- `clipped_top` is how many of the inset's rows are above the top of the pane, or under the file heading kept over the top row. `height` is the inset's full height, so `height - clipped_top - area.height` rows are cut at the bottom. Draw the content's rows from `clipped_top` on.
- `cursor` says the cursor is on the inset.

The list is empty before the first draw, while the help is shown and while the pane is too small to show the diff.

An inset's height usually depends on the width its text wraps to. `inset_width(file, span)` is the width `area` will have for an inset in `file` with `span`: the settings as they are now (layout, split ratio, line numbers, the file tree) in the area last given to `draw`. It needs no frame after a setting changes, so a host can compute new heights right after `set_layout` and set them before the next frame. `inset_width_in(area, file, span)` answers for a frame drawn into `area`, before the first frame or for a size to come. Both are `None` while the area is too small to show the diff and for a file that is not there; `inset_width` is also `None` before anything was drawn. A resize, a layout or ratio change and line numbers change the width; set the insets again with new heights when they do. Setting insets never moves the view.

```rust
use diffs_rs::engine::{Engine, Inset, InsetAnchor, InsetSpan, Side};
use ratatui::{Frame, layout::Rect, widgets::{Block, Borders, Paragraph, Wrap}};

struct Note { id: u64, file: usize, side: Side, line: u32, text: String }

/// The notes' insets, each in the column of its side, sized for the width it draws in.
fn insets(engine: &Engine, screen: Rect, notes: &[Note]) -> Vec<Inset> {
    notes
        .iter()
        .map(|note| {
            let span = InsetSpan::Side(note.side);
            let width = engine.inset_width_in(screen, note.file, span).unwrap_or(80);
            let lines = note.text.len().div_ceil(usize::from(width.saturating_sub(2).max(1)));
            let anchor = InsetAnchor::Line { side: note.side, line: note.line };
            Inset::new(engine.review_id(), note.id, note.file, anchor, lines as u16 + 2)
                .with_span(span)
        })
        .collect()
}

/// Draws each note in its inset, after `engine.draw` in the same frame.
fn draw_notes(frame: &mut Frame<'_>, engine: &Engine, notes: &[Note]) {
    for found in engine.inset_areas() {
        let Some(note) = notes.iter().find(|note| note.id == found.id) else { continue };
        // Draw the whole box off screen and copy the rows that show; or, as here, draw the
        // visible part and leave the border off where it is cut.
        let mut borders = Borders::LEFT | Borders::RIGHT;
        if found.clipped_top == 0 {
            borders |= Borders::TOP;
        }
        if found.clipped_top + found.area.height == found.height {
            borders |= Borders::BOTTOM;
        }
        let text = Paragraph::new(note.text.as_str())
            .wrap(Wrap { trim: false })
            .scroll((found.clipped_top.saturating_sub(1), 0))
            .block(Block::new().borders(borders));
        frame.render_widget(text, found.area);
    }
}
```

Call `set_insets(&insets(&engine, screen, &notes))` when the notes change and whenever a setting or the size changes the widths, with `screen` the area given to `draw`. The set is grouped by file, side and line when it is replaced, so a drawn row finds its insets with a hash lookup however many there are.

#### What does not move

Setting insets never moves what the person is reading. The engine keeps what the person last put on screen by moving the cursor or the view (keys, clicks, the wheel), and only they change it: `set_insets` and every reflow read it and never rewrite it. That is:

- the screen row of the source line under the cursor, and the horizontal scroll;
- with the cursor on an inset, which inset and which of its rows, and the screen row of the line the inset hangs under. When that line is above the top of the pane (an inset taller than the pane, scrolled into), it is the cursor's own screen row instead;
- with the top at the diff's first row, as when the diff has just opened, the line's screen row counts no inset rows above it, so insets set there come in under the top and push the line down.

So adding, removing, resizing or replacing insets keeps the cursor's line on its screen row. Insets above it grow and shrink upwards, out of the top of the pane, and rows below it move. An inset under the line keeps its first row and changes at the bottom. The cursor stays on its row of the inset. While the inset is shorter than that, it is on the inset's last row, and it goes back to its row when the inset is tall again. While the inset is gone, the cursor is on the line, and it goes back onto the inset when the inset returns. At the very start, insets under the first heading or the first lines come in under it and push the cursor's line down, and insets removed there pull it back up. When the cursor is not on screen, the row at the top stays at the top.

When the row kept cannot be met, the view comes as near as it can and keeps the cursor on screen. That happens with too few rows above, a pane too short for it, or an inset that would put the cursor under the last row. The row kept does not change, so the next call or reflow with room puts the line back on it. At the end of the diff, a page with no empty rows under the last one keeps none. The result: the same insets, pane size and settings always draw the same view, whatever was set, resized or toggled in between. Setting a set of insets and removing it again is an exact round trip, and so is a pane made too short and then tall again, with insets set while it was short.

A reflow with insets present keeps what is kept the same way: a resize, a layout, ratio, tab-width, line-number or whitespace change and expanding context keep the cursor's line on its screen row, and so does turning wrapping on. Turning wrapping off keeps the top row at the top, and from then on the row the cursor is on is the one kept. With the cursor on an inset, the cursor stays on the same row of the same inset, a side inset included when the layout switches between split and unified, and the line the inset hangs under keeps its screen row. As on any frame, the horizontal scroll is lowered only when none of the lines on screen reach it.

Insets are rows like any other for scrolling: the wheel scrolls through a tall inset row by row, a page counts its rows, `G` shows the insets under the last line, and the end of the diff leaves no empty rows under the last inset when there were none.

#### Insets that are not shown

An inset whose line is not displayed keeps no rows: a line outside the diff, in a gap nobody has revealed, in a hunk drawn as its heading alone because whitespace is hidden, or in a file that has not arrived yet. It appears when its line does, after `set_whitespace(Whitespace::Show)` or when context is revealed. `hidden_insets()` lists the ids of such insets, so the host can say how many notes are not shown.

Insets can be set before the first file arrives. `set_insets` rejects the whole set, keeping the previous one, if an inset belongs to another review, two share an id, or one is on line 0. It also fails after `close()`. `replace()` and `close()` drop the insets; `insets()` returns the current set. The standalone viewer never sets insets.

#### The cursor on insets

By default an inset is one stop for the cursor, however tall it is: `Command::Down` from the line it hangs under puts the cursor on its first row, and the next `Down` goes to the next inset under the line or the row after them. `Up` coming from below stops on its last row. The insets under a row are stops block by block, and in a block of side insets the left column's top to bottom, then the right column's; `Up` goes through them in the reverse order. When such a move lands on an inset cut by the top or the bottom of the pane, the view scrolls to show all of it, or, when it is taller than the pane, as much of it as fits with the cursor's row. On a side inset `cursor_row().side` reports the inset's side. Passing through insets never changes the side the cursor has on code: moving off them, the cursor is on the side it was on before, so Down then Up returns to the same row and side. A click, `Command::SwitchSide` and a selection change it as always; on an inset, `SwitchSide` also moves the cursor to the inset beside, at the same screen row, when there is one. `cursor_row()` then reports `DiffRowKind::Inset { id }`, with `part` the row of the inset the cursor is on, `old_line` or `new_line` the line it hangs under, on the inset's side, and `hunk` that line's hunk. A host can act on "the note under the cursor" this way. A page move counts every screen row and can end on any row of an inset, and the wheel can leave the cursor on one, as it does on wrapped rows. A click on an inset puts the cursor there: on the inset under the pointer, or beside the end of a shorter side inset, on the one on that screen row. `row_at` reports inset rows the same way.

`selected_source()` is `None` on an inset, so a selection is neither started nor extended there. A selection that crosses an inset keeps working: moving on to the next line extends it, and it holds only the source lines, so `source_read` copies only code.

`set_inset_stops(false)` makes insets no stops: line moves pass over them, a click on one is ignored (the host can handle it), and a page move or wheel scroll that ends on one moves the cursor to the nearest row on screen that is not an inset, unless only inset rows are on screen. It stays set across `replace()`.

### The cursor's row and the row at a cell

`cursor_row()` returns the row under the cursor as a `DiffRow`. It answers on rows where
`selected_source()` has no line: a file heading, a hunk heading, a gap, a binary or mode-only
file's note, an empty side of a split row, a "No newline" mark, and each wrapped part of a row.
Use it to tell which file the cursor is in.

- `review` is the review the row is from, as `review_id()` reports it.
- `file` and `path` name the file the row belongs to, as `file(index)` does.
- `kind` is a `DiffRowKind`: `Header`, `StickyHeader`, `Hunk(index)`, `Gap`, `Metadata`, `Code`,
  `NoNewline` or `Inset { id }`, a row of a host inset (see [Insets](#insets)). The enum is
  `#[non_exhaustive]`, and so is `DiffRow`.
- `hunk` is the index of the file's hunk the row is part of: on a hunk's heading, the hunk's own
  lines and its own "No newline" marks. Headings, gaps and notes have none, and neither do
  context lines that a gap revealed or their "No newline" mark: they are in no hunk.
- `part` is the wrapped part of the row, 0 for its first screen row; on an inset, the row of the
  inset.
- `old_line` and `new_line` are the original lines the row shows. A split row takes the old line
  from its left cell and the new line from its right cell, and either can be empty. Rows that
  are not code have neither, except an inset under a line, which has that line on its side.
- `side`:
  - Split: the pane the cursor is in. For `row_at`, the pane of the cell, by the rule a click
    uses, so the column between the panes counts as the side a click there would pick.
  - Unified, on a line: the line's side, as `selected_source()` reports it.
  - Unified, on a row with no line: the side the cursor is on, and `New` on the sticky heading.

`row_at(column, row)` answers the same for a screen cell in the last frame, as a click there
would find it. The top row of a file whose rows scroll under its heading is `StickyHeader`; a
click there does not move the cursor.

Neither call moves the cursor, the view or the selection, so a host can ask on every event.
`cursor_row()` reads the cursor itself, so it is right at once, before the next frame. `row_at`
reads the last frame, as a click does.

Both return `None` when there is no true answer:

- for a diff with no files;
- after `replace()`, until the new files arrive (and, for `row_at`, until they are drawn);
- on a revealed context line whose source was withdrawn.

`cursor_row()` also returns `None` before the first file arrives. `row_at` also returns `None`
before the first draw, while the help is shown, outside the diff's area and below its last row.

```rust
use diffs_rs::engine::{DiffRowKind, Engine};

/// The file a "mark viewed" key acts on: the one the cursor is in, on any row.
fn file_under_cursor(engine: &Engine) -> Option<usize> {
    engine.cursor_row().map(|row| row.file)
}

/// Whether a press at a cell lands on code, so a host can start a line selection there.
fn on_code(engine: &Engine, column: u16, row: u16) -> bool {
    engine
        .row_at(column, row)
        .is_some_and(|row| matches!(row.kind, DiffRowKind::Code))
}
```

### Source reading and search

`source_read(SourceRange)` prepares an original-side range with inclusive source-line coordinates.
Its `write_to` operation streams original bytes to a caller-owned writer with cancellation checks.
`SourceRead::check` checks review and checked-source validity without reading bytes. The caller checks it again before publishing prepared output.
Checked full sources can supply hidden context. Patch-only ranges reject missing context instead of joining separated source fragments.
The range preserves tabs, invalid bytes, CRLF/LF, and final-newline state. Display sanitization does not alter the exported bytes.

`search_read(query)` captures diff text and the current source origin after indexing completes.
The scope contains supplied patch records and explicitly expanded context, not hidden complete files.
The caller runs `SearchRead::find` outside its input thread and owns cancellation, reply acceptance, and worker shutdown.
`SearchRead::check` checks scope validity without scanning source text.
`show_search_match` checks review/scope identity, reveals the source position, and marks the current match.
`clear_search_match` removes that emphasis without changing the reader's position.
The caller must reject superseded replies before `show_search_match`, even if those replies have a valid review identity.

The engine supplies no search prompt, extra keyboard reader, clipboard action, or search-worker loop.
`draw_with_controls` optionally accepts borrowed `ReadingControls` for caller hints, help, and status.
Input failures and source progress retain their status alongside these notices.
The existing `draw` method does not add standalone search bindings.
The host must cancel and join its reading jobs before replacement or close, then release retained source readers.
The standalone owns its save prompt, private output, no-clobber publication, and cleanup. The engine does not create export destinations.
The standalone also owns clipboard preparation, its helper process, and delivery acceptance.
Its optional `clipboard` feature enables macOS plain-text publication. Engine-only consumers can disable default features to omit that dependency.
The engine does not launch clipboard helpers or handle the standalone `y` key.

## Failure and shutdown

`status().loading` refers to patch indexing. `coloring` and `preparing_source` refer to the current visible rows, not the whole review.
An empty or too-small pane can have neither visible flag set without implying that all source has been colored.
`source_failed` records an unavailable checked source during this review; existing patch content remains readable with its declared limited context.

An input error appears in `status().error`. Successfully published files remain readable, and the host can replace the failed review.
An unexpected syntax-worker failure, source read failure, or rendering failure returns an error from the corresponding engine call.
The host should stop using that review, report the error, and call `close()` before opening another.

`replace(input)` closes and joins the old review before starting new workers and channels.
It preserves current layout, theme, wrapping, line-number, and sidebar preferences, but not selection or expanded context from the previous review.
No old-review replies can enter the new channels.

`close()` cancels and joins both workers, releases review-owned sources and view state, and is idempotent.
Previously delivered input-operation errors do not make a successful cleanup fail.
Cleanup failures and worker panics are reported, including simultaneous cleanup errors.
Call it explicitly so the host can report those errors. `Drop` is best-effort cleanup, not an error-reporting channel.
The host must also preserve cleanup errors when its own event loop has already failed; the example demonstrates this.

Cancellation cannot interrupt one in-progress syntax-parser call or an operating-system filesystem call.
No universal shutdown-latency bound is promised.
The engine does not detach unfinished workers or leave old reviews running after a successful close.

Closing a review does not promise that process RSS returns to its opening value: the macOS allocator can keep freed regions resident.
After a large patch, closed RSS reached about 590 MiB even though live heap had returned to its earlier size.
On a three-cycle schedule of file-pair, Git, and small-patch reviews, the example host stayed under 34 MiB held RSS, and closed RSS rose 0.41 MiB across the cycles.

## Try the host example

From a clone of this repository:

```sh
cargo run --release --locked --example embedded_viewer -- fixtures/review.patch fixtures/position/review.patch
```

Mix patch paths with repeatable `--files OLD NEW` and `--git REPO BASE HEAD` groups. Reviews open in argument order:

```sh
cargo run --release --locked --example embedded_viewer -- fixtures/review.patch \
  --files fixtures/position/old/review.ts fixtures/position/new/review.ts \
  --git /absolute/path/to/repository BASE_COMMIT_ID HEAD_COMMIT_ID
```

Use full commit IDs to keep Git inputs fixed across repeated opens. A symbolic revision resolves again on each open. File pairs capture fresh bytes on each open; editing the live files does not change an already captured review. Arguments are validated before acquiring the terminal.

The left pane belongs to the host. Tab switches outer focus; `r` opens the next review, `c` closes the review without exiting, `o` reopens it, and `q` exits the host.
`m` marks the selection (Shift-click to make one) or the cursor line with a gutter marker, and `'` selects the last mark again with `select_range`.
`v` marks the cursor's file viewed, or unmarks it, with `set_file_marks`: a `✓` and a dimmed row in the Files sidebar, which `f` shows.
`--no-chrome` turns off the viewer's label row, footer and help; the host then draws its own status row from `status()` below the viewer.
These are example-host controls, not additional viewer bindings.
The example uses the current terminal and does not open windows or change preferences.
`State: source unavailable` distinguishes degraded full-source preparation from a ready review. Published patch content remains readable, and the host can replace the review. Unexpected worker/storage errors and failed cleanup terminate the example with an error; they are not treated as recoverable input errors.

The integration checks cover bounded cells and styles, source coordinates, focus, checked context, replacement, FIFO cancellation, and terminal restoration.
A separate Cargo-root build checks the dependency recipe; same-package examples alone do not prove dependency integration.
These checks establish emitted cells and lifecycle behavior. They do not establish physical screen-paint timing or terminal font behavior.

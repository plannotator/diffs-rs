//! A review owns its workers and view state, but never the host terminal.

pub(crate) mod file_marks;
pub(crate) mod insets;
pub(crate) mod markers;
mod reading;
mod rows;
mod selection;
mod settings;
pub(crate) mod split;

use std::{
    collections::VecDeque,
    fs::File,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use crossterm::event::Event;
use ratatui::{Frame, layout::Rect, widgets::Paragraph};

pub use crate::app::{Command, InputEffect, Layout, SidebarPreference};
use crate::{
    app::App,
    input::{self, LocalInput, PatchInput, SourceState},
    model::RowKind,
    render, storage,
    text::{safe_label, safe_text},
    theme::{Appearance, CustomTheme},
};
pub use file_marks::{Badge, BadgeColor, FileMark};
pub use insets::{Inset, InsetAnchor, InsetArea, InsetSpan};
pub use markers::Marker;
pub use rows::{DiffRow, DiffRowKind};
pub use settings::{InlineChanges, TabWidth, Whitespace};
pub use split::SplitRatio;

pub enum Input {
    Patch(PathBuf),
    /// Takes exclusive ownership of the shared read cursor and status flags until close.
    Stream {
        file: File,
        label: String,
    },
    Local(LocalInput),
}

#[derive(Clone, Copy)]
pub struct Options {
    pub layout: Layout,
    pub appearance: Appearance,
    pub sidebar: SidebarPreference,
    pub wrap: bool,
    pub line_numbers: bool,
    /// Draw the label row, the footer and the help overlay. With `false` the diff fills the
    /// whole draw rectangle, `Command::Help` is ignored, and the host shows `status()` itself.
    pub chrome: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            layout: Layout::Auto,
            appearance: Appearance::Dark,
            sidebar: SidebarPreference::Auto,
            wrap: false,
            line_numbers: true,
            chrome: true,
        }
    }
}

/// One open occurrence within this process, not a persistent revision identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReviewId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Old,
    New,
}

/// Original one-based source lines of the selected record, never display-row or byte offsets.
/// While whitespace is hidden, a pair of lines drawn as unchanged reports both numbers in
/// either layout, as a context line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocation {
    pub review: ReviewId,
    pub file: usize,
    pub side: Side,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
}

pub struct Status<'a> {
    pub closed: bool,
    pub loading: bool,
    pub files: usize,
    pub coloring: bool,
    pub preparing_source: bool,
    pub source_failed: bool,
    pub error: Option<&'a str>,
}

/// Caller-owned controls to display alongside the engine's existing hints and help.
pub struct ReadingControls<'a> {
    pub hint: &'a str,
    pub help: &'a str,
    pub status: Option<&'a str>,
}

pub struct Engine {
    id: ReviewId,
    options: Options,
    label: String,
    app: Option<App>,
    input: Option<input::Worker>,
    full_sources: bool,
    wake: SyncSender<()>,
    loading: bool,
    error: Option<String>,
    source_failed: bool,
    source_reads: Arc<AtomicBool>,
    dirty: bool,
    request: bool,
    progress: bool,
    last_draw: Instant,
    draw_pending: bool,
    area: Rect,
    /// Markers set before the first file arrived; the viewer state takes them when created.
    markers: markers::Markers,
    /// File marks set before the first file arrived, taken like `markers`.
    file_marks: file_marks::FileMarks,
    /// Insets set before the first file arrived, taken like `markers`.
    insets: insets::Insets,
    /// The cursor stops on insets. Kept across `replace()`.
    inset_stops: bool,
    /// Draw on the terminal's own background and foreground. Kept across `replace()`.
    terminal_background: bool,
    theme: Option<std::sync::Arc<CustomTheme>>,
    /// How a split row is shared between the sides. Kept across `replace()`.
    split_ratio: SplitRatio,
    /// The display settings of `settings.rs`, each kept across `replace()`.
    tab_width: TabWidth,
    inline_changes: InlineChanges,
    whitespace: Whitespace,
    /// A reflow scrolls sideways to keep the cursor's text in view. Kept across `replace()`.
    keep_text_in_view: bool,
}

impl Engine {
    pub fn open(input: Input, options: Options, wake: SyncSender<()>) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = ReviewId(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| anyhow::anyhow!("Review identities exhausted"))?,
        );
        let full_sources = matches!(&input, Input::Local(_));
        let (label, worker) = match input {
            Input::Patch(path) => {
                let label = safe_label(path.to_string_lossy().as_bytes());
                (
                    label,
                    input::Worker::start_patch(PatchInput::Path(path), wake.clone()),
                )
            }
            Input::Stream { file, label } => (
                safe_text(label.as_bytes()),
                input::Worker::start_patch(PatchInput::Stream(file), wake.clone()),
            ),
            Input::Local(input) => (input.label(), input::Worker::start(input, wake.clone())),
        };
        Ok(Self {
            id,
            options,
            label,
            app: None,
            input: Some(worker),
            full_sources,
            wake,
            loading: true,
            error: None,
            source_failed: false,
            source_reads: Arc::new(AtomicBool::new(true)),
            dirty: true,
            request: true,
            progress: false,
            last_draw: Instant::now(),
            draw_pending: false,
            area: Rect::default(),
            markers: markers::Markers::default(),
            file_marks: file_marks::FileMarks::default(),
            insets: insets::Insets::default(),
            inset_stops: true,
            terminal_background: false,
            theme: None,
            split_ratio: SplitRatio::EVEN,
            tab_width: TabWidth::DEFAULT,
            inline_changes: InlineChanges::Word,
            whitespace: Whitespace::Show,
            keep_text_in_view: false,
        })
    }

    /// Draws the base surfaces in the terminal's default colors instead of the theme's:
    /// empty rows, plain context lines, gaps, file headers, the Files sidebar, and the label
    /// row and footer use `Color::Reset` as background, and plain text uses the terminal's
    /// default foreground. Added and deleted lines, changed words, hunk headers and the
    /// empty half of a split row keep explicit colors from the palette of
    /// `Options::appearance`, so pick the appearance that matches the terminal. Off by
    /// default; it stays set across `replace()`.
    pub fn set_terminal_background(&mut self, on: bool) -> Result<()> {
        self.terminal_background = on;
        if let Some(app) = &mut self.app {
            app.set_terminal_background(on)?;
        }
        self.changed(InputEffect::Redraw);
        Ok(())
    }

    /// Scrolls sideways on a reflow to keep the text the cursor is on in view, as the
    /// standalone viewer does: the text last clicked, or else the first column shown on the
    /// cursor's line. A reflow is a resize, [`Engine::set_layout`], [`Engine::set_split_ratio`],
    /// [`Engine::set_tab_width`], [`Engine::set_whitespace`], a line-number or wrapping toggle,
    /// or expanding context. With it on, turning wrapping off keeps the cursor's line on its
    /// screen row rather than the top row at the top.
    ///
    /// Off by default. Then only `Command::Left` and `Command::Right`, and [`Engine::reveal`],
    /// [`Engine::select_range`] and search jumps when what they show is out of view, move the
    /// view sideways. A reflow keeps the horizontal scroll and only lowers it when the lines
    /// shown no longer reach it, so a host that never sends `Left` or `Right` always shows
    /// lines from their first column. It can be set before the first file arrives, and it
    /// stays set across [`Engine::replace`].
    pub fn set_keep_text_in_view(&mut self, on: bool) {
        self.keep_text_in_view = on;
        if let Some(app) = &mut self.app {
            app.keep_text_in_view = on;
        }
    }

    /// The setting set by [`Engine::set_keep_text_in_view`].
    pub fn keeps_text_in_view(&self) -> bool {
        self.keep_text_in_view
    }

    pub fn review_id(&self) -> ReviewId {
        self.id
    }

    pub fn options(&self) -> Options {
        self.app.as_ref().map_or(self.options, |app| Options {
            layout: app.layout,
            appearance: app.appearance,
            sidebar: app.sidebar.preference,
            wrap: app.wrap,
            line_numbers: app.numbers,
            chrome: app.chrome,
        })
    }

    pub fn file(&self, index: usize) -> Option<&storage::FileMetadata> {
        self.app
            .as_ref()?
            .doc
            .files
            .get(index)
            .map(|file| &file.meta)
    }

    /// Prepares an owned source job without reading source bodies on the input thread.
    /// Streaming rejects missing lines unless checked full source covers the range.
    pub fn source_read(
        &mut self,
        range: crate::reading::SourceRange,
    ) -> Result<crate::reading::SourceRead> {
        ensure!(self.input.is_some(), "The review is closed");
        ensure!(
            range.review == self.id,
            "Source range belongs to another review"
        );
        let app = self
            .app
            .as_mut()
            .context("Review source is not available")?;
        let file = app
            .doc
            .files
            .get(range.file)
            .context("Source file is not available")?;
        let pair = match app
            .sources
            .as_ref()
            .and_then(|sources| sources.get(range.file))
        {
            Some(SourceState::Checked(pair)) => Some(pair),
            _ => None,
        };
        let pair = if let Some(pair) = pair {
            Some((pair, app.source_reads.lease(range.file)))
        } else {
            None
        };
        crate::reading::SourceRead::new(range, file.clone(), pair, self.source_reads.clone())
    }

    pub(crate) fn search_domain(&mut self) -> Result<crate::reading::domain::Domain> {
        ensure!(self.input.is_some(), "The review is closed");
        ensure!(
            !self.loading,
            "Wait for the review to finish loading before searching"
        );
        ensure!(self.error.is_none(), "Cannot search an incomplete review");
        let app = self
            .app
            .as_mut()
            .context("Review source is not available")?;
        crate::reading::domain::Domain::capture(
            self.id,
            self.source_reads.clone(),
            &app.doc,
            &mut app.view,
            app.sources.as_deref(),
        )
    }

    pub fn status(&self) -> Status<'_> {
        let mut coloring = false;
        let mut preparing_source = false;
        if let Some(app) = &self.app {
            for row in app
                .visible
                .iter()
                .filter_map(|(position, _)| app.row(position.row))
            {
                preparing_source |= matches!(
                    app.sources
                        .as_ref()
                        .and_then(|sources| sources.get(row.file)),
                    Some(SourceState::Pending)
                );
                if let RowKind::Code { left, right } = row.kind {
                    coloring |= left
                        .into_iter()
                        .chain(right)
                        .any(|id| app.cache.get(id).is_none());
                }
            }
        }
        Status {
            closed: self.input.is_none(),
            loading: self.loading,
            files: self.app.as_ref().map_or(0, |app| app.doc.files.len()),
            coloring,
            preparing_source,
            source_failed: self.source_failed,
            error: self.error.as_deref(),
        }
    }

    pub fn selected_source(&self) -> Result<Option<SourceLocation>> {
        let Some(app) = &self.app else {
            return Ok(None);
        };
        let Some(row) = app.row(app.cursor.row) else {
            return Ok(None);
        };
        let Some((id, old)) = app.source_at_cursor(None)? else {
            return Ok(None);
        };
        let info = app.line_info(id)?;
        // A pair of lines that differ only in whitespace is drawn as unchanged: in either
        // layout it reports both numbers, as a context line does.
        let (old_line, new_line) = match (id, row.kind) {
            (
                crate::view::LineId::Patch(n),
                RowKind::Code {
                    left: Some(left),
                    right: Some(right),
                },
            ) if left != right && app.doc.file_for_source(n).whitespace_only(n) => {
                (app.line_info(left)?.old, app.line_info(right)?.new)
            }
            _ => (info.old, info.new),
        };
        Ok(Some(SourceLocation {
            review: self.id,
            file: row.file,
            side: if old { Side::Old } else { Side::New },
            old_line,
            new_line,
        }))
    }

    fn app(&mut self) -> Result<&mut App> {
        if self.app.is_none() {
            let mut app = App::new(
                storage::Document::default(),
                self.label.clone(),
                self.options.layout,
                self.options.appearance,
                self.wake.clone(),
            )?;
            app.set_sidebar_preference(self.options.sidebar);
            app.wrap = self.options.wrap;
            app.numbers = self.options.line_numbers;
            app.chrome = self.options.chrome;
            app.split_ratio = self.split_ratio;
            app.keep_text_in_view = self.keep_text_in_view;
            app.set_tab_width(self.tab_width)?;
            app.set_inline_changes(self.inline_changes);
            app.set_whitespace(self.whitespace)?;
            app.markers = std::mem::take(&mut self.markers);
            app.set_file_marks(std::mem::take(&mut self.file_marks));
            app.insets = std::mem::take(&mut self.insets);
            app.inset_stops = self.inset_stops;
            if self.terminal_background {
                app.set_terminal_background(true)?;
            }
            if self.theme.is_some() {
                app.set_theme(self.theme.clone())?;
            }
            if self.full_sources {
                app.sources = Some(Vec::new());
            }
            return Ok(self.app.insert(app));
        }
        self.app.as_mut().context("The review has no viewer state")
    }

    /// Clear the host wake token before calling this. Each drain is bounded so input can run:
    /// the input worker queues a bounded number of files, and this takes all of them at once.
    pub fn poll(&mut self) -> Result<()> {
        if self.input.is_none() {
            return Ok(());
        }
        if (self.loading || self.full_sources) && self.error.is_none() {
            let replies = match self.input.as_ref().map(input::Worker::try_replies) {
                Some(Ok(replies)) => replies,
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    self.fail_input("The input worker stopped before completing its work.".into());
                    VecDeque::new()
                }
                Some(Err(mpsc::TryRecvError::Empty)) | None => VecDeque::new(),
            };
            for reply in replies {
                match reply {
                    Ok(input::Message::File(file)) => {
                        let app = self.app()?;
                        let exposes_more = app
                            .visible
                            .last()
                            .is_none_or(|(p, _)| p.row + 1 >= app.row_len());
                        app.append_file(file)?;
                        if let Some(sources) = &mut app.sources {
                            sources.push(SourceState::Pending);
                        }
                        self.request |= exposes_more;
                        self.dirty |= exposes_more;
                        self.progress = true;
                    }
                    Ok(input::Message::Complete { files }) => {
                        crate::delivery_event!("indexed", 0, 0);
                        ensure!(
                            self.app()?.doc.files.len() == files,
                            "Input completion does not match the published files"
                        );
                        self.loading = false;
                        self.dirty = true;
                    }
                    Ok(input::Message::Source { file, state }) => {
                        self.source_failed |= matches!(state, SourceState::Unavailable(_));
                        self.app
                            .as_mut()
                            .context("Source reply arrived before the patch")?
                            .set_source(file, state)?;
                        self.request = true;
                        self.dirty = true;
                    }
                    Err(error) => {
                        self.fail_input(format!("{error:#}"));
                        break;
                    }
                }
            }
        }
        if let Some(app) = &mut self.app {
            app.loading = self.loading;
            for _ in 0..64 {
                let reply = match app.worker.try_reply() {
                    Ok(reply) => reply?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        bail!("The syntax worker stopped before the viewer closed")
                    }
                };
                #[cfg(feature = "delivery-trace")]
                crate::delivery_trace::source_event("drain", reply.generation, Some(reply.id));
                let id = reply.id;
                let failed = reply.source_error.is_some();
                if app.accept_highlight(reply)? {
                    self.source_failed |= failed;
                    self.request |= failed;
                    self.dirty |= failed || app.visible.iter().any(|(p, _)| {
                        matches!(app.row(p.row).map(|r| r.kind), Some(RowKind::Code { left, right }) if left == Some(id) || right == Some(id))
                    });
                }
            }
        }
        Ok(())
    }

    fn fail_input(&mut self, error: String) {
        self.error = Some(safe_text(error.as_bytes()));
        self.loading = false;
        self.dirty = true;
    }

    pub fn needs_draw(&self) -> bool {
        self.dirty || (self.progress && self.last_draw.elapsed() >= Duration::from_millis(100))
    }

    /// Draw only into the intersection with the frame. The supplied pane controls reflow.
    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect) -> Result<()> {
        self.draw_with_controls(frame, area, None)
    }

    pub fn draw_with_controls(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        controls: Option<&ReadingControls<'_>>,
    ) -> Result<()> {
        self.draw_pending = false;
        let area = area.intersection(frame.area());
        self.request |= (self.area.width, self.area.height) != (area.width, area.height);
        self.area = area;
        if let Some(app) = &mut self.app {
            let previous_size = (app.width, app.height);
            render::draw_with_controls(frame, app, area, self.error.as_deref(), controls)?;
            self.request |= previous_size != (app.width, app.height);
        } else {
            // Without chrome the host owns the keys, so these placeholders name none.
            let keys = self.options.chrome;
            let text = self
                .error
                .as_ref()
                .map(|error| {
                    format!(
                        "Cannot open patch\n\n{error}{}",
                        if keys { "\n\nq quit" } else { "" }
                    )
                })
                .unwrap_or_else(|| {
                    if self.input.is_some() {
                        if keys {
                            "Loading patch…\n\nq quit · Ctrl-C cancel".into()
                        } else {
                            "Loading patch…".into()
                        }
                    } else {
                        "Review closed".into()
                    }
                });
            frame.render_widget(Paragraph::new(text), area);
        }
        self.draw_pending = true;
        Ok(())
    }

    /// Call after a successful host terminal draw, before handling more events.
    /// Visible work starts after the text frame has been written, not while it is being composed.
    pub fn after_draw(&mut self) {
        if !std::mem::take(&mut self.draw_pending) {
            return;
        }
        if let Some(app) = &self.app {
            if self.full_sources && !self.loading {
                let file = app
                    .row(app.cursor.row)
                    .map(|row| row.file)
                    .into_iter()
                    .chain(
                        app.visible
                            .iter()
                            .filter_map(|(position, _)| app.row(position.row).map(|row| row.file)),
                    )
                    .find(|id| {
                        matches!(
                            app.sources.as_ref().and_then(|sources| sources.get(*id)),
                            Some(SourceState::Pending)
                        )
                    });
                if let Some(worker) = &self.input {
                    worker.request(file.unwrap_or(usize::MAX));
                }
            }
            crate::delivery_event!("frame", app.epoch, 0);
            if self.request {
                app.request_highlights();
            }
        } else {
            crate::delivery_event!("frame", 0, 0);
        }
        self.request = false;
        self.dirty = false;
        self.progress = false;
        self.last_draw = Instant::now();
    }

    /// The host routes keyboard focus; mouse coordinates remain absolute terminal cells.
    pub fn handle_event(&mut self, event: Event, focused: bool) -> Result<InputEffect> {
        if self.input.is_none() {
            return Ok(InputEffect::Ignored);
        }
        if matches!(event, Event::Resize(..)) {
            self.dirty = true;
            self.request = true;
            return Ok(InputEffect::Redraw);
        }
        if matches!(event, Event::Key(_)) && !focused {
            return Ok(InputEffect::Ignored);
        }
        if let Event::Mouse(mouse) = &event
            && !self.area.contains((mouse.column, mouse.row).into())
        {
            return Ok(InputEffect::Ignored);
        }
        let shift_click = matches!(&event, Event::Mouse(mouse)
            if mouse.kind == crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
            && mouse.modifiers.contains(crossterm::event::KeyModifiers::SHIFT)
            && self.app.as_ref().is_some_and(|app| !app.help && app.sidebar.diff.contains((mouse.column, mouse.row).into())));
        if shift_click {
            if self.selection().is_none() {
                self.selection_command(Command::SelectLines)?;
            }
            if let Some(selection) = self.app.as_mut().and_then(|app| app.selection.as_mut()) {
                selection.extending = true;
            }
        }
        let extend = selection::extends(&event)
            && match &event {
                Event::Mouse(mouse)
                    if mouse.kind
                        == crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left,
                        ) =>
                {
                    self.app.as_ref().is_some_and(|app| {
                        app.sidebar.diff.contains((mouse.column, mouse.row).into())
                            && app
                                .visible
                                .iter()
                                .find(|(_, y)| *y == mouse.row - app.sidebar.diff.y + 1)
                                .and_then(|(position, _)| app.row(position.row))
                                .is_some_and(|row| matches!(row.kind, RowKind::Code { .. }))
                    })
                }
                _ => true,
            };
        let Some(app) = &mut self.app else {
            return Ok(InputEffect::Ignored);
        };
        let effect = app.handle_event(event)?;
        self.changed(effect);
        self.track_selection(extend && effect != InputEffect::Ignored)?;
        if shift_click
            && let Some(selection) = self.app.as_mut().and_then(|app| app.selection.as_mut())
        {
            selection.extending = false;
        }
        Ok(effect)
    }

    pub fn execute(&mut self, command: Command) -> Result<InputEffect> {
        if matches!(command, Command::SelectLines | Command::ClearSelection) {
            return self.selection_command(command);
        }
        let Some(app) = &mut self.app else {
            return Ok(InputEffect::Ignored);
        };
        let effect = app.execute(command)?;
        self.changed(effect);
        self.track_selection(selection::moves(command) && effect != InputEffect::Ignored)?;
        Ok(effect)
    }

    fn changed(&mut self, effect: InputEffect) {
        self.dirty |= effect != InputEffect::Ignored;
        self.request |= effect == InputEffect::Highlight;
    }

    /// Close the previous review before creating fresh channels, identity and workers.
    pub fn replace(&mut self, input: Input) -> Result<()> {
        let options = self.options();
        let terminal_background = self.terminal_background;
        let split_ratio = self.split_ratio;
        let keep_text_in_view = self.keep_text_in_view;
        let inset_stops = self.inset_stops;
        let theme = self.theme.take();
        let (tab_width, inline_changes, whitespace) =
            (self.tab_width, self.inline_changes, self.whitespace);
        self.close()?;
        *self = Self::open(input, options, self.wake.clone())?;
        self.terminal_background = terminal_background;
        self.split_ratio = split_ratio;
        self.keep_text_in_view = keep_text_in_view;
        self.inset_stops = inset_stops;
        self.tab_width = tab_width;
        self.inline_changes = inline_changes;
        self.whitespace = whitespace;
        self.theme = theme;
        Ok(())
    }

    /// Joins engine workers and releases its view/source ownership.
    /// Caller-owned source jobs are revoked but must be joined and dropped by their owner.
    /// Individual parser calls are not interruptible.
    pub fn close(&mut self) -> Result<()> {
        self.source_reads.store(false, Ordering::Release);
        self.options = self.options();
        if let Some(app) = &self.app {
            app.worker.cancel();
        }
        let input = self
            .input
            .take()
            .map(|mut worker| worker.close())
            .transpose();
        let colors = self.app.as_mut().map(|app| app.worker.close()).transpose();
        self.app = None;
        self.markers = markers::Markers::default();
        self.file_marks = file_marks::FileMarks::default();
        self.insets = insets::Insets::default();
        self.loading = false;
        self.error = None;
        self.source_failed = false;
        self.progress = false;
        self.request = false;
        self.draw_pending = false;
        self.dirty = true;
        crate::cleanup::finish(input.map(|_| ()), colors.map(|_| ()))
    }

    #[cfg(feature = "owner-census")]
    pub fn poll_census(&self, capture: &mut crate::owner_census::Capture) -> Result<()> {
        self.app.as_ref().map_or(Ok(()), |app| capture.poll(app))
    }

    #[cfg(feature = "owner-census")]
    pub fn request_census(&self, capture: &mut crate::owner_census::Capture) -> Result<()> {
        self.app.as_ref().map_or(Ok(()), |app| capture.request(app))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests;

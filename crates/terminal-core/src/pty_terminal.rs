use std::io::{Read, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;
use std::time::Instant;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::Config;
use alacritty_terminal::vte::ansi::{self, CursorShape, CursorStyle, Rgb};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use shell_integration::{LaunchPlan, OscScanner, ShellEvent};

use crate::snapshot::{self, Palette, TerminalModes};
use crate::{
    EngineError, EngineEvent, GridSize, GridSnapshot, Key, Modifiers, TerminalAppearance,
    TerminalCursorShape, TerminalEngine, Waker, encode_key, encode_mouse_wheel, encode_paste,
};

/// How a selection grows as the pointer drags: by cell, by word (a double click) or by line
/// (a triple click).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// Cell by cell, from a single click.
    Cells,
    /// Whole words, from a double click.
    Words,
    /// Whole lines, from a triple click.
    Lines,
}

/// Construction options for [`PtyTerminal`].
#[derive(Debug, Clone, PartialEq)]
pub struct PtyTerminalOptions {
    /// Initial grid size.
    pub size: GridSize,
    /// Maximum scrollback lines. 50,000 holds a `tree` of a home folder or a long build log;
    /// lines are allocated as history fills, so a short session costs no more than before.
    pub scrollback: usize,
    /// Initial appearance.
    pub appearance: TerminalAppearance,
}

impl Default for PtyTerminalOptions {
    fn default() -> Self {
        Self {
            size: GridSize::default(),
            scrollback: 50_000,
            appearance: TerminalAppearance::default(),
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.cols)
    }
}

type ColorFormat = Arc<dyn Fn(Rgb) -> String + Sync + Send + 'static>;

/// An answer to a query in the output (cursor position, device attributes, text area size, a
/// colour), waiting to be written back to the program.
enum Reply {
    Bytes(Vec<u8>),
    /// OSC 4/10/11/12: answered with the terminal's colours, which the listener can't read.
    Color(usize, ColorFormat),
}

/// State shared by the engine handle, the emulator's event listener and the I/O threads.
/// Lock order: `term` before any lock in here.
struct Outbox {
    events: Sender<EngineEvent>,
    input: Mutex<Option<Sender<Vec<u8>>>>,
    appearance: RwLock<TerminalAppearance>,
    size: Mutex<GridSize>,
    waker: Mutex<Option<Waker>>,
    /// Answers queued in the order their queries arrived, written together after each chunk.
    ///
    /// Order matters: programs that ask for a colour (OSC 11) follow it with a query every
    /// terminal answers (`ESC[6n` or `ESC[c`) and stop reading at that answer. A colour answered
    /// after it is never read, and the shell gets it as typed text (`11;rgb:0000/0000/0000`).
    replies: Mutex<Vec<Reply>>,
}

impl Outbox {
    fn emit(&self, event: EngineEvent) {
        // The receiver may be gone (UI closed the pane); nothing to do then.
        let _ = self.events.send(event);
    }

    fn write(&self, bytes: Vec<u8>) -> bool {
        lock(&self.input)
            .as_ref()
            .is_some_and(|tx| tx.send(bytes).is_ok())
    }

    fn wake(&self) {
        let waker = lock(&self.waker).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn appearance(&self) -> TerminalAppearance {
        self.appearance
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Receives alacritty's callbacks; runs with the terminal locked, so it never touches `term`.
#[derive(Clone)]
struct Listener(Arc<Outbox>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let outbox = &self.0;
        match event {
            Event::Title(title) => outbox.emit(EngineEvent::Title(title)),
            Event::ResetTitle => outbox.emit(EngineEvent::Title(String::new())),
            Event::Bell => outbox.emit(EngineEvent::Bell),
            Event::ClipboardStore(_, text) => outbox.emit(EngineEvent::ClipboardStore(text)),
            Event::PtyWrite(text) => lock(&outbox.replies).push(Reply::Bytes(text.into_bytes())),
            // Needs the terminal's own colour overrides: resolved when the replies are written.
            Event::ColorRequest(index, format) => {
                lock(&outbox.replies).push(Reply::Color(index, format))
            }
            Event::TextAreaSizeRequest(format) => {
                let size = *lock(&outbox.size);
                let window = WindowSize {
                    num_lines: size.rows,
                    num_cols: size.cols,
                    cell_width: 0,
                    cell_height: 0,
                };
                lock(&outbox.replies).push(Reply::Bytes(format(window).into_bytes()));
            }
            // Clipboard reads (OSC 52 paste) are refused: output must not read the pasteboard.
            Event::ClipboardLoad(..)
            | Event::MouseCursorDirty
            | Event::CursorBlinkingChange
            | Event::Wakeup
            | Event::Exit
            | Event::ChildExit(_) => {}
        }
    }
}

struct Running {
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    master_fd: Option<i32>,
}

/// The terminal engine: a shell on a PTY, emulated by `alacritty_terminal`.
///
/// A reader thread feeds PTY output to both the emulator and an [`OscScanner`], interleaved so
/// every [`EngineEvent::Shell`] carries the exact cursor row, then calls the [`Waker`].
/// Input goes through a writer thread, so [`send`](TerminalEngine::send) never blocks.
pub struct PtyTerminal {
    term: Arc<Mutex<Term<Listener>>>,
    outbox: Arc<Outbox>,
    running: Option<Running>,
    scrollback: usize,
}

impl PtyTerminal {
    /// Creates an idle engine and the receiver for its events. Call [`start`](TerminalEngine::start) next.
    pub fn new(options: PtyTerminalOptions) -> (Self, Receiver<EngineEvent>) {
        let (events, receiver) = mpsc::channel();
        let size = GridSize::new(options.size.cols, options.size.rows);
        let config = Config {
            scrolling_history: options.scrollback,
            default_cursor_style: cursor_style(&options.appearance),
            ..Config::default()
        };
        let outbox = Arc::new(Outbox {
            events,
            input: Mutex::new(None),
            appearance: RwLock::new(options.appearance),
            size: Mutex::new(size),
            waker: Mutex::new(None),
            replies: Mutex::new(Vec::new()),
        });
        let term = Term::new(config, &size, Listener(Arc::clone(&outbox)));
        (
            Self {
                term: Arc::new(Mutex::new(term)),
                outbox,
                running: None,
                scrollback: options.scrollback,
            },
            receiver,
        )
    }

    /// Sets (or clears) the redraw callback; invoked from the reader thread.
    pub fn set_waker(&self, waker: Option<Waker>) {
        *lock(&self.outbox.waker) = waker;
    }

    fn term(&self) -> MutexGuard<'_, Term<Listener>> {
        lock(&self.term)
    }

    /// Current grid size.
    pub fn size(&self) -> GridSize {
        *lock(&self.outbox.size)
    }

    /// The visible viewport (honoring scrollback position).
    pub fn snapshot(&self) -> GridSnapshot {
        let appearance = self.outbox.appearance();
        let term = self.term();
        let top = snapshot::top_visible_row(&term);
        snapshot::build(&term, top..top + term.grid().screen_lines(), &appearance)
    }

    /// Arbitrary absolute rows (e.g. for a minimap or search results).
    pub fn snapshot_rows(&self, rows: Range<usize>) -> GridSnapshot {
        let appearance = self.outbox.appearance();
        snapshot::build(&self.term(), rows, &appearance)
    }

    /// Input-relevant terminal modes (DECCKM, bracketed paste, …).
    pub fn modes(&self) -> TerminalModes {
        TerminalModes::from_term(*self.term().mode())
    }

    /// Encodes a key press for the current modes and sends it.
    pub fn send_key(&self, key: &Key, mods: Modifiers) -> Result<(), EngineError> {
        let bytes = encode_key(key, mods, self.modes().app_cursor);
        if bytes.is_empty() {
            Ok(())
        } else {
            self.send(&bytes)
        }
    }

    /// Sends a paste, bracketed if the program enabled it.
    pub fn paste(&self, text: &str) -> Result<(), EngineError> {
        self.send(&encode_paste(text, self.modes().bracketed_paste))
    }

    /// Scrolls the viewport by `delta` lines (positive = back into history).
    pub fn scroll_lines(&self, delta: i32) {
        self.term().scroll_display(Scroll::Delta(delta));
    }

    /// A mouse wheel or trackpad scroll of `lines` whole lines (positive = toward older output)
    /// over 0-based cell (`col`, `row`), routed as xterm and Alacritty do:
    ///
    /// - a program that asked for mouse reports (vim, htop) gets wheel reports, unless Shift is
    ///   held, which keeps the wheel for the terminal;
    /// - on the alternate screen (less, man) with alternate scroll on, arrow keys;
    /// - otherwise the viewport moves through scrollback.
    pub fn wheel(&self, lines: i32, col: usize, row: usize, mods: Modifiers) {
        if lines == 0 {
            return;
        }
        let modes = self.modes();
        let up = lines > 0;
        let count = lines.unsigned_abs() as usize;
        // A failed write means the shell has gone; the Exited event reports that.
        if modes.mouse_reporting && !mods.shift {
            let _ = self.send(&encode_mouse_wheel(
                up,
                count,
                col,
                row,
                mods,
                modes.sgr_mouse,
            ));
        } else if modes.alt_screen && modes.alternate_scroll {
            let key = if up { Key::Up } else { Key::Down };
            let _ =
                self.send(&encode_key(&key, Modifiers::default(), modes.app_cursor).repeat(count));
        } else {
            self.scroll_lines(lines);
        }
    }

    /// Processes `bytes` as if the PTY had produced them, without a shell: demo sessions and
    /// headless snapshots. OSC 133 marks become [`EngineEvent::Shell`] events as usual.
    pub fn feed(&self, bytes: &[u8]) {
        let mut state = ReaderState {
            term: Arc::clone(&self.term),
            outbox: Arc::clone(&self.outbox),
            processor: ansi::Processor::new(),
            scanner: OscScanner::new(),
            master_fd: None,
            held_marks: Vec::new(),
        };
        state.process(bytes);
    }

    /// Starts a selection at absolute `row`, `col`. `right_half` says the press landed in the
    /// right half of the cell, so a drag back over it leaves the cell out, as in other terminals.
    pub fn begin_selection(&self, kind: SelectionKind, row: usize, col: usize, right_half: bool) {
        let mut term = self.term();
        let Some(point) = point_at(&term, row, col) else {
            return;
        };
        let ty = match kind {
            SelectionKind::Cells => SelectionType::Simple,
            SelectionKind::Words => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(ty, point, side(right_half)));
    }

    /// Moves the selection's free end to absolute `row`, `col` (a drag, or Shift-click). Without
    /// a selection, starts one there.
    pub fn extend_selection(&self, row: usize, col: usize, right_half: bool) {
        let mut term = self.term();
        let Some(point) = point_at(&term, row, col) else {
            return;
        };
        match term.selection.as_mut() {
            Some(selection) => selection.update(point, side(right_half)),
            None => {
                term.selection = Some(Selection::new(
                    SelectionType::Simple,
                    point,
                    side(right_half),
                ));
            }
        }
    }

    /// Selects every line, scrollback included.
    pub fn select_all(&self) {
        let mut term = self.term();
        let last = term.grid().total_lines().saturating_sub(1);
        let (Some(first), Some(end)) = (point_at(&term, 0, 0), point_at(&term, last, 0)) else {
            return;
        };
        let mut selection = Selection::new(SelectionType::Lines, first, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
    }

    /// Drops the selection.
    pub fn clear_selection(&self) {
        self.term().selection = None;
    }

    /// The selected text, `None` without a selection or when it covers nothing.
    pub fn selection_text(&self) -> Option<String> {
        let term = self.term();
        if term.selection.as_ref().is_none_or(Selection::is_empty) {
            return None;
        }
        term.selection_to_string().filter(|t| !t.is_empty())
    }

    /// Returns to the live screen.
    pub fn scroll_to_bottom(&self) {
        self.term().scroll_display(Scroll::Bottom);
    }

    fn spawn(&mut self, plan: &LaunchPlan) -> Result<(), EngineError> {
        if !is_executable(Path::new(&plan.executable)) {
            return Err(EngineError::ShellNotExecutable(plan.executable.clone()));
        }
        let size = self.size();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| EngineError::Pty(e.to_string()))?;
        let child = pair
            .slave
            .spawn_command(command(plan))
            .map_err(|e| EngineError::Pty(e.to_string()))?;
        // The parent must not keep the slave open, or the reader never sees EOF when the shell exits.
        drop(pair.slave);

        let master = pair.master;
        let reader = master
            .try_clone_reader()
            .map_err(|e| EngineError::Pty(e.to_string()))?;
        let writer = master
            .take_writer()
            .map_err(|e| EngineError::Pty(e.to_string()))?;
        let master_fd = master_fd(master.as_ref());
        let pid = child.process_id();
        let killer = child.clone_killer();

        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
        thread::Builder::new()
            .name("glasshouse-pty-writer".into())
            .spawn(move || write_loop(writer, input_rx))?;
        *lock(&self.outbox.input) = Some(input_tx);

        let reader_state = ReaderState {
            term: Arc::clone(&self.term),
            outbox: Arc::clone(&self.outbox),
            processor: ansi::Processor::new(),
            scanner: OscScanner::new(),
            master_fd,
            held_marks: Vec::new(),
        };
        thread::Builder::new()
            .name("glasshouse-pty-reader".into())
            .spawn(move || {
                reader_state.run(reader, child);
            })?;

        self.running = Some(Running {
            master: Mutex::new(master),
            killer: Mutex::new(killer),
            pid,
            master_fd,
        });
        Ok(())
    }
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

/// The grid point of absolute `row`, `col`, clamped onto the grid's columns.
fn point_at<T>(term: &Term<T>, row: usize, col: usize) -> Option<Point> {
    let line = snapshot::grid_line(term, row)?;
    let last = term.grid().columns().saturating_sub(1);
    Some(Point::new(line, Column(col.min(last))))
}

impl TerminalEngine for PtyTerminal {
    fn start(&mut self, plan: &LaunchPlan) -> Result<(), EngineError> {
        if self.running.is_some() {
            return Err(EngineError::AlreadyStarted);
        }
        self.spawn(plan)
    }

    fn send(&self, bytes: &[u8]) -> Result<(), EngineError> {
        if self.outbox.write(bytes.to_vec()) {
            Ok(())
        } else {
            Err(EngineError::NotRunning)
        }
    }

    fn resize(&self, size: GridSize) -> Result<(), EngineError> {
        let size = GridSize::new(size.cols, size.rows);
        if let Some(running) = &self.running {
            lock(&running.master)
                .resize(PtySize {
                    rows: size.rows,
                    cols: size.cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| EngineError::Pty(e.to_string()))?;
        }
        {
            let mut term = self.term();
            term.resize(size);
            *lock(&self.outbox.size) = size;
        }
        self.outbox.emit(EngineEvent::Resized {
            cols: size.cols,
            rows: size.rows,
        });
        self.outbox.wake();
        Ok(())
    }

    fn terminate(&self) {
        let Some(running) = &self.running else { return };
        #[cfg(unix)]
        if let Some(pid) = running
            .pid
            .and_then(|p| libc::pid_t::try_from(p).ok())
            .filter(|p| *p > 0)
        {
            // SAFETY: kill(2) has no memory-safety preconditions. SIGHUP, like closing a Terminal.app tab.
            unsafe { libc::kill(pid, libc::SIGHUP) };
            return;
        }
        let _ = lock(&running.killer).kill();
    }

    fn pty_master_fd(&self) -> Option<i32> {
        self.running.as_ref().and_then(|r| r.master_fd)
    }

    fn shell_pid(&self) -> Option<u32> {
        self.running.as_ref().and_then(|r| r.pid)
    }

    fn cursor_absolute_row(&self) -> usize {
        let term = self.term();
        snapshot::absolute_row(&term, term.grid().cursor.point.line)
    }

    fn total_rows(&self) -> usize {
        self.term().grid().total_lines()
    }

    fn top_visible_row(&self) -> usize {
        snapshot::top_visible_row(&self.term())
    }

    fn scroll_to_absolute_row(&self, row: usize) {
        let mut term = self.term();
        let history = term.grid().history_size();
        let desired_offset = history.saturating_sub(row);
        let current = term.grid().display_offset();
        let delta =
            i64::try_from(desired_offset).unwrap_or(i64::MAX) - i64::try_from(current).unwrap_or(0);
        term.scroll_display(Scroll::Delta(i32::try_from(delta).unwrap_or(0)));
    }

    fn text(&self, from_row: usize, to_row: usize) -> String {
        if to_row <= from_row {
            return String::new();
        }
        snapshot::text(&self.term(), from_row, to_row)
    }

    fn apply(&self, appearance: &TerminalAppearance) {
        *self
            .outbox
            .appearance
            .write()
            .unwrap_or_else(PoisonError::into_inner) = appearance.clone();
        let mut term = self.term();
        let config = Config {
            scrolling_history: self.scrollback,
            default_cursor_style: cursor_style(appearance),
            ..Config::default()
        };
        term.set_options(config);
        drop(term);
        self.outbox.wake();
    }
}

impl Drop for PtyTerminal {
    fn drop(&mut self) {
        // Closing the input channel ends the writer thread; dropping the master hangs up the shell.
        *lock(&self.outbox.input) = None;
    }
}

fn cursor_style(appearance: &TerminalAppearance) -> CursorStyle {
    let shape = match appearance.cursor_shape {
        TerminalCursorShape::Block => CursorShape::Block,
        TerminalCursorShape::Underline => CursorShape::Underline,
        TerminalCursorShape::Bar => CursorShape::Beam,
    };
    CursorStyle {
        shape,
        blinking: appearance.cursor_blink,
    }
}

fn command(plan: &LaunchPlan) -> CommandBuilder {
    let name = Path::new(&plan.executable)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&plan.executable);
    let login = plan.args.is_empty() && plan.exec_name == format!("-{name}");
    // portable-pty can only set a custom argv[0] for its "default program", which execs $SHELL as
    // a login shell with argv[0] = "-<basename>" — exactly the login case. Otherwise argv[0] is the path.
    let mut cmd = if login {
        CommandBuilder::new_default_prog()
    } else {
        CommandBuilder::new(&plan.executable)
    };
    cmd.args(&plan.args);
    cmd.env_clear();
    for (key, value) in &plan.environment {
        cmd.env(key, value);
    }
    if login {
        cmd.env("SHELL", &plan.executable);
    }
    cmd
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_absolute()
        && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn master_fd(master: &dyn MasterPty) -> Option<i32> {
    master.as_raw_fd()
}

#[cfg(not(unix))]
fn master_fd(_master: &dyn MasterPty) -> Option<i32> {
    None
}

fn write_loop(mut writer: Box<dyn Write + Send>, input: Receiver<Vec<u8>>) {
    for bytes in input {
        if writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
    }
}

struct ReaderState {
    term: Arc<Mutex<Term<Listener>>>,
    outbox: Arc<Outbox>,
    processor: ansi::Processor,
    scanner: OscScanner,
    master_fd: Option<i32>,
    /// OSC 133 marks seen inside a synchronized update. The emulator holds the update's bytes
    /// (and the titles in them) until it ends, so the marks wait too, to stay in order.
    held_marks: Vec<ShellEvent>,
}

impl ReaderState {
    fn run(
        mut self,
        mut reader: Box<dyn Read + Send>,
        mut child: Box<dyn portable_pty::Child + Send + Sync>,
    ) {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // A synchronized update (DECSET 2026) buffers output until it ends or times out; alacritty
            // leaves the timeout to the event loop, which is us.
            if let Some(deadline) = self.processor.sync_timeout().sync_timeout()
                && !self.wait_readable(deadline)
            {
                self.end_sync();
                continue;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.process(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // EIO on Linux once the shell side closes.
                Err(_) => break,
            }
        }
        *lock(&self.outbox.input) = None;
        let code = child.wait().ok().and_then(|status| {
            if status.signal().is_some() {
                None
            } else {
                i32::try_from(status.exit_code()).ok()
            }
        });
        self.outbox.emit(EngineEvent::Exited { code });
        self.outbox.wake();
    }

    /// Ends a synchronized update that timed out: applies the output it held back and answers
    /// the queries in it (a program may be waiting on `ESC[6n` sent inside the update).
    fn end_sync(&mut self) {
        {
            let mut term = lock(&self.term);
            self.processor.stop_sync(&mut *term);
            Self::release_marks(&mut self.held_marks, &self.processor, &self.outbox, &term);
            self.write_replies(&term);
        }
        self.outbox.emit(EngineEvent::OutputActivity);
        self.outbox.wake();
    }

    fn process(&mut self, chunk: &[u8]) {
        {
            let mut term = lock(&self.term);
            let mut start = 0;
            for (i, &byte) in chunk.iter().enumerate() {
                if let Some(event) = self.scanner.scan_byte(byte) {
                    self.processor.advance(&mut *term, &chunk[start..=i]);
                    start = i + 1;
                    // Sent now, not after the chunk: the emulator sends titles as it parses, and
                    // a title must stay in order with the marks around it.
                    self.held_marks.push(event);
                    Self::release_marks(&mut self.held_marks, &self.processor, &self.outbox, &term);
                }
            }
            self.processor.advance(&mut *term, &chunk[start..]);
            Self::release_marks(&mut self.held_marks, &self.processor, &self.outbox, &term);
            self.write_replies(&term);
        }
        self.outbox.emit(EngineEvent::OutputActivity);
        self.outbox.wake();
    }

    /// Sends the held marks unless a synchronized update still holds the bytes around them.
    /// A mark held through an update gets the cursor row at the update's end.
    fn release_marks(
        held: &mut Vec<ShellEvent>,
        processor: &ansi::Processor,
        outbox: &Outbox,
        term: &Term<Listener>,
    ) {
        if held.is_empty() || processor.sync_timeout().sync_timeout().is_some() {
            return;
        }
        let row = snapshot::absolute_row(term, term.grid().cursor.point.line);
        for event in held.drain(..) {
            outbox.emit(EngineEvent::Shell { event, row });
        }
    }

    /// Writes the chunk's answers in the order their queries came, as one write.
    fn write_replies(&self, term: &Term<Listener>) {
        let replies = std::mem::take(&mut *lock(&self.outbox.replies));
        if replies.is_empty() {
            return;
        }
        let appearance = self.outbox.appearance();
        let palette = Palette {
            colors: term.colors(),
            appearance: &appearance,
        };
        let mut out = Vec::new();
        for reply in replies {
            match reply {
                Reply::Bytes(bytes) => out.extend(bytes),
                Reply::Color(index, format) => {
                    let [r, g, b] = palette.index(index).to_rgb8();
                    out.extend(format(Rgb { r, g, b }).into_bytes());
                }
            }
        }
        self.outbox.write(out);
    }

    /// Waits until the PTY is readable or `deadline` passes; true if readable.
    #[cfg(unix)]
    fn wait_readable(&self, deadline: Instant) -> bool {
        let Some(fd) = self.master_fd else {
            return true;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid pollfd array of length 1 for the duration of the call.
        let n = unsafe { libc::poll(&mut pfd, 1, timeout) };
        n != 0
    }

    #[cfg(not(unix))]
    fn wait_readable(&self, _deadline: Instant) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine without a shell whose answers to queries land in the returned receiver.
    fn engine() -> (PtyTerminal, Receiver<Vec<u8>>) {
        let (engine, _events) = PtyTerminal::new(PtyTerminalOptions::default());
        let (tx, rx) = mpsc::channel();
        *lock(&engine.outbox.input) = Some(tx);
        (engine, rx)
    }

    fn answers(rx: &Receiver<Vec<u8>>) -> String {
        String::from_utf8(rx.try_iter().flatten().collect()).expect("UTF-8 answers")
    }

    /// termenv (gh, glow, lazygit…) asks for the background with OSC 11, then sends a cursor
    /// position query and reads up to its answer. The colour has to come first.
    #[test]
    fn a_colour_query_should_be_answered_before_the_query_after_it() {
        let (engine, rx) = engine();
        engine.feed(b"\x1b]11;?\x1b\\\x1b[6n");
        let out = answers(&rx);
        let colour = out.find("\x1b]11;rgb:").expect("a colour answer");
        let cursor = out.find("\x1b[1;1R").expect("a cursor position answer");
        assert!(colour < cursor, "answered out of order: {out:?}");
    }

    #[test]
    fn device_attributes_after_a_foreground_query_should_come_second() {
        let (engine, rx) = engine();
        engine.feed(b"\x1b]10;?\x07\x1b[c");
        let out = answers(&rx);
        let colour = out.find("\x1b]10;rgb:").expect("a colour answer");
        let attributes = out.find("\x1b[?").expect("a device attributes answer");
        assert!(colour < attributes, "answered out of order: {out:?}");
    }

    /// A synchronized update (DECSET 2026) holds its output back; when it times out, the
    /// queries inside it still get their answers, without waiting for more output.
    #[test]
    fn a_query_inside_a_timed_out_synchronized_update_should_be_answered() {
        let (engine, rx) = engine();
        let mut reader = ReaderState {
            term: Arc::clone(&engine.term),
            outbox: Arc::clone(&engine.outbox),
            processor: ansi::Processor::new(),
            scanner: OscScanner::new(),
            master_fd: None,
            held_marks: Vec::new(),
        };
        reader.process(b"\x1b[?2026h\x1b]11;?\x07\x1b[6n");
        assert_eq!(answers(&rx), "", "held back until the update ends");
        reader.end_sync();
        let out = answers(&rx);
        let colour = out.find("\x1b]11;rgb:").expect("a colour answer");
        let cursor = out.find("\x1b[1;1R").expect("a cursor position answer");
        assert!(colour < cursor, "answered out of order: {out:?}");
    }

    fn reader(engine: &PtyTerminal) -> ReaderState {
        ReaderState {
            term: Arc::clone(&engine.term),
            outbox: Arc::clone(&engine.outbox),
            processor: ansi::Processor::new(),
            scanner: OscScanner::new(),
            master_fd: None,
            held_marks: Vec::new(),
        }
    }

    /// Titles and OSC 133 marks, in the order they were sent.
    fn titles_and_marks(rx: &Receiver<EngineEvent>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|e| match e {
                EngineEvent::Title(t) => Some(format!("title {t}")),
                EngineEvent::Shell { event, .. } => Some(format!("{event:?}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_title_should_come_before_the_mark_after_it_in_the_same_chunk() {
        let (engine, rx) = PtyTerminal::new(PtyTerminalOptions::default());
        engine.feed(b"\x1b]133;C\x07\x1b]0;vim\x07\x1b]133;D;0\x07");
        let events = titles_and_marks(&rx);
        assert_eq!(events[0], "OutputStart");
        assert_eq!(events[1], "title vim");
        assert!(events[2].starts_with("CommandFinished"), "{events:?}");
    }

    /// A title inside a synchronized update reaches the engine when the update ends; a mark
    /// after it waits for the same moment.
    #[test]
    fn a_mark_after_a_title_in_a_synchronized_update_should_wait_for_its_end() {
        let (engine, rx) = PtyTerminal::new(PtyTerminalOptions::default());
        let mut reader = reader(&engine);
        reader.process(b"\x1b[?2026h\x1b]0;claude\x07\x1b]133;D;0\x07");
        assert_eq!(
            titles_and_marks(&rx),
            Vec::<String>::new(),
            "held until the update ends"
        );
        reader.process(b"\x1b[?2026l");
        let events = titles_and_marks(&rx);
        assert_eq!(events[0], "title claude");
        assert!(events[1].starts_with("CommandFinished"), "{events:?}");
    }

    #[test]
    fn a_mark_in_a_timed_out_synchronized_update_should_follow_its_title() {
        let (engine, rx) = PtyTerminal::new(PtyTerminalOptions::default());
        let mut reader = reader(&engine);
        reader.process(b"\x1b[?2026h\x1b]0;claude\x07\x1b]133;D;0\x07");
        reader.end_sync();
        let events = titles_and_marks(&rx);
        assert_eq!(events[0], "title claude");
        assert!(events[1].starts_with("CommandFinished"), "{events:?}");
    }

    #[test]
    fn queries_split_across_chunks_should_still_be_answered_in_order() {
        let (engine, rx) = engine();
        engine.feed(b"\x1b[6n");
        engine.feed(b"\x1b]11;?\x07");
        let out = answers(&rx);
        assert!(
            out.find("\x1b[1;1R") < out.find("\x1b]11;rgb:"),
            "answered out of order: {out:?}"
        );
    }
}

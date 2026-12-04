use std::{
    io::Write,
    os::fd::OwnedFd,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use libghostty_vt::{screen::Screen, terminal::ScrollViewport};

use crate::{
    Id,
    bus::{Bus, Control, PtyEvent},
    engine::Engine,
    event::{InputEvent, MouseAction, MouseButton, MouseEvent, Size},
    frame::Frame,
    input::{self, Input},
    process_watch::ProcessWatch,
    pty::{Command, Session},
    render::{FrameMeta, Renderer},
    selection::SelectionState,
    transport::{self, Writer},
};

pub struct Pane {
    id: Id,
    /// For resuming reading after [`Pane::stop_reading`].
    pty: tokio::sync::mpsc::Sender<PtyEvent>,
    selection: SelectionState,
    renderer: Renderer,
    input: Input,
    engine: Engine,
    writer: Writer,
    tasks: transport::Tasks,
    pub session: Session,
    exit_code: Option<u8>,
    dropped_replies: usize,
    dropped_reported: bool,
    eof: bool,
    close_at: Option<Instant>,
    retry_at: Option<Instant>,
    exit_reported: Option<Instant>,
    geometry: (u16, u16, u16, u16),
}

impl Pane {
    pub fn new(
        command: &Command,
        id: Id,
        geometry: (u16, u16, (u16, u16)),
        bus: Bus,
        watch: &mut ProcessWatch,
    ) -> Result<Self> {
        let (cols, rows, cell) = geometry;
        let mut engine = Engine::new(cols, rows)?;
        engine.resize(cols, rows, cell.0, cell.1)?;
        let renderer = Renderer::new()?;
        let mut input = Input::new()?;
        input.set_cell_size(cell.0, cell.1);
        let session = Session::spawn_command(command, rows, cols)?;
        let connection = transport::connect(session.raw_fd()?, id, bus.clone())?;
        watch.watch(session.pid(), id)?;
        Ok(Self {
            id,
            pty: bus.pty,
            selection: SelectionState::default(),
            renderer,
            input,
            engine,
            writer: connection.writer,
            tasks: connection.tasks,
            session,
            exit_code: None,
            dropped_replies: 0,
            dropped_reported: false,
            eof: false,
            close_at: None,
            retry_at: None,
            exit_reported: None,
            geometry: (cols, rows, cell.0, cell.1),
        })
    }

    /// A pane over an adopted session (see [`Session::adopt`]), its
    /// emulator primed with `snapshot` (see [`Engine::snapshot`]).
    /// `exit_code` is the shell's when the session was adopted after it was
    /// reaped; such a pane only shows what is left in the PTY. Otherwise the
    /// shell is watched, and an exit that happened before is reported on the
    /// bus like a new one. `pending_input` (see [`Pane::detach`]) is queued
    /// for the PTY before anything else, unless the shell was reaped.
    #[allow(clippy::too_many_arguments)]
    pub fn adopt(
        mut session: Session,
        id: Id,
        size: Size,
        snapshot: &[u8],
        pending_input: &[u8],
        scrollback_bytes: usize,
        exit_code: Option<u8>,
        bus: Bus,
        watch: &mut ProcessWatch,
    ) -> Result<Self> {
        let (cols, rows) = (size.cols.max(1), size.rows.max(1));
        let mut engine = Engine::new(cols, rows)?;
        engine.resize(cols, rows, size.cell_width, size.cell_height)?;
        engine
            .terminal
            .set_scrollback_max_bytes(Some(scrollback_bytes))?;
        engine.prime(snapshot);
        let renderer = Renderer::new()?;
        let mut input = Input::new()?;
        input.set_cell_size(size.cell_width, size.cell_height);
        let mut connection = transport::connect(session.raw_fd()?, id, bus.clone())?;
        if exit_code.is_none() {
            connection.writer.write(pending_input)?;
            watch.watch(session.pid(), id)?;
            // An exit before the watch began may not be reported by it.
            if session.try_wait()?.is_some() {
                let _ = bus.control.send(Control::ChildExited(id));
            }
        }
        Ok(Self {
            id,
            pty: bus.pty,
            selection: SelectionState::default(),
            renderer,
            input,
            engine,
            writer: connection.writer,
            tasks: connection.tasks,
            session,
            exit_code,
            dropped_replies: 0,
            dropped_reported: false,
            eof: false,
            close_at: None,
            retry_at: None,
            exit_reported: None,
            geometry: (cols, rows, size.cell_width, size.cell_height),
        })
    }

    pub fn size(&self) -> Size {
        let (cols, rows, cell_width, cell_height) = self.geometry;
        Size {
            cols,
            rows,
            cell_width,
            cell_height,
        }
    }

    /// Stops reading the PTY; see [`transport::Tasks::stop_reading`].
    pub fn stop_reading(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.tasks.stop_reading()
    }

    /// Reads the PTY again after [`Pane::stop_reading`].
    pub fn resume_reading(&mut self) -> Result<()> {
        self.tasks
            .resume_reading(self.session.raw_fd()?, self.id, self.pty.clone())
    }

    /// Ends the pane without ending its session; see [`Session::detach`].
    /// Queued input is written as far as the PTY takes it without blocking;
    /// the rest is returned, in order, for [`Pane::adopt`].
    pub async fn detach(self) -> (OwnedFd, libc::pid_t, Vec<u8>) {
        let Self {
            writer,
            mut tasks,
            session,
            ..
        } = self;
        drop(writer);
        let pending_input = tasks.stop_writing().await;
        drop(tasks);
        let (master, pid) = session.detach();
        (master, pid, pending_input)
    }

    pub fn output(&mut self, bytes: &[u8]) -> Result<()> {
        self.engine.feed(bytes)?;
        self.replies()
    }

    /// Writes the engine's replies to queries. Replies the input queue has
    /// no room for are dropped (a program that stops reading its input
    /// must not end the terminal) and counted; see
    /// [`Pane::take_dropped_replies`]. So are replies after the writer
    /// stopped on an error, which it reports on the bus itself.
    fn replies(&mut self) -> Result<()> {
        let replies = self.engine.take_replies();
        if replies.is_empty() || self.eof || self.exit_code.is_some() {
            return Ok(());
        }
        match self.writer.write(&replies) {
            Ok(()) => {
                self.dropped_replies = 0;
                self.dropped_reported = false;
            }
            Err(error) if error.is::<transport::QueueFull>() => {
                self.dropped_replies += replies.len();
            }
            Err(_stopped) => {}
        }
        Ok(())
    }

    /// Bytes of replies dropped for a full input queue since replies were
    /// last written, once: then 0 until replies are written and dropped
    /// again. A program that keeps querying is reported once, not per
    /// query.
    pub fn take_dropped_replies(&mut self) -> usize {
        if self.dropped_reported {
            return 0;
        }
        self.dropped_reported = self.dropped_replies > 0;
        self.dropped_replies
    }

    /// Reserves room in the input queue from other threads; see
    /// [`Pane::input_reserved`].
    pub fn input_reserver(&self) -> transport::Reserver {
        self.writer.reserver()
    }

    /// [`Pane::input`], writing into the room `reservation` holds first.
    pub fn input_reserved(
        &mut self,
        event: &InputEvent,
        reservation: transport::Reservation,
    ) -> Result<Option<String>> {
        self.writer.credit(reservation);
        let result = self.input(event);
        self.writer.release_credit();
        result
    }

    pub fn eof(&mut self) {
        self.eof = true;
        self.close_at
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
    }

    pub fn reap(&mut self, watch: &mut ProcessWatch) -> Result<()> {
        let now = Instant::now();
        if self.exit_code.is_some() {
            return Ok(());
        }
        if let Some(status) = self.session.try_wait()? {
            watch.unwatch(self.session.pid())?;
            self.exit_code = Some(status.exit_code().min(255) as u8);
            self.retry_at = None;
            self.close_at = Some(now + Duration::from_millis(30));
        } else {
            let reported = self.exit_reported.get_or_insert(now);
            if now.duration_since(*reported) >= Duration::from_millis(100) {
                bail!("exit notification did not become reapable");
            }
            self.retry_at = Some(now + Duration::from_millis(1));
        }
        Ok(())
    }

    pub fn retry_due(&self) -> bool {
        self.retry_at.is_some_and(|at| Instant::now() >= at)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.close_at.into_iter().chain(self.retry_at).min()
    }

    pub fn closed(&self) -> Option<u8> {
        if self.eof && self.exit_code.is_some()
            || self.close_at.is_some_and(|at| Instant::now() >= at)
        {
            Some(self.exit_code.unwrap_or(0))
        } else {
            None
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell: (u16, u16)) -> Result<()> {
        let geometry = (cols, rows, cell.0, cell.1);
        if self.geometry != geometry {
            self.selection.clear(&self.engine.terminal)?;
            self.session.resize(rows, cols)?;
            self.engine.resize(cols, rows, cell.0, cell.1)?;
            self.input.set_cell_size(cell.0, cell.1);
            self.geometry = geometry;
            self.replies()?;
        }
        Ok(())
    }

    pub fn draw(&mut self, output: &mut impl Write, top: u16, force: bool) -> Result<()> {
        self.renderer
            .draw_at(&self.engine.terminal, output, top, force)
    }

    /// See [`Renderer::frame`].
    pub fn frame(&mut self, full: bool, always: bool) -> Result<Option<Frame>> {
        self.renderer.frame(&self.engine.terminal, full, always)
    }

    /// See [`Renderer::frame_with`].
    pub fn frame_with(
        &mut self,
        meta: FrameMeta,
        full: bool,
        always: bool,
    ) -> Result<Option<Frame>> {
        self.renderer
            .frame_with(&self.engine.terminal, meta, full, always)
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    pub fn focus(&mut self, focused: bool) -> Result<()> {
        if !focused {
            self.selection.cancel_drag();
        }
        self.writer
            .write(&input::focus(&self.engine.terminal, focused)?)
    }

    /// Routes one input event to the child, local selection, or scrollback.
    /// Returns text the user selected for copying, if a selection completed.
    /// Focus and resize events are handled by `focus` and `resize`.
    pub fn input(&mut self, event: &InputEvent) -> Result<Option<String>> {
        match event {
            InputEvent::Key(key) => {
                let bytes = self.input.key(&self.engine.terminal, key)?;
                if !bytes.is_empty() {
                    self.selection.clear(&self.engine.terminal)?;
                    self.engine.terminal.scroll_viewport(ScrollViewport::Bottom);
                    self.writer.write(&bytes)?;
                }
            }
            InputEvent::Paste { text } => {
                self.selection.clear(&self.engine.terminal)?;
                self.engine.terminal.scroll_viewport(ScrollViewport::Bottom);
                self.writer
                    .write(&input::paste(&self.engine.terminal, text)?)?;
            }
            InputEvent::Mouse(mouse) => return self.mouse(mouse),
            InputEvent::Focus { focused } => self.focus(*focused)?,
            InputEvent::Resize(size) => {
                self.resize(size.cols, size.rows, (size.cell_width, size.cell_height))?
            }
        }
        Ok(None)
    }

    /// Mouse reporting goes to the child when it tracks the mouse, unless Alt
    /// is held; otherwise the wheel scrolls the primary screen's history and
    /// the left button selects. A completed selection returns its text.
    fn mouse(&mut self, mouse: &MouseEvent) -> Result<Option<String>> {
        if self.engine.terminal.is_mouse_tracking()? && !mouse.mods.alt {
            self.writer
                .write(&self.input.mouse(&self.engine.terminal, mouse)?)?;
            return Ok(None);
        }
        match (mouse.action, mouse.button) {
            (
                MouseAction::Press,
                Some(button @ (MouseButton::WheelUp | MouseButton::WheelDown)),
            ) if self.engine.terminal.active_screen()? == Screen::Primary => {
                let delta = if button == MouseButton::WheelUp {
                    -3
                } else {
                    3
                };
                self.engine
                    .terminal
                    .scroll_viewport(ScrollViewport::Delta(delta));
                Ok(None)
            }
            _ => Ok(self
                .selection
                .mouse(&mut self.engine.terminal, mouse)?
                .map(|text| String::from_utf8_lossy(&text).into_owned())),
        }
    }

    pub fn into_session(self) -> Session {
        self.session
    }
}

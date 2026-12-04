//! Headless terminals: a login shell in a PTY with a Ghostty emulator, driven
//! through a `Send + Sync` handle and drawn by any number of frame viewers.
//!
//! # Threading model
//!
//! Each [`Terminal`] has one owner thread (`tpane-terminal`) that holds every
//! `!Send` Ghostty object for it: emulator, renderer, input encoders and
//! selection. The owner runs `Handle::block_on` on the host's multi-thread
//! Tokio runtime, so the PTY reader/writer and exit-watch tasks run on the
//! runtime's workers while the owner parses output or renders. The owner
//! only works when something happens (PTY output, a request, a timer); an
//! idle terminal costs one parked thread.
//!
//! Handles talk to the owner over an unbounded channel: [`Terminal`] (cheap
//! to clone) sends input and requests, each [`Viewer`] pulls frames. Requests
//! are processed in order, so input sent before a text request is reflected
//! in its result once the child has echoed it.
//!
//! # Frames and viewers
//!
//! Frames are rendered lazily, when a viewer asks for one and the screen
//! changed, so output floods coalesce instead of queueing. A viewer's first
//! frame is full; later ones are incremental (see [`crate::frame`]). Frames
//! rendered while a viewer was not asking are queued for it; a viewer that
//! falls more than [`MAX_QUEUED_FRAMES`] behind, or that dropped a pending
//! `next` future, gets a full frame next instead. While the program holds
//! synchronized output (mode 2026), frames wait for it to finish, for at
//! most [`SYNC_HOLD`].
//!
//! # Lifetime
//!
//! The shell's exit is reported as [`TerminalEvent::Exited`] (and by
//! [`Terminal::wait`]); its process tree is cleaned up then, but the screen
//! stays readable and viewable. Dropping the last [`Terminal`] handle, or
//! [`Terminal::shutdown`], ends the owner thread, terminating the shell and
//! its jobs if still running; viewers then get `None`.
//!
//! # Handing over
//!
//! [`Terminal::detach`] ends the owner thread without ending the shell and
//! hands out its PTY, pid and a VT snapshot of the screen as [`Detached`];
//! [`Terminal::adopt`] makes a terminal of them again, in this process or,
//! after `execve`, in its new image (the shell stays its child; clear
//! `FD_CLOEXEC` on the master first). Output is neither lost nor repeated:
//! what the terminal had read is in the snapshot, the rest is still in the
//! PTY for the adopter. Neither is input: what the PTY had not taken is
//! handed over too, and the adopter writes it first.

use std::{
    collections::{BTreeMap, VecDeque},
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::{mpsc, oneshot, watch},
    time::Instant,
};

use crate::{
    bus::{self, Control, PtyEvent},
    event::{InputEvent, Size},
    frame::Frame,
    pane::Pane,
    process_watch::ProcessWatch,
    pty::{Command, Session},
    render::FrameMeta,
    transport,
};

/// Frames queued for a viewer that is not asking before it is reset to a
/// full frame.
pub const MAX_QUEUED_FRAMES: usize = 16;
/// The longest a program's synchronized output holds back frames.
pub const SYNC_HOLD: Duration = Duration::from_millis(500);

const PANE: crate::Id = 1;

pub struct TerminalOptions {
    pub command: Command,
    pub size: Size,
    /// Scrollback limit in bytes; Ghostty prunes whole pages.
    pub scrollback_bytes: usize,
    /// The runtime for PTY I/O tasks; the current one if `None`.
    pub runtime: Option<Handle>,
}

impl TerminalOptions {
    /// A login shell in `cwd`, 4 MiB of scrollback, the current runtime.
    pub fn new(shell: impl Into<PathBuf>, cwd: impl Into<PathBuf>, size: Size) -> Self {
        Self {
            command: Command::login_shell(shell, cwd),
            size,
            scrollback_bytes: 4 * 1024 * 1024,
            runtime: None,
        }
    }
}

/// Things the host should act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The user completed a mouse selection: put the text on the clipboard.
    Copy(String),
    Bell,
    /// Something failed: a request, or replies to the program's terminal
    /// queries dropped because it does not read its input (reported once
    /// until replies go through again). If the terminal could not go on,
    /// it is shut down ([`Terminal::is_shut_down`]) by the time this is
    /// sent.
    Error(String),
    /// The shell exited. The screen remains readable.
    Exited(ExitStatus),
}

/// How the shell ended. `code` is `None` when it could not be reaped in time
/// (the PTY closed first); `signal` names a terminating signal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExitStatus {
    pub code: Option<u32>,
    pub signal: Option<String>,
}

impl ExitStatus {
    fn new(status: Option<&portable_pty::ExitStatus>) -> Self {
        Self {
            code: status.map(portable_pty::ExitStatus::exit_code),
            signal: status.and_then(|status| status.signal().map(str::to_owned)),
        }
    }

    fn to_pty(&self) -> portable_pty::ExitStatus {
        match &self.signal {
            Some(signal) => portable_pty::ExitStatus::with_signal(signal),
            None => portable_pty::ExitStatus::with_exit_code(self.code.unwrap_or(1)),
        }
    }
}

/// A terminal handed out by [`Terminal::detach`], for [`Terminal::adopt`].
#[derive(Debug)]
pub struct Detached {
    /// The PTY master. `FD_CLOEXEC` is set; it may be non-blocking. Nothing
    /// else in this process holds the master open.
    pub master: OwnedFd,
    pub state: DetachedState,
}

/// Everything of a [`Detached`] terminal but its PTY master; with the
/// `serde` feature it (de)serializes, e.g. to pass it across `execve`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DetachedState {
    /// The shell, a child of this process. Unless `exited`, it is running
    /// or exited and not reaped yet: the adopter detects and reaps it.
    pub pid: i32,
    /// The PTY's and the snapshot's size.
    pub size: Size,
    /// The shell's status if it had been reaped (its orphaned jobs were
    /// terminated then). It may or may not have been reported as
    /// [`TerminalEvent::Exited`] before the detach; the adopter reports it.
    pub exited: Option<ExitStatus>,
    /// VT bytes restoring the screen in a fresh emulator of `size`; see
    /// [`crate::engine::Engine::snapshot`] for what they restore. They hold
    /// everything read from the PTY, nothing that was not.
    pub snapshot: Vec<u8>,
    /// Input sent to the terminal that the PTY had not taken (it would have
    /// blocked), in order; at most 8 MiB. [`Terminal::adopt`] writes it
    /// before any new input, unless `exited`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub pending_input: Vec<u8>,
}

pub struct AdoptOptions {
    pub detached: Detached,
    /// Scrollback limit in bytes; Ghostty prunes whole pages.
    pub scrollback_bytes: usize,
    /// The runtime for PTY I/O tasks; the current one if `None`.
    pub runtime: Option<Handle>,
}

impl AdoptOptions {
    /// 4 MiB of scrollback, the current runtime.
    pub fn new(detached: Detached) -> Self {
        Self {
            detached,
            scrollback_bytes: 4 * 1024 * 1024,
            runtime: None,
        }
    }
}

enum Request {
    Input(InputEvent, Admission),
    Attach(u64),
    Detach(u64),
    Next {
        viewer: u64,
        reply: oneshot::Sender<Arc<Frame>>,
    },
    Text {
        scrollback: bool,
        reply: oneshot::Sender<Result<String>>,
    },
    Hand(oneshot::Sender<Result<Detached>>),
    Shutdown,
}

struct Inner {
    requests: mpsc::UnboundedSender<Request>,
    pid: u32,
    exit: watch::Receiver<Option<ExitStatus>>,
    done: watch::Receiver<bool>,
    viewers: AtomicU64,
    /// Room in the PTY input queue, reserved for each input event.
    input: transport::Reserver,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Shutdown);
    }
}

struct Done(watch::Sender<bool>);

impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// A handle to a headless terminal. `Send + Sync`; clones share the terminal.
#[derive(Clone)]
pub struct Terminal {
    inner: Arc<Inner>,
}

impl Terminal {
    /// Starts the command in a new PTY on a new owner thread. Needs a
    /// multi-thread Tokio runtime (`options.runtime` or the current one).
    /// Events arrive on the returned receiver; dropping it is fine.
    pub async fn spawn(
        options: TerminalOptions,
    ) -> Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
        let runtime = runtime(options.runtime.clone())?;
        Self::launch(runtime, move |events, exit| {
            Owner::start(options, events, exit)
        })
        .await
    }

    /// Takes up a [`Detached`] terminal: its shell, PTY and, through the
    /// snapshot, its screen (without answering the snapshot's queries).
    /// Then everything is as after [`Terminal::spawn`]: viewers start with
    /// a full frame, and the shell's exit is detected, reaped and reported,
    /// also an exit before the adoption. A shell reaped before the detach
    /// is reported as [`TerminalEvent::Exited`] at once; what is left in the
    /// PTY is still shown. The detached terminal's `pending_input` is
    /// written to the PTY before any new input, in order; it is dropped if
    /// the shell had been reaped, like input after an exit. If the adoption
    /// fails, the shell and its jobs are terminated: nothing else could own
    /// them.
    pub async fn adopt(
        options: AdoptOptions,
    ) -> Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
        let AdoptOptions {
            detached: Detached { master, state },
            scrollback_bytes,
            runtime: handle,
        } = options;
        let session = Session::adopt(
            master,
            state.pid,
            state.exited.as_ref().map(ExitStatus::to_pty),
        );
        let runtime = runtime(handle)?;
        Self::launch(runtime, move |events, exit| {
            Owner::adopt(session, state, scrollback_bytes, events, exit)
        })
        .await
    }

    async fn launch(
        runtime: Handle,
        owner: impl FnOnce(
            mpsc::UnboundedSender<TerminalEvent>,
            watch::Sender<Option<ExitStatus>>,
        ) -> Result<Owner>
        + Send
        + 'static,
    ) -> Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
        let (requests, receiver) = mpsc::unbounded_channel();
        let (events, event_receiver) = mpsc::unbounded_channel();
        let (exit_sender, exit) = watch::channel(None);
        let (done_sender, done) = watch::channel(false);
        let (ready, started) = oneshot::channel();
        std::thread::Builder::new()
            .name("tpane-terminal".into())
            .spawn(move || {
                // Reported even if the owner panics, so `shutdown` returns.
                let _done = Done(done_sender);
                let thread_runtime = runtime.clone();
                thread_runtime.block_on(async move {
                    let owner = match owner(events, exit_sender) {
                        Ok(owner) => owner,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return;
                        }
                    };
                    let _ = ready.send(Ok((owner.pid(), owner.pane.input_reserver())));
                    owner.run(receiver).await;
                });
            })
            .context("starting the terminal owner thread")?;
        let (pid, input) = started
            .await
            .map_err(|_| anyhow!("terminal owner thread ended during startup"))??;
        Ok((
            Self {
                inner: Arc::new(Inner {
                    requests,
                    pid,
                    exit,
                    done,
                    viewers: AtomicU64::new(0),
                    input,
                }),
            },
            event_receiver,
        ))
    }

    /// The shell's process ID.
    pub fn pid(&self) -> u32 {
        self.inner.pid
    }

    /// Queues an input event. Fails once the terminal is shut down, and
    /// for a key or paste the PTY's input queue (8 MiB, counting input the
    /// shell has not read yet) has no room for, e.g. a paste for a program
    /// that does not read: then nothing of it is sent, and the terminal
    /// runs on. Other events are always taken: resizes, focus and local
    /// mouse actions apply, and bytes they would send to the program that
    /// do not fit are dropped and reported as [`TerminalEvent::Error`].
    /// After the shell exited, input is ignored.
    pub fn input(&self, event: InputEvent) -> Result<()> {
        let admission = if self.inner.exit.borrow().is_some() {
            Admission::Exited
        } else {
            let reservation = self.inner.input.reserve(input_bound(&event));
            match event {
                InputEvent::Key(_) | InputEvent::Paste { .. } => Admission::Reserved(reservation?),
                _ => reservation.map_or(Admission::BestEffort, Admission::Reserved),
            }
        };
        self.request(Request::Input(event, admission))
    }

    /// Whether the terminal is shut down: its owner stopped, after
    /// [`Terminal::shutdown`], [`Terminal::detach`], dropping the last
    /// handle, or an error that ended it (reported as
    /// [`TerminalEvent::Error`] after this turns true). Then requests fail
    /// or return nothing; [`Terminal::pid`] and the exit status, if the
    /// shell exited before, remain. A terminal whose shell exited is not
    /// shut down until one of these.
    pub fn is_shut_down(&self) -> bool {
        self.inner.requests.is_closed() || *self.inner.done.borrow()
    }

    pub fn resize(&self, size: Size) -> Result<()> {
        self.input(InputEvent::Resize(size))
    }

    /// A new viewer; its first frame is full.
    pub fn attach(&self) -> Result<Viewer> {
        let id = self.inner.viewers.fetch_add(1, Ordering::Relaxed);
        self.request(Request::Attach(id))?;
        Ok(Viewer {
            id,
            requests: self.inner.requests.clone(),
        })
    }

    /// The screen (the active area, wherever the viewport is scrolled) as
    /// plain text, by Ghostty's formatter.
    pub async fn screen_text(&self) -> Result<String> {
        self.text(false).await
    }

    /// Scrollback and screen as plain text, soft-wrapped lines joined.
    pub async fn scrollback_text(&self) -> Result<String> {
        self.text(true).await
    }

    async fn text(&self, scrollback: bool) -> Result<String> {
        let (reply, result) = oneshot::channel();
        self.request(Request::Text { scrollback, reply })?;
        result.await.map_err(|_| anyhow!("terminal is shut down"))?
    }

    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.inner.exit.borrow().clone()
    }

    /// Waits for the shell to exit. Fails if the terminal is shut down
    /// first.
    pub async fn wait(&self) -> Result<ExitStatus> {
        let mut exit = self.inner.exit.clone();
        let status = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| anyhow!("terminal shut down before the shell exited"))?;
        Ok(status.clone().expect("waited for an exit status"))
    }

    /// Ends the owner thread without ending the shell, and hands out the
    /// shell, its PTY and a snapshot of the screen for [`Terminal::adopt`].
    /// Nothing is killed, signalled or closed, and no EOF is written. Input
    /// sent before is written to the PTY as far as it takes it without
    /// blocking; the rest is handed out as `pending_input`, so no input is
    /// lost or written twice. Output
    /// read from the PTY is in the snapshot; output not read yet stays in
    /// the PTY. Afterwards every handle's calls fail and viewers end, as
    /// after [`Terminal::shutdown`].
    ///
    /// Fails if the terminal is shut down (or detached), or if the snapshot
    /// cannot be taken; then the terminal keeps running. Dropping the
    /// future after the owner began detaching terminates the shell.
    pub async fn detach(&self) -> Result<Detached> {
        let (reply, result) = oneshot::channel();
        self.request(Request::Hand(reply))?;
        let detached = result
            .await
            .map_err(|_| anyhow!("terminal is shut down"))??;
        let mut done = self.inner.done.clone();
        let _ = done.wait_for(|done| *done).await;
        Ok(detached)
    }

    /// Terminates the shell and its jobs if still running and ends the
    /// owner thread, waiting for both.
    pub async fn shutdown(&self) {
        let _ = self.inner.requests.send(Request::Shutdown);
        let mut done = self.inner.done.clone();
        let _ = done.wait_for(|done| *done).await;
    }

    fn request(&self, request: Request) -> Result<()> {
        self.inner
            .requests
            .send(request)
            .map_err(|_| anyhow!("terminal is shut down"))
    }
}

/// How an input event was let in.
enum Admission {
    /// With this room in the input queue.
    Reserved(transport::Reservation),
    /// Without room: what it would write to the PTY is dropped if it does
    /// not fit.
    BestEffort,
    /// The shell had exited: ignored.
    Exited,
}

/// At least the bytes `event` encodes to: a paste only replaces bytes, plus
/// two six-byte bracketed-paste delimiters; a key's encoding takes at most
/// eight bytes per byte of its text, plus a fixed part; everything else is
/// a short sequence.
fn input_bound(event: &InputEvent) -> usize {
    match event {
        InputEvent::Paste { text } => text.len() + 12,
        InputEvent::Key(key) => 64 + 8 * key.text.as_ref().map_or(0, String::len),
        _ => 64,
    }
}

fn runtime(runtime: Option<Handle>) -> Result<Handle> {
    let runtime = match runtime {
        Some(runtime) => runtime,
        None => Handle::try_current().context("a terminal needs a Tokio runtime")?,
    };
    if runtime.runtime_flavor() == RuntimeFlavor::CurrentThread {
        bail!("a terminal needs a multi-thread Tokio runtime for PTY I/O");
    }
    Ok(runtime)
}

/// Pulls frames for one viewer. Dropping it detaches.
pub struct Viewer {
    id: u64,
    requests: mpsc::UnboundedSender<Request>,
}

impl Viewer {
    /// The next frame: full first, then incremental, waiting until something
    /// changed. `None` once the terminal is shut down. Cancel-safe: dropping
    /// the future makes the following frame a full one.
    pub async fn next(&mut self) -> Option<Arc<Frame>> {
        let (reply, frame) = oneshot::channel();
        self.requests
            .send(Request::Next {
                viewer: self.id,
                reply,
            })
            .ok()?;
        frame.await.ok()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Detach(self.id));
    }
}

#[derive(Default)]
struct Slot {
    queue: VecDeque<Arc<Frame>>,
    /// The viewer needs a full frame next.
    behind: bool,
    waiting: Option<oneshot::Sender<Arc<Frame>>>,
}

struct Owner {
    pane: Pane,
    watch: ProcessWatch,
    data: mpsc::Receiver<PtyEvent>,
    data_open: bool,
    /// Whether dropped best-effort input was reported.
    input_dropped: bool,
    control: mpsc::UnboundedReceiver<Control>,
    events: mpsc::UnboundedSender<TerminalEvent>,
    exit: watch::Sender<Option<ExitStatus>>,
    exited: bool,
    viewers: BTreeMap<u64, Slot>,
    seq: u64,
    meta: Option<FrameMeta>,
    /// Something may have changed since the last frame.
    changed: bool,
    /// When the program began holding synchronized output.
    sync_since: Option<Instant>,
}

impl Owner {
    fn start(
        options: TerminalOptions,
        events: mpsc::UnboundedSender<TerminalEvent>,
        exit: watch::Sender<Option<ExitStatus>>,
    ) -> Result<Self> {
        let (bus, data, control) = bus::channel();
        let mut watch = ProcessWatch::new(bus.clone())?;
        let size = options.size;
        let mut pane = Pane::new(
            &options.command,
            PANE,
            (
                size.cols.max(1),
                size.rows.max(1),
                (size.cell_width, size.cell_height),
            ),
            bus,
            &mut watch,
        )?;
        pane.engine_mut()
            .terminal
            .set_scrollback_max_bytes(Some(options.scrollback_bytes))?;
        Ok(Self::new(pane, watch, data, control, events, exit))
    }

    fn adopt(
        session: Session,
        state: DetachedState,
        scrollback_bytes: usize,
        events: mpsc::UnboundedSender<TerminalEvent>,
        exit: watch::Sender<Option<ExitStatus>>,
    ) -> Result<Self> {
        let (bus, data, control) = bus::channel();
        let mut watch = ProcessWatch::new(bus.clone())?;
        let exit_code = state
            .exited
            .as_ref()
            .map(|status| status.code.unwrap_or(0).min(255) as u8);
        let pane = Pane::adopt(
            session,
            PANE,
            state.size,
            &state.snapshot,
            &state.pending_input,
            scrollback_bytes,
            exit_code,
            bus,
            &mut watch,
        )?;
        let mut owner = Self::new(pane, watch, data, control, events, exit);
        if let Some(status) = state.exited {
            owner.exited = true;
            owner.exit.send_replace(Some(status.clone()));
            let _ = owner.events.send(TerminalEvent::Exited(status));
        }
        Ok(owner)
    }

    fn new(
        pane: Pane,
        watch: ProcessWatch,
        data: mpsc::Receiver<PtyEvent>,
        control: mpsc::UnboundedReceiver<Control>,
        events: mpsc::UnboundedSender<TerminalEvent>,
        exit: watch::Sender<Option<ExitStatus>>,
    ) -> Self {
        Self {
            pane,
            watch,
            data,
            data_open: true,
            input_dropped: false,
            control,
            events,
            exit,
            exited: false,
            viewers: BTreeMap::new(),
            seq: 0,
            meta: None,
            changed: true,
            sync_since: None,
        }
    }

    fn pid(&self) -> u32 {
        self.pane.session.pid() as u32
    }

    async fn run(mut self, mut requests: mpsc::UnboundedReceiver<Request>) {
        // `requests.close()`: from then on handles refuse requests and
        // report being shut down; done before anything is reported.
        loop {
            match self.serve(&mut requests).await {
                Ok(None) => break,
                Ok(Some(reply)) => {
                    // A caller that is gone has nothing to take the shell.
                    if reply.is_closed() {
                        continue;
                    }
                    match self.prepare_detach().await {
                        Ok(snapshot) => {
                            requests.close();
                            return self.detach(snapshot, reply).await;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
                Err(error) => {
                    requests.close();
                    let _ = self.events.send(TerminalEvent::Error(format!("{error:#}")));
                    break;
                }
            }
        }
        requests.close();
        let _ = self.watch.unwatch(self.pane.session.pid());
        self.pane.session.terminate();
    }

    /// Serves requests and PTY events until a shutdown (`None`) or a detach
    /// request.
    async fn serve(
        &mut self,
        requests: &mut mpsc::UnboundedReceiver<Request>,
    ) -> Result<Option<oneshot::Sender<Result<Detached>>>> {
        let mut batch = Vec::with_capacity(64);
        {
            loop {
                let wanted =
                    self.changed && self.viewers.values().any(|slot| slot.waiting.is_some());
                let sync_until = self.sync_since.map(|since| since + SYNC_HOLD);
                let render = wanted && sync_until.is_none_or(|until| Instant::now() >= until);
                let deadline = (!self.exited)
                    .then(|| self.pane.deadline())
                    .flatten()
                    .map(Instant::from_std);
                tokio::select! {
                    biased;
                    request = requests.recv() => match request {
                        None | Some(Request::Shutdown) => return Ok(None),
                        Some(Request::Hand(reply)) => return Ok(Some(reply)),
                        Some(request) => self.request(request)?,
                    },
                    Some(event) = self.control.recv() => self.pane_control(event)?,
                    count = self.data.recv_many(&mut batch, 64), if self.data_open => {
                        if count == 0 {
                            self.data_open = false;
                        }
                        for event in batch.drain(..) {
                            self.data(event)?;
                        }
                    }
                    _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                        self.timeout()?;
                    }
                    _ = tokio::time::sleep_until(sync_until.unwrap_or_else(Instant::now)), if wanted && !render => {}
                    _ = std::future::ready(()), if render => self.broadcast()?,
                }
            }
        }
    }

    /// Stops reading the PTY, takes in everything read, and snapshots the
    /// screen. On failure, reads again.
    async fn prepare_detach(&mut self) -> Result<Vec<u8>> {
        let mut result = Ok(());
        if let Some(mut reader) = self.pane.stop_reading() {
            loop {
                tokio::select! {
                    biased;
                    event = self.data.recv(), if self.data_open => match event {
                        Some(event) if result.is_ok() => result = self.data(event),
                        Some(_) => {}
                        None => self.data_open = false,
                    },
                    _ = &mut reader => break,
                }
            }
        }
        while let Ok(event) = self.data.try_recv() {
            if result.is_ok() {
                result = self.data(event);
            }
        }
        let result = result.and_then(|()| self.pane.engine().snapshot());
        if result.is_err() {
            // The snapshot may have cleared the dirty flags.
            for slot in self.viewers.values_mut() {
                slot.behind = true;
                slot.queue.clear();
            }
            if let Err(error) = self.pane.resume_reading() {
                let _ = self.events.send(TerminalEvent::Error(format!(
                    "reading the PTY again after a failed detach: {error:#}"
                )));
            }
        }
        result
    }

    /// Hands the shell and PTY to `reply`, without ending either.
    async fn detach(mut self, snapshot: Vec<u8>, reply: oneshot::Sender<Result<Detached>>) {
        let exited = if self.exited {
            self.exit.borrow().clone()
        } else {
            // Reaped now or before: the adopter could not reap it.
            match self.pane.session.try_wait() {
                Ok(Some(status)) => Some(ExitStatus::new(Some(&status))),
                _ => None,
            }
        };
        let _ = self.watch.unwatch(self.pane.session.pid());
        let size = self.pane.size();
        let (master, pid, pending_input) = self.pane.detach().await;
        let detached = Detached {
            master,
            state: DetachedState {
                pid,
                size,
                exited,
                snapshot,
                pending_input,
            },
        };
        if let Err(Ok(detached)) = reply.send(Ok(detached)) {
            // The caller is gone: end the shell as a shutdown would.
            let exited = detached.state.exited.as_ref().map(ExitStatus::to_pty);
            drop(Session::adopt(detached.master, detached.state.pid, exited));
        }
    }

    fn request(&mut self, request: Request) -> Result<()> {
        match request {
            Request::Input(event, admission) => {
                if self.exited {
                    return Ok(());
                }
                self.changed = true;
                let result = match admission {
                    Admission::Reserved(reservation) => {
                        self.input_dropped = false;
                        self.pane.input_reserved(&event, reservation)
                    }
                    Admission::BestEffort => match self.pane.input(&event) {
                        // Reported once until input fits again.
                        Err(error) if error.is::<transport::QueueFull>() => {
                            if std::mem::replace(&mut self.input_dropped, true) {
                                Ok(None)
                            } else {
                                Err(error.context("dropping mouse and focus reports"))
                            }
                        }
                        result => result,
                    },
                    Admission::Exited => return Ok(()),
                };
                self.report_dropped_replies();
                match result {
                    Ok(Some(text)) => {
                        let _ = self.events.send(TerminalEvent::Copy(text));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = self.events.send(TerminalEvent::Error(format!("{error:#}")));
                    }
                }
            }
            Request::Attach(id) => {
                self.viewers.insert(
                    id,
                    Slot {
                        behind: true,
                        ..Slot::default()
                    },
                );
            }
            Request::Detach(id) => {
                self.viewers.remove(&id);
            }
            Request::Next { viewer, reply } => self.next(viewer, reply)?,
            Request::Text { scrollback, reply } => {
                let engine = self.pane.engine();
                let _ = reply.send(if scrollback {
                    engine.all_text(true)
                } else {
                    engine.screen_text()
                });
            }
            Request::Hand(_) | Request::Shutdown => unreachable!("handled by the loop"),
        }
        Ok(())
    }

    fn next(&mut self, viewer: u64, reply: oneshot::Sender<Arc<Frame>>) -> Result<()> {
        let Some(slot) = self.viewers.get_mut(&viewer) else {
            return Ok(());
        };
        if !slot.behind {
            if let Some(frame) = slot.queue.pop_front() {
                if reply.send(frame).is_err() {
                    slot.behind = true;
                    slot.queue.clear();
                }
            } else {
                slot.waiting = Some(reply);
            }
            return Ok(());
        }
        // Bring every other viewer up to date first, so the full frame is
        // the state at `seq` and incremental frames continue from it.
        if self.changed {
            self.broadcast()?;
        }
        let mut frame = self
            .pane
            .frame(true, true)?
            .expect("a forced frame always renders");
        frame.seq = self.seq;
        let slot = self.viewers.get_mut(&viewer).expect("checked above");
        slot.queue.clear();
        slot.behind = reply.send(Arc::new(frame)).is_err();
        Ok(())
    }

    /// Renders pending changes once and hands the frame to every viewer.
    fn broadcast(&mut self) -> Result<()> {
        self.changed = false;
        let meta = FrameMeta::read(&self.pane.engine().terminal)?;
        let resized = self
            .meta
            .as_ref()
            .is_none_or(|last| (last.cols, last.rows) != (meta.cols, meta.rows));
        let always = self.meta.as_ref() != Some(&meta);
        let Some(mut frame) = self.pane.frame_with(meta.clone(), resized, always)? else {
            return Ok(());
        };
        self.seq += 1;
        frame.seq = self.seq;
        self.meta = Some(meta);
        let frame = Arc::new(frame);
        for slot in self.viewers.values_mut() {
            if slot.behind {
                continue;
            }
            if let Some(reply) = slot.waiting.take() {
                if reply.send(Arc::clone(&frame)).is_err() {
                    slot.behind = true;
                }
            } else if slot.queue.len() >= MAX_QUEUED_FRAMES {
                slot.queue.clear();
                slot.behind = true;
            } else {
                slot.queue.push_back(Arc::clone(&frame));
            }
        }
        Ok(())
    }

    fn report_dropped_replies(&mut self) {
        let dropped = self.pane.take_dropped_replies();
        if dropped > 0 {
            let _ = self.events.send(TerminalEvent::Error(format!(
                "dropping replies to terminal queries ({dropped} bytes so far): the PTY input queue is full"
            )));
        }
    }

    fn data(&mut self, event: PtyEvent) -> Result<()> {
        match event {
            PtyEvent::Output { bytes, .. } => {
                self.changed = true;
                self.pane.output(&bytes)?;
                self.report_dropped_replies();
                if self.pane.engine_mut().take_bell() {
                    let _ = self.events.send(TerminalEvent::Bell);
                }
                let sync = self
                    .pane
                    .engine()
                    .terminal
                    .mode(crate::vt::terminal::Mode::SYNC_OUTPUT)?;
                match (sync, self.sync_since) {
                    (true, None) => self.sync_since = Some(Instant::now()),
                    (false, Some(_)) => self.sync_since = None,
                    _ => {}
                }
            }
            PtyEvent::Eof(_) | PtyEvent::ReadError { .. } => {
                self.pane.eof();
                self.settle();
            }
        }
        Ok(())
    }

    fn pane_control(&mut self, event: Control) -> Result<()> {
        match event {
            Control::ChildExited(_) => self.reap(),
            Control::WriteError { error, .. } => {
                if !self.exited && self.pane.session.try_wait()?.is_none() {
                    let _ = self
                        .events
                        .send(TerminalEvent::Error(format!("writing to the PTY: {error}")));
                }
                self.reap();
            }
        }
        Ok(())
    }

    fn timeout(&mut self) -> Result<()> {
        if self.pane.retry_due() {
            self.reap();
        } else {
            self.settle();
        }
        Ok(())
    }

    fn reap(&mut self) {
        if self.exited {
            return;
        }
        if let Err(error) = self.pane.reap(&mut self.watch) {
            let _ = self.events.send(TerminalEvent::Error(format!("{error:#}")));
            self.finish();
            return;
        }
        self.settle();
    }

    fn settle(&mut self) {
        if !self.exited && self.pane.closed().is_some() {
            self.finish();
        }
    }

    fn finish(&mut self) {
        self.exited = true;
        self.changed = true;
        let status = self.pane.session.try_wait().ok().flatten();
        let status = ExitStatus::new(status.as_ref());
        let _ = self.watch.unwatch(self.pane.session.pid());
        // Orphaned jobs end with the shell, as when tpane closes a tab.
        self.pane.session.terminate();
        let _ = self.exit.send(Some(status.clone()));
        let _ = self.events.send(TerminalEvent::Exited(status));
    }
}

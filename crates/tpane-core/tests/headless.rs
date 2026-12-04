//! End-to-end tests of headless terminals: real shells and programs in PTYs,
//! driven by input events, observed through frames and Ghostty's formatter.

use std::{path::Path, sync::Arc, time::Duration};

use std::os::fd::AsRawFd;
use tokio::{sync::mpsc, time::timeout};

use tpane_core::{
    AdoptOptions, Command, Detached, ExitStatus, Frame, InputEvent, Key, KeyEvent, Modifiers,
    MouseAction, MouseButton, MouseEvent, ScreenModel, Size, Terminal, TerminalEvent,
    TerminalOptions, Viewer, engine::Engine, frame::MouseTracking,
};

const WAIT: Duration = Duration::from_secs(10);

/// bash without personal configuration and with a fixed prompt.
fn bash(size: Size) -> TerminalOptions {
    let mut options = TerminalOptions::new("/bin/bash", std::env::temp_dir(), size);
    options.command.args = vec!["--noprofile".into(), "--norc".into()];
    options.command.env = vec![("PS1".into(), "$ ".into())];
    options
}

async fn start(size: Size) -> (Terminal, mpsc::UnboundedReceiver<TerminalEvent>) {
    Terminal::spawn(bash(size)).await.unwrap()
}

fn type_text(terminal: &Terminal, text: &str) {
    for ch in text.chars() {
        let event = if ch == '\r' {
            KeyEvent::press(Key::Enter)
        } else {
            KeyEvent::text(ch)
        };
        terminal.input(InputEvent::Key(event)).unwrap();
    }
}

fn ctrl(ch: char) -> InputEvent {
    InputEvent::Key(KeyEvent::text(ch).with_mods(Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    }))
}

/// Applies frames to `model` until `done` holds for the model and the last
/// frame; returns that frame.
async fn until(
    viewer: &mut Viewer,
    model: &mut ScreenModel,
    mut done: impl FnMut(&ScreenModel, &Frame) -> bool,
) -> Arc<Frame> {
    let result = timeout(WAIT, async {
        loop {
            let frame = viewer.next().await.expect("terminal ended");
            model.apply(&frame).unwrap();
            if done(model, &frame) {
                return frame;
            }
        }
    })
    .await;
    result.unwrap_or_else(|_| panic!("timed out; screen:\n{}", model.text()))
}

async fn screen_until(terminal: &Terminal, mut done: impl FnMut(&str) -> bool) -> String {
    let result = timeout(WAIT, async {
        loop {
            let text = terminal.screen_text().await.unwrap();
            if done(&text) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    match result {
        Ok(text) => text,
        Err(_) => panic!(
            "timed out; screen:\n{}",
            terminal.screen_text().await.unwrap()
        ),
    }
}

/// Waits until the last non-empty row is the bare prompt.
async fn wait_for_prompt(viewer: &mut Viewer, model: &mut ScreenModel) {
    let at_prompt =
        |model: &ScreenModel| model.text().lines().last().map(str::trim_end) == Some("$");
    if !at_prompt(model) {
        until(viewer, model, |model, _| at_prompt(model)).await;
    }
}

fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|candidate| candidate.trim_end() == line)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_command_shows_in_screen_text_and_frames() {
    let (terminal, _events) = start(Size::new(40, 10)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    let first = until(&mut viewer, &mut model, |_, _| true).await;
    assert!(first.full);
    assert_eq!((first.cols, first.rows), (40, 10));
    type_text(&terminal, "echo hi\r");
    until(&mut viewer, &mut model, |model, _| {
        has_line(&model.text(), "hi")
    })
    .await;
    let screen = screen_until(&terminal, |text| has_line(text, "hi")).await;
    assert!(screen.contains("$ echo hi"), "{screen}");
    // Once output settles, the frames rebuilt exactly what Ghostty's
    // formatter reads.
    let mut screen = terminal.screen_text().await.unwrap();
    while model.text() != screen.trim_end() {
        let frame = timeout(WAIT, viewer.next()).await.unwrap().unwrap();
        model.apply(&frame).unwrap();
        screen = terminal.screen_text().await.unwrap();
    }
    terminal.shutdown().await;
    assert!(viewer.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_shell_gets_cwd_environment_and_exit_status() {
    let cwd = std::env::temp_dir().canonicalize().unwrap();
    let mut options = TerminalOptions::new("/bin/sh", &cwd, Size::new(200, 8));
    options.command.env = vec![("TPANE_TEST".into(), "from-host".into())];
    let (terminal, mut events) = Terminal::spawn(options).await.unwrap();
    assert!(terminal.pid() > 1);
    type_text(
        &terminal,
        "echo \"[$TPANE_TEST:$TERM:$(pwd -P)]\"; exit 3\r",
    );
    let expected = format!("[from-host:xterm-256color:{}]", cwd.display());
    let status = timeout(WAIT, terminal.wait()).await.unwrap().unwrap();
    assert_eq!(
        status,
        ExitStatus {
            code: Some(3),
            signal: None
        }
    );
    assert_eq!(terminal.exit_status(), Some(status.clone()));
    // The screen stays readable after the shell exited.
    let screen = terminal.screen_text().await.unwrap();
    assert!(has_line(&screen, &expected), "{screen}");
    let mut exited = None;
    while let Ok(event) = events.try_recv() {
        if let TerminalEvent::Exited(status) = event {
            exited = Some(status);
        }
    }
    assert_eq!(exited, Some(status));
    // Input after exit is ignored, not an error.
    terminal.input(ctrl('c')).unwrap();
    let mut viewer = terminal.attach().unwrap();
    let frame = timeout(WAIT, viewer.next()).await.unwrap().unwrap();
    assert!(frame.full);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_screen_program_opens_moves_and_quits() {
    let (terminal, _events) = start(Size::new(50, 12)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    let file = std::env::temp_dir().join(format!("tpane-headless-{}.txt", std::process::id()));
    std::fs::write(
        &file,
        (1..=100).map(|n| format!("line {n}\n")).collect::<String>(),
    )
    .unwrap();
    let vim = Path::new("/usr/bin/vim").exists() || Path::new("/bin/vim").exists();
    if vim {
        type_text(&terminal, &format!("vim -u NONE -N {}\r", file.display()));
    } else {
        type_text(&terminal, &format!("less {}\r", file.display()));
    }
    let frame = until(&mut viewer, &mut model, |model, frame| {
        frame.modes.alternate_screen && has_line(&model.text(), "line 1")
    })
    .await;
    assert!(frame.modes.alternate_screen);
    // Move to the end of the file: the last line comes into view.
    terminal
        .input(InputEvent::Key(KeyEvent::text('G')))
        .unwrap();
    until(&mut viewer, &mut model, |model, _| {
        has_line(&model.text(), "line 100") && !has_line(&model.text(), "line 1")
    })
    .await;
    let screen = terminal.screen_text().await.unwrap();
    assert!(has_line(&screen, "line 100"), "{screen}");
    // Quit, back to the shell's primary screen.
    if vim {
        type_text(&terminal, ":q\r");
    } else {
        type_text(&terminal, "q");
    }
    until(&mut viewer, &mut model, |model, frame| {
        !frame.modes.alternate_screen && model.text().contains("$ ")
    })
    .await;
    std::fs::remove_file(file).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resize_reaches_the_child_and_yields_a_full_frame() {
    let (terminal, _events) = start(Size::new(40, 10)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    until(&mut viewer, &mut model, |model, _| {
        model.text().contains('$')
    })
    .await;
    terminal
        .resize(Size {
            cols: 70,
            rows: 20,
            cell_width: 8,
            cell_height: 16,
        })
        .unwrap();
    let frame = until(&mut viewer, &mut model, |_, frame| frame.cols == 70).await;
    assert!(frame.full);
    assert_eq!(frame.rows, 20);
    type_text(&terminal, "stty size\r");
    until(&mut viewer, &mut model, |model, _| {
        has_line(&model.text(), "20 70")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewers_attach_and_detach_while_the_terminal_runs() {
    let (terminal, _events) = start(Size::new(40, 10)).await;
    let mut first = terminal.attach().unwrap();
    let mut first_model = ScreenModel::default();
    type_text(&terminal, "echo one\r");
    until(&mut first, &mut first_model, |model, _| {
        has_line(&model.text(), "one")
    })
    .await;

    // A late viewer starts from a full frame with everything so far.
    let mut second = terminal.attach().unwrap();
    let mut second_model = ScreenModel::default();
    let frame = until(&mut second, &mut second_model, |_, _| true).await;
    assert!(frame.full);
    assert!(has_line(&second_model.text(), "one"));
    drop(second);

    // The first viewer continues incrementally (ScreenModel rejects gaps).
    type_text(&terminal, "echo two\r");
    until(&mut first, &mut first_model, |model, _| {
        has_line(&model.text(), "two")
    })
    .await;

    // A viewer that stops asking falls behind and resynchronizes in full.
    let mut idle = terminal.attach().unwrap();
    let mut idle_model = ScreenModel::default();
    until(&mut idle, &mut idle_model, |_, _| true).await;
    for n in 0..40 {
        type_text(&terminal, &format!("echo n{n}\r"));
        until(&mut first, &mut first_model, |model, _| {
            has_line(&model.text(), &format!("n{n}"))
        })
        .await;
    }
    let frame = until(&mut idle, &mut idle_model, |_, _| true).await;
    assert!(
        frame.full,
        "a viewer more than 16 frames behind gets a full frame"
    );
    assert!(has_line(&idle_model.text(), "n39"));

    // A cancelled `next` loses its frame, so the viewer resynchronizes in
    // full instead of seeing a gap.
    assert!(
        timeout(Duration::from_millis(50), first.next())
            .await
            .is_err()
    );
    type_text(&terminal, "echo three\r");
    // Give the owner time to render the frame the cancelled request missed.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let frame = timeout(WAIT, first.next()).await.unwrap().unwrap();
    assert!(frame.full);
    first_model.apply(&frame).unwrap();
    if !has_line(&first_model.text(), "three") {
        until(&mut first, &mut first_model, |model, _| {
            has_line(&model.text(), "three")
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_report_mouse_and_paste_modes_and_input_follows_them() {
    let (terminal, _events) = start(Size::new(60, 10)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    until(&mut viewer, &mut model, |model, _| {
        model.text().contains('$')
    })
    .await;
    // The job prints a marker itself, after bash made it the foreground
    // process group; input typed before that would race the shell.
    type_text(
        &terminal,
        "printf '\\033[?1002h\\033[?2004h\\033[?1004h'; sh -c 'echo rea\"\"dy; exec cat -v'\r",
    );
    let frame = until(&mut viewer, &mut model, |model, frame| {
        frame.modes.mouse == MouseTracking::Button && has_line(&model.text(), "ready")
    })
    .await;
    assert!(frame.modes.bracketed_paste);
    assert!(frame.modes.focus_reporting);
    terminal
        .input(InputEvent::Paste { text: "xy".into() })
        .unwrap();
    terminal
        .input(InputEvent::Mouse(MouseEvent {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            x: 2,
            y: 3,
            mods: Modifiers::NONE,
        }))
        .unwrap();
    terminal
        .input(InputEvent::Focus { focused: false })
        .unwrap();
    type_text(&terminal, "\r");
    // cat -v shows the bracketed paste, the X10-encoded press and focus out:
    // once as the terminal's echo, once as cat's output.
    let line = "^[[200~xy^[[201~^[[M #$^[[O";
    until(&mut viewer, &mut model, |model, _| {
        model
            .text()
            .lines()
            .filter(|text| text.trim_end() == line)
            .count()
            == 2
    })
    .await;
    terminal.input(ctrl('c')).unwrap();
    wait_for_prompt(&mut viewer, &mut model).await;
    type_text(&terminal, "printf '\\033[?1002l'\r");
    // (Newer bash enables bracketed paste itself at its prompt.)
    let frame = until(&mut viewer, &mut model, |_, frame| {
        frame.modes.mouse == MouseTracking::Off
    })
    .await;
    assert!(!frame.modes.alternate_screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_interrupts_the_foreground_job_and_returns_to_the_prompt() {
    let (terminal, _events) = start(Size::new(60, 10)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    wait_for_prompt(&mut viewer, &mut model).await;
    for round in 0..3 {
        // The job prints its PID itself, after it took the foreground; the
        // echoed command line shows `$$` instead, so it cannot match.
        type_text(&terminal, "sh -c 'echo sleeping:$$; exec sleep 100'\r");
        let mut pid = None;
        until(&mut viewer, &mut model, |model, _| {
            pid = model.text().lines().find_map(|line| {
                line.trim_end()
                    .strip_prefix("sleeping:")?
                    .parse::<i32>()
                    .ok()
            });
            pid.is_some()
        })
        .await;
        let pid = pid.unwrap();
        terminal.input(ctrl('c')).unwrap();
        wait_for_prompt(&mut viewer, &mut model).await;
        // The interrupted job is gone, not just backgrounded.
        type_text(
            &terminal,
            &format!("clear; kill -0 {pid} 2>/dev/null || echo gone{round}\r"),
        );
        until(&mut viewer, &mut model, |model, _| {
            has_line(&model.text(), &format!("gone{round}"))
        })
        .await;
        wait_for_prompt(&mut viewer, &mut model).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mouse_selection_becomes_a_copy_event() {
    let (terminal, mut events) = start(Size::new(40, 6)).await;
    type_text(&terminal, "clear; echo copy-me\r");
    let screen = screen_until(&terminal, |text| has_line(text, "copy-me")).await;
    let row = screen
        .lines()
        .position(|line| line.trim_end() == "copy-me")
        .unwrap() as u16;
    let mouse = |action, x| {
        InputEvent::Mouse(MouseEvent {
            action,
            button: Some(MouseButton::Left),
            x,
            y: row,
            mods: Modifiers::NONE,
        })
    };
    terminal.input(mouse(MouseAction::Press, 0)).unwrap();
    terminal.input(mouse(MouseAction::Motion, 3)).unwrap();
    terminal.input(mouse(MouseAction::Release, 3)).unwrap();
    let copied = timeout(WAIT, async {
        loop {
            if let TerminalEvent::Copy(text) = events.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(copied, "copy");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrollback_text_keeps_history_beyond_the_screen() {
    let (terminal, _events) = start(Size::new(30, 5)).await;
    type_text(&terminal, "for i in $(seq 1 40); do echo row$i; done\r");
    screen_until(&terminal, |text| has_line(text, "row40")).await;
    let screen = terminal.screen_text().await.unwrap();
    assert!(!has_line(&screen, "row1"), "{screen}");
    let all = terminal.scrollback_text().await.unwrap();
    for n in 1..=40 {
        assert!(has_line(&all, &format!("row{n}")), "row{n} in {all}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_terminals_run_side_by_side_in_one_process() {
    let mut terminals = Vec::new();
    for _ in 0..8 {
        terminals.push(start(Size::new(30, 6)).await);
    }
    for (n, (terminal, _)) in terminals.iter().enumerate() {
        type_text(terminal, &format!("echo terminal-{n}\r"));
    }
    for (n, (terminal, _)) in terminals.iter().enumerate() {
        screen_until(terminal, |text| has_line(text, &format!("terminal-{n}"))).await;
    }
    for (terminal, _) in &terminals {
        terminal.shutdown().await;
        assert!(terminal.input(ctrl('c')).is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_reports_errors_and_needs_a_multi_thread_runtime() {
    let options = TerminalOptions {
        command: Command::login_shell("/does/not/exist", std::env::temp_dir()),
        ..bash(Size::new(10, 10))
    };
    assert!(Terminal::spawn(options).await.is_err());
    let result = std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Terminal::spawn(bash(Size::new(10, 10))))
            .map(|_| ())
    })
    .join()
    .unwrap();
    assert!(result.is_err());
}

#[cfg(feature = "serde")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_serialize_compactly_and_round_trip() {
    let (terminal, _events) = start(Size::new(40, 6)).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    type_text(&terminal, "printf '\\033[1;31mred\\033[0m\\n'\r");
    let frame = until(&mut viewer, &mut model, |model, _| {
        has_line(&model.text(), "red")
    })
    .await;
    let json = serde_json::to_string(&*frame).unwrap();
    let back: Frame = serde_json::from_str(&json).unwrap();
    assert_eq!(back, *frame);
    let full = {
        let mut late = terminal.attach().unwrap();
        late.next().await.unwrap()
    };
    let json = serde_json::to_string(&*full).unwrap();
    // Default blanks are trimmed: a 40x6 screen with a few short lines.
    assert!(json.len() < 1500, "{} bytes: {json}", json.len());
    assert!(json.contains(r#""bold":true"#), "{json}");
}

/// Waits until `line` is on the screen and the shell is back at its prompt.
async fn settled(terminal: &Terminal, line: &str) -> String {
    screen_until(terminal, |text| {
        has_line(text, line)
            && text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(str::trim_end)
                == Some("$")
    })
    .await
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Types into a detached terminal's PTY, as a user would.
fn write_master(detached: &Detached, bytes: &[u8]) {
    let written = unsafe {
        libc::write(
            detached.master.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
        )
    };
    assert_eq!(written, bytes.len() as isize);
}

fn count_lines(text: &str, line: &str) -> usize {
    text.lines()
        .filter(|candidate| candidate.trim_end() == line)
        .count()
}

async fn exited(events: &mut mpsc::UnboundedReceiver<TerminalEvent>) -> ExitStatus {
    timeout(WAIT, async {
        loop {
            if let TerminalEvent::Exited(status) = events.recv().await.unwrap() {
                return status;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_and_adopt_keep_the_shell_its_screen_and_modes() {
    let size = Size::new(40, 8);
    let (terminal, _events) = start(size).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    type_text(&terminal, "for i in $(seq 1 30); do echo row$i; done\r");
    settled(&terminal, "row30").await;
    type_text(
        &terminal,
        "printf '\\e[?2004h\\e[?1000h\\e[?1006h\\e]2;my title\\a'; echo modes-set\r",
    );
    settled(&terminal, "modes-set").await;
    let before = until(&mut viewer, &mut model, |model, frame| {
        frame.title == "my title" && model.text().lines().last().map(str::trim_end) == Some("$")
    })
    .await;
    let screen = terminal.screen_text().await.unwrap();
    let all = terminal.scrollback_text().await.unwrap();
    assert!(has_line(&all, "row1"), "{all}");

    let detached = terminal.detach().await.unwrap();
    let pid = detached.state.pid;
    assert_eq!(pid as u32, terminal.pid());
    assert_eq!(detached.state.size, size);
    assert_eq!(detached.state.exited, None);
    let flags = unsafe { libc::fcntl(detached.master.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
    // The old handle is done; the shell is not.
    assert!(viewer.next().await.is_none());
    assert!(terminal.input(ctrl('c')).is_err());
    assert!(terminal.screen_text().await.is_err());
    assert!(terminal.detach().await.is_err());
    terminal.shutdown().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(alive(pid));
    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&detached.state).unwrap();
        let state: tpane_core::DetachedState = serde_json::from_str(&json).unwrap();
        assert_eq!(state, detached.state);
    }

    let (terminal, mut events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    assert_eq!(terminal.pid(), pid as u32);
    assert_eq!(terminal.screen_text().await.unwrap(), screen);
    assert_eq!(terminal.scrollback_text().await.unwrap(), all);
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    let first = until(&mut viewer, &mut model, |_, _| true).await;
    assert!(first.full);
    assert_eq!(first.title, "my title");
    assert_eq!(first.modes, before.modes);
    assert!(first.modes.bracketed_paste);
    assert_eq!(first.modes.mouse, MouseTracking::Normal);
    assert_eq!(first.cursor, before.cursor);
    assert_eq!(model.text(), screen.trim_end());

    type_text(&terminal, "echo again\r");
    settled(&terminal, "again").await;
    assert!(has_line(
        &terminal.screen_text().await.unwrap(),
        "$ echo again"
    ));
    type_text(&terminal, "exit 7\r");
    let status = timeout(WAIT, terminal.wait()).await.unwrap().unwrap();
    assert_eq!(status.code, Some(7));
    assert_eq!(exited(&mut events).await, status);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_while_detached_arrives_once_after_the_alternate_screen() {
    let size = Size::new(40, 8);
    let (terminal, _events) = start(size).await;
    type_text(&terminal, "for i in $(seq 1 20); do echo row$i; done\r");
    settled(&terminal, "row20").await;
    type_text(
        &terminal,
        "printf '\\e[?1049h\\e[Hfull\\e[3;3Hscreen'; read x; printf '\\e[?1049l'; echo got-$x\r",
    );
    let alt = screen_until(&terminal, |text| {
        has_line(text, "full") && text.contains("  screen")
    })
    .await;
    let detached = terminal.detach().await.unwrap();
    // The snapshot alone restores the alternate screen.
    let mut engine = Engine::new(size.cols, size.rows).unwrap();
    engine.prime(&detached.state.snapshot);
    assert_eq!(engine.screen_text().unwrap(), alt);
    assert!(
        engine
            .terminal
            .mode(tpane_core::vt::terminal::Mode::ALT_SCREEN_SAVE)
            .unwrap()
    );

    // The shell reads, echoes, leaves the alternate screen and prints, all
    // while nobody reads its PTY.
    write_master(&detached, b"abc\r");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (terminal, _events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    settled(&terminal, "got-abc").await;
    let all = terminal.scrollback_text().await.unwrap();
    assert_eq!(count_lines(&all, "got-abc"), 1, "{all}");
    for n in 1..=20 {
        assert_eq!(count_lines(&all, &format!("row{n}")), 1, "row{n} in {all}");
    }
    assert_eq!(count_lines(&all, "full"), 0, "{all}");
    terminal.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_adopt_twice_and_report_an_exit_while_detached() {
    let size = Size::new(30, 6);
    let (terminal, _events) = start(size).await;
    type_text(&terminal, "echo first\r");
    settled(&terminal, "first").await;
    let screen = terminal.screen_text().await.unwrap();

    let detached = terminal.detach().await.unwrap();
    let pid = detached.state.pid;
    let (terminal, _events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    assert_eq!(terminal.screen_text().await.unwrap(), screen);
    type_text(&terminal, "echo second\r");
    settled(&terminal, "second").await;
    let screen = terminal.screen_text().await.unwrap();

    let detached = terminal.detach().await.unwrap();
    assert_eq!(detached.state.pid, pid);
    write_master(&detached, b"echo third; exit 5\r");
    // Let the shell exit; nobody reaps it meanwhile.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut engine = Engine::new(size.cols, size.rows).unwrap();
    engine.prime(&detached.state.snapshot);
    assert_eq!(engine.screen_text().unwrap(), screen);

    let (terminal, mut events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    let status = exited(&mut events).await;
    assert_eq!(
        status,
        ExitStatus {
            code: Some(5),
            signal: None
        }
    );
    assert_eq!(
        timeout(WAIT, terminal.wait()).await.unwrap().unwrap(),
        status
    );
    let all = terminal.scrollback_text().await.unwrap();
    for line in ["first", "second", "third"] {
        assert_eq!(count_lines(&all, line), 1, "{line} in {all}");
    }
    assert!(!alive(pid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_reported_before_the_detach_is_reported_again() {
    let (terminal, mut events) = start(Size::new(30, 6)).await;
    type_text(&terminal, "echo bye; exit 3\r");
    let status = exited(&mut events).await;
    assert_eq!(status.code, Some(3));
    let screen = terminal.screen_text().await.unwrap();
    let detached = terminal.detach().await.unwrap();
    assert_eq!(detached.state.exited, Some(status.clone()));
    let (terminal, mut events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    assert_eq!(exited(&mut events).await, status);
    assert_eq!(terminal.exit_status(), Some(status));
    assert_eq!(terminal.screen_text().await.unwrap(), screen);
    // Input to an exited terminal is ignored, as before.
    terminal.input(ctrl('c')).unwrap();
    terminal.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_the_pty_did_not_take_is_written_after_the_adoption_once() {
    let (terminal, _events) = start(Size::new(40, 8)).await;
    let file = std::env::temp_dir().join(format!("tpane-paste-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&file);
    // No echo: the paste is not redrawn. The shell reads nothing while
    // `sleep` runs, so the PTY's input queue fills and the rest waits.
    type_text(
        &terminal,
        &format!(
            "stty -echo; echo sleeping; sleep 2; cat > {}; stty echo; echo pasted\r",
            file.display()
        ),
    );
    screen_until(&terminal, |text| has_line(text, "sleeping")).await;
    let paste: String = (0..4096)
        .map(|n| format!("{n:06} {}\n", "x".repeat(57)))
        .collect();
    terminal
        .input(InputEvent::Paste {
            text: paste.clone(),
        })
        .unwrap();
    let detached = terminal.detach().await.unwrap();
    let pending = detached.state.pending_input.len();
    assert!(pending > 0 && pending < paste.len(), "{pending} pending");
    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&detached.state).unwrap();
        let state: tpane_core::DetachedState = serde_json::from_str(&json).unwrap();
        assert_eq!(state, detached.state);
    }

    let (terminal, _events) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    // New input follows the pending input: this ends `cat`.
    terminal.input(ctrl('d')).unwrap();
    timeout(WAIT * 2, async {
        while !has_line(&terminal.screen_text().await.unwrap(), "pasted") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let received = std::fs::read_to_string(&file).unwrap();
    let _ = std::fs::remove_file(&file);
    assert!(
        received == paste,
        "{} of {} bytes",
        received.len(),
        paste.len()
    );
    terminal.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_shut_down_follows_the_owner_thread() {
    let (terminal, mut events) = start(Size::new(30, 6)).await;
    assert!(!terminal.is_shut_down());
    let detached = terminal.detach().await.unwrap();
    assert!(terminal.is_shut_down());
    let (terminal, _) = Terminal::adopt(AdoptOptions::new(detached)).await.unwrap();
    assert!(!terminal.is_shut_down());
    type_text(&terminal, "exit 2\r");
    timeout(WAIT, terminal.wait()).await.unwrap().unwrap();
    // An exited shell leaves the terminal readable, not shut down.
    assert!(!terminal.is_shut_down());
    let clone = terminal.clone();
    terminal.shutdown().await;
    assert!(clone.is_shut_down());
    // The first terminal's events ended with its owner.
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, TerminalEvent::Error(_)), "{event:?}");
    }
}

/// A file that does not exist yet, for a shell to wait on.
fn trigger(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("tpane-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// Fills the terminal's 8 MiB input queue while the shell reads nothing:
/// the PTY takes a few KiB, the rest waits. A paste that does not fit is
/// refused at once, whole. A paste reserves room for bracketed-paste
/// delimiters, given back once it is written, so this fills again until
/// nothing fits once all input was handled.
async fn fill_input_queue(terminal: &Terminal) {
    let line = format!("{}\n", "y".repeat(63));
    let paste = |text: String| InputEvent::Paste { text };
    for lines in [16384, 1024, 64, 4, 1] {
        while terminal.input(paste(line.repeat(lines))).is_ok() {}
    }
    loop {
        terminal.screen_text().await.unwrap(); // All input handled.
        if terminal.input(paste("y".into())).is_err() {
            break;
        }
        while terminal.input(paste("y".into())).is_ok() {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_input_queue_refuses_input_and_drops_replies_but_runs_on() {
    let (terminal, mut events) = start(Size::new(40, 8)).await;
    let go = trigger("queries");
    // The shell reads nothing; a background job queries the terminal, twice,
    // once the queue is full.
    type_text(
        &terminal,
        &format!(
            "stty -echo; echo sleeping; (while [ ! -e {go} ]; do sleep 0.02; done; \
             printf '\\e[c%.0s' {{1..20}}; echo query; printf '\\e[6n%.0s' {{1..20}}; echo again) & \
             sleep 30\r",
            go = go.display()
        ),
    );
    screen_until(&terminal, |text| has_line(text, "sleeping")).await;
    let mut viewer = terminal.attach().unwrap();
    let mut model = ScreenModel::default();
    fill_input_queue(&terminal).await;
    // Keys and pastes are refused; other input still applies.
    assert!(
        terminal
            .input(InputEvent::Paste { text: "z".into() })
            .is_err()
    );
    assert!(
        terminal
            .input(InputEvent::Key(KeyEvent::text('z')))
            .is_err()
    );
    terminal.resize(Size::new(50, 8)).unwrap();
    terminal
        .input(InputEvent::Focus { focused: false })
        .unwrap();
    until(&mut viewer, &mut model, |_, frame| frame.cols == 50).await;
    // The replies to the queries do not fit either: dropped and reported
    // once, and the terminal runs on.
    std::fs::write(&go, "").unwrap();
    screen_until(&terminal, |text| has_line(text, "again")).await;
    terminal.screen_text().await.unwrap(); // All output handled.
    let _ = std::fs::remove_file(&go);
    let mut errors = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let TerminalEvent::Error(error) = event {
            errors.push(error);
        }
    }
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("replies"), "{errors:?}");
    assert!(!terminal.is_shut_down());
    let mut viewer = terminal.attach().unwrap();
    assert!(timeout(WAIT, viewer.next()).await.unwrap().unwrap().full);
    terminal.shutdown().await;
    assert!(terminal.is_shut_down());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_killed_with_input_queued_is_reported_as_exited() {
    let (terminal, mut events) = start(Size::new(40, 8)).await;
    let go = trigger("kill");
    // Output follows after the PTY stopped taking input; then the shell
    // dies with input queued, which can no longer be written.
    type_text(
        &terminal,
        &format!(
            "stty -echo; echo waiting; while [ ! -e {go} ]; do sleep 0.02; done; \
             head -c 60000 /dev/zero | tr '\\0' x; printf '\\e[c'; kill -9 $$\r",
            go = go.display()
        ),
    );
    screen_until(&terminal, |text| has_line(text, "waiting")).await;
    let paste: String = format!("{}\n", "y".repeat(63)).repeat(4096);
    terminal.input(InputEvent::Paste { text: paste }).unwrap();
    std::fs::write(&go, "").unwrap();
    let status = exited(&mut events).await;
    let _ = std::fs::remove_file(&go);
    assert!(status.signal.is_some(), "{status:?}");
    assert!(!terminal.is_shut_down());
    assert!(terminal.screen_text().await.is_ok());
    assert_eq!(terminal.exit_status(), Some(status));
}

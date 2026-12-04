use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use std::io::Write;

use anyhow::{Context, Result, ensure};
use libghostty_vt::{
    RenderState, Terminal,
    fmt::{Format, Formatter, FormatterOptions},
    render::CursorVisualStyle,
    screen::Screen,
    selection::{FormatOptions, Selection},
    snapshot::Decoder,
    terminal::{
        ConformanceLevel, DeviceAttributeFeature, DeviceAttributes, DeviceType, Mode, Point,
        PointCoordinate, PrimaryDeviceAttributes, SecondaryDeviceAttributes, SizeReportSize,
        TertiaryDeviceAttributes,
    },
};

/// The longest unfinished escape sequence (or UTF-8 character) a
/// [`Engine::snapshot`] carries over. Longer ones (beyond the 1 MiB APC
/// limit) are cut: the snapshot ends at ground and their rest prints.
const CONTINUATION_MAX_BYTES: usize = 2 * 1024 * 1024;

/// The alternate-screen modes, most specific first.
const ALT_SCREEN_MODES: [Mode; 3] = [
    Mode::ALT_SCREEN_SAVE,
    Mode::ALT_SCREEN,
    Mode::ALT_SCREEN_LEGACY,
];

pub struct Engine {
    pub terminal: Terminal<'static, 'static>,
    replies: Rc<RefCell<Vec<u8>>>,
    cell_size: Rc<Cell<(u16, u16)>>,
    bell: Rc<Cell<bool>>,
}

impl Engine {
    pub fn new(cols: u16, rows: u16) -> Result<Self> {
        let mut terminal = Terminal::new(cols, rows)?;
        // Ghostty limits scrollback by bytes, pruning whole pages.
        terminal.set_scrollback_max_bytes(Some(10_000))?;
        let replies = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&replies);
        terminal.on_pty_write(move |_, bytes| sink.borrow_mut().extend_from_slice(bytes))?;
        terminal.on_xtversion(|_| Some("tpane 0.1.0"))?;
        terminal.on_device_attributes(|_| {
            Some(DeviceAttributes {
                primary: PrimaryDeviceAttributes::new(
                    ConformanceLevel::VT220,
                    &[DeviceAttributeFeature::ANSI_COLOR],
                ),
                secondary: SecondaryDeviceAttributes {
                    device_type: DeviceType::VT220,
                    firmware_version: 1,
                    rom_cartridge: 0,
                },
                tertiary: TertiaryDeviceAttributes::default(),
            })
        })?;
        let cell_size = Rc::new(Cell::new((0, 0)));
        let geometry = Rc::clone(&cell_size);
        terminal.on_size(move |terminal| {
            Some(SizeReportSize {
                rows: terminal.rows().ok()?,
                columns: terminal.cols().ok()?,
                cell_width: u32::from(geometry.get().0),
                cell_height: u32::from(geometry.get().1),
            })
        })?;
        terminal.set_apc_max_bytes(Some(1024 * 1024))?;
        // Lets a snapshot carry over a sequence split across reads.
        terminal.set_continuation_max_bytes(CONTINUATION_MAX_BYTES)?;
        let bell = Rc::new(Cell::new(false));
        let rang = Rc::clone(&bell);
        terminal.on_bell(move |_| rang.set(true))?;
        Ok(Self {
            terminal,
            replies,
            cell_size,
            bell,
        })
    }

    pub fn resize(&mut self, cols: u16, rows: u16, width: u16, height: u16) -> Result<()> {
        self.terminal
            .resize(cols, rows, u32::from(width), u32::from(height))?;
        self.cell_size.set((width, height));
        Ok(())
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        // One bus event is one feed; the transport caps the event size.
        ensure!(
            bytes.len() <= crate::transport::CHUNK,
            "PTY output chunk exceeds processing budget"
        );
        self.terminal.vt_write(bytes);
        Ok(())
    }

    /// Feeds a [`Engine::snapshot`] (or any VT bytes) without answering
    /// it: replies to its queries and its bell are dropped.
    pub fn prime(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(crate::transport::CHUNK) {
            self.terminal.vt_write(chunk);
        }
        self.take_replies();
        self.take_bell();
    }

    /// VT bytes that, fed to a fresh engine of this size ([`Engine::prime`]),
    /// restore this one as far as Ghostty's formatter can read it:
    ///
    /// - The primary screen's scrollback and screen, styles and soft wraps
    ///   included, and the alternate screen when it is active, by
    ///   Ghostty's VT formatter. Rows without text lose their background
    ///   colour (the formatter skips them); images and the viewport's
    ///   scroll position are not kept.
    /// - Per screen: cursor position (pending wrap included), pen style,
    ///   active hyperlink, protection, charsets, Kitty keyboard flags.
    /// - Every mode that differs from its default (application cursor
    ///   keys, bracketed paste, mouse tracking and format, focus
    ///   reporting, synchronized output, …), the alternate screen through
    ///   the mode the program used (1049, 1047 or 47), except DECCOLM.
    /// - The palette (if changed), scrolling region, tab stops,
    ///   modifyOtherKeys, the working directory (OSC 7), the title (OSC 2),
    ///   dynamic foreground, background and cursor colours (OSC 10-12),
    ///   and a bar or underline cursor shape (DECSCUSR).
    /// - Last, an unfinished escape sequence or UTF-8 character, so output
    ///   still to come completes it.
    ///
    /// Not restored: cursors saved with DECSC (except the primary cursor
    /// under a 1049 alternate screen), the icon name, the mouse pointer
    /// shape, a selection, pending bells and replies.
    ///
    /// Changes nothing on the screen, but reads it through a render state,
    /// which clears its dirty flags: render a full frame next.
    pub fn snapshot(&self) -> Result<Vec<u8>> {
        let source = &self.terminal;
        let misc = misc(source)?;
        // Read from the source: Ghostty's copy below loses it.
        let shape = cursor_shape(source)?;
        let continuation = source
            .continuation_alloc(None)
            .ok()
            .flatten()
            .map(|bytes| bytes.to_vec())
            .unwrap_or_default();
        // A copy to switch screens on: the formatter reads the active one.
        let encoded = source
            .encode_snapshot_alloc(None)
            .context("copying the terminal")?
            .context("copying the terminal: empty snapshot")?;
        let mut terminal: Terminal<'static, 'static> = Decoder::new_buf(&encoded)?
            .decode()
            .context("copying the terminal")?;
        let palette = terminal.color_palette()?.0 != terminal.default_color_palette()?.0;
        let mut out = Vec::new();
        if terminal.active_screen()? == Screen::Alternate {
            let mode = ALT_SCREEN_MODES
                .into_iter()
                .find(|&mode| terminal.mode(mode).unwrap_or(false))
                .unwrap_or(Mode::ALT_SCREEN_SAVE);
            let alt = format(&terminal, vt())?;
            let alt_before = extras_before(&terminal, &alt, palette)?;
            let alt_after = extras_after(&terminal, &alt, all_extras())?;
            if !terminal.is_vt_ground()? {
                terminal.vt_write(b"\x18"); // CAN: back to ground.
            }
            // Leaving restores the primary cursor 1049 saved.
            terminal.vt_write(format!("\x1b[?{}l", mode.value()).as_bytes());
            let primary = format(&terminal, vt())?;
            out.extend_from_slice(&primary);
            pad(&terminal, &primary, &mut out)?;
            out.extend(extras_after(&terminal, &primary, screen_extras(vt()))?);
            // Each screen's cursor has a shape; the primary's is out of
            // reach under the alternate screen. Programs usually set it
            // before switching.
            out.extend_from_slice(&shape);
            // Enter as the program did (1049 saves the primary cursor just
            // set), with the pen and charsets the alternate content needs.
            write!(
                out,
                "\x1b[?{}h\x1b[0m\x1b]8;;\x1b\\\x1b[0\"q\x1b(B\x0f\x1b[H",
                mode.value()
            )?;
            out.extend(alt);
            out.extend(alt_before);
            out.extend(alt_after);
        } else {
            let primary = format(&terminal, vt())?;
            out.extend_from_slice(&primary);
            pad(&terminal, &primary, &mut out)?;
            out.extend(extras_before(&terminal, &primary, palette)?);
            out.extend(extras_after(&terminal, &primary, all_extras())?);
        }
        out.extend(misc);
        out.extend(shape);
        out.extend(continuation);
        Ok(out)
    }

    /// Whether BEL arrived since the last call.
    pub fn take_bell(&mut self) -> bool {
        self.bell.replace(false)
    }

    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut *self.replies.borrow_mut())
    }

    /// The active area as plain text (what the program drew, regardless of
    /// where the viewport is scrolled): one line per row, trailing
    /// whitespace trimmed, by Ghostty's formatter.
    pub fn screen_text(&self) -> Result<String> {
        screen_text(&self.terminal)
    }

    /// Scrollback and active area as plain text, by Ghostty's formatter.
    /// `unwrap` joins soft-wrapped lines.
    pub fn all_text(&self, unwrap: bool) -> Result<String> {
        let mut formatter = Formatter::new(
            &self.terminal,
            FormatterOptions::new()
                .with_format(Format::Plain)
                .with_trim(true)
                .with_unwrap(unwrap),
        )?;
        let bytes = formatter.format_alloc(None)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Formatter options for a VT copy of a screen's content: soft-wrapped rows
/// run on so they wrap again; spaces are kept.
fn vt<'t, 's>() -> FormatterOptions<'t, 's> {
    FormatterOptions::new()
        .with_format(Format::Vt)
        .with_unwrap(true)
        .with_trim(false)
}

fn screen_extras<'t, 's>(options: FormatterOptions<'t, 's>) -> FormatterOptions<'t, 's> {
    options
        .with_cursor(true)
        .with_style(true)
        .with_hyperlink(true)
        .with_protection(true)
        .with_kitty_keyboard(true)
        .with_charsets(true)
}

/// The extras the formatter emits after the content.
fn all_extras<'t, 's>() -> FormatterOptions<'t, 's> {
    screen_extras(vt())
        .with_scrolling_region(true)
        .with_keyboard(true)
        .with_pwd(true)
}

fn format(terminal: &Terminal<'_, '_>, options: FormatterOptions<'_, '_>) -> Result<Vec<u8>> {
    let mut formatter = Formatter::new(terminal, options)?;
    Ok(formatter.format_alloc(None)?.to_vec())
}

/// The palette, modes and tab stops, which the formatter emits before
/// `content`. Here they follow it, so they cannot change how it is written
/// (e.g. without autowrap, or in insert mode). The alternate screen is
/// entered explicitly, and DECCOLM would change the width.
fn extras_before(terminal: &Terminal<'_, '_>, content: &[u8], palette: bool) -> Result<Vec<u8>> {
    let options = vt()
        .with_palette(palette)
        .with_modes(true)
        .with_tabstops(true);
    let bytes = format(terminal, options)?;
    let mut extras = bytes
        .strip_suffix(content)
        .context("the formatter's content changed with its extras")?
        .to_vec();
    for mode in ALT_SCREEN_MODES.into_iter().chain([Mode::_132_COLUMN]) {
        let set = format!("\x1b[?{}h", mode.value());
        while let Some(at) = extras
            .windows(set.len())
            .position(|window| window == set.as_bytes())
        {
            extras.drain(at..at + set.len());
        }
    }
    Ok(extras)
}

/// The extras the formatter emits after `content`.
fn extras_after(
    terminal: &Terminal<'_, '_>,
    content: &[u8],
    options: FormatterOptions<'_, '_>,
) -> Result<Vec<u8>> {
    let bytes = format(terminal, options)?;
    Ok(bytes
        .strip_prefix(content)
        .context("the formatter's content changed with its extras")?
        .to_vec())
}

/// Line feeds after `content` (the active screen's history and screen) that
/// put its last row where it is in `terminal`: the formatter leaves out
/// trailing blank rows, which would otherwise pull the screen into history.
fn pad(terminal: &Terminal<'_, '_>, content: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let rows = terminal.rows()?;
    let mut copy = Terminal::new(terminal.cols()?, rows)?;
    copy.set_scrollback_max_bytes(None)?;
    for chunk in content.chunks(crate::transport::CHUNK) {
        copy.vt_write(chunk);
    }
    let missing = terminal
        .scrollback_rows()?
        .saturating_sub(copy.scrollback_rows()?);
    if missing > 0 {
        // Down to the last row, then one scroll per missing history row.
        let below = usize::from(rows - 1 - copy.cursor_y()?.min(rows - 1));
        out.resize(out.len() + below + missing, b'\n');
    }
    Ok(())
}

/// Title and dynamic colours, which the formatter leaves out.
fn misc(terminal: &Terminal<'_, '_>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let title = terminal.title()?;
    if !title.is_empty() && !title.chars().any(char::is_control) {
        write!(out, "\x1b]2;{title}\x1b\\")?;
    }
    let colors = [
        (10, terminal.fg_color()?, terminal.default_fg_color()?),
        (11, terminal.bg_color()?, terminal.default_bg_color()?),
        (
            12,
            terminal.cursor_color()?,
            terminal.default_cursor_color()?,
        ),
    ];
    for (osc, color, default) in colors {
        if let Some(color) = color
            && Some(color) != default
        {
            write!(
                out,
                "\x1b]{osc};rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                color.r, color.g, color.b
            )?;
        }
    }
    Ok(out)
}

/// A bar or underline cursor as DECSCUSR, which the formatter leaves out.
fn cursor_shape(terminal: &Terminal<'static, '_>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut state = RenderState::new()?;
    let snapshot = state.update(terminal)?;
    let shape = match snapshot.cursor_visual_style()? {
        CursorVisualStyle::Underline => Some(3),
        CursorVisualStyle::Bar => Some(5),
        _ => None,
    };
    if let Some(shape) = shape {
        let steady = u8::from(!snapshot.cursor_blinking()?);
        write!(out, "\x1b[{} q", shape + steady)?;
    }
    Ok(out)
}

/// See [`Engine::screen_text`].
pub fn screen_text(terminal: &Terminal<'_, '_>) -> Result<String> {
    let (cols, rows) = (terminal.cols()?, terminal.rows()?);
    let start = terminal.grid_ref(Point::Active(PointCoordinate { x: 0, y: 0 }))?;
    let end = terminal.grid_ref(Point::Active(PointCoordinate {
        x: cols.saturating_sub(1),
        y: u32::from(rows.saturating_sub(1)),
    }))?;
    let selection = Selection::new(start, end, false);
    let bytes = terminal.format_selection_alloc(
        None,
        FormatOptions::new()
            .with_trim(true)
            .with_selection(&selection),
    )?;
    Ok(bytes
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use libghostty_vt::terminal::ScrollViewport;

    #[test]
    fn answers_cursor_and_device_queries_without_contacting_host() {
        let mut engine = Engine::new(80, 24).unwrap();
        engine.feed(b"abc\x1b[6n").unwrap();
        assert_eq!(engine.take_replies(), b"\x1b[1;4R");
        engine.feed(b"\x1b[c").unwrap();
        assert!(!engine.take_replies().is_empty());
        engine.feed(b"\x1b[18t").unwrap();
        assert_eq!(engine.take_replies(), b"\x1b[8;24;80t");
    }

    #[test]
    fn resize_emits_in_band_reports_without_more_pty_output() {
        let mut engine = Engine::new(80, 24).unwrap();
        engine.feed(b"\x1b[?2048h").unwrap();
        // Enabling mode 2048 reports the current size immediately.
        assert_eq!(engine.take_replies(), b"\x1b[48;24;80;0;0t");
        engine.resize(101, 31, 9, 18).unwrap();
        assert_eq!(engine.take_replies(), b"\x1b[48;31;101;558;909t");
        engine.resize(47, 12, 9, 18).unwrap();
        assert_eq!(engine.take_replies(), b"\x1b[48;12;47;216;423t");
        assert!(engine.take_replies().is_empty());
    }

    /// What a snapshot must reproduce: text, cursor, the modes that matter.
    fn state(engine: &Engine) -> String {
        let terminal = &engine.terminal;
        let modes = [
            Mode::DECCKM,
            Mode::BRACKETED_PASTE,
            Mode::NORMAL_MOUSE,
            Mode::ANY_MOUSE,
            Mode::SGR_MOUSE,
            Mode::FOCUS_EVENT,
            Mode::WRAPAROUND,
            Mode::INSERT,
            Mode::CURSOR_VISIBLE,
            Mode::ALT_SCREEN_SAVE,
        ]
        .map(|mode| terminal.mode(mode).unwrap());
        format!(
            "vt {:?}\npalette {:?}\nfg {:?}\nscreen {:?}\nall {:?}\ncursor {},{} wrap {}\nmodes {modes:?}\nactive {:?}\ntitle {:?}\nrows {}\npwd {:?}",
            String::from_utf8_lossy(&format(terminal, vt()).unwrap()),
            terminal.color_palette().unwrap().0[1],
            terminal.fg_color().unwrap(),
            engine.screen_text().unwrap(),
            engine.all_text(true).unwrap(),
            terminal.cursor_x().unwrap(),
            terminal.cursor_y().unwrap(),
            terminal.is_cursor_pending_wrap().unwrap(),
            terminal.active_screen().unwrap(),
            terminal.title().unwrap(),
            terminal.scrollback_rows().unwrap(),
            terminal.pwd().unwrap(),
        )
    }

    /// Feeds `input` to an engine, restores a fresh one from its snapshot,
    /// and checks they agree, then again after `after` reaches both.
    fn restores(cols: u16, rows: u16, input: &[u8], after: &[u8]) -> (Engine, Engine) {
        let mut source = Engine::new(cols, rows).unwrap();
        source.terminal.set_scrollback_max_bytes(None).unwrap();
        source.terminal.vt_write(input);
        source.take_replies();
        let snapshot = source.snapshot().unwrap();
        let mut copy = Engine::new(cols, rows).unwrap();
        copy.terminal.set_scrollback_max_bytes(None).unwrap();
        copy.prime(&snapshot);
        assert!(copy.take_replies().is_empty());
        assert_eq!(state(&copy), state(&source), "snapshot {snapshot:?}");
        // The source is unchanged by the snapshot.
        assert_eq!(source.snapshot().unwrap(), snapshot);
        source.feed(after).unwrap();
        copy.feed(after).unwrap();
        assert_eq!(state(&copy), state(&source), "after; snapshot {snapshot:?}");
        (source, copy)
    }

    #[test]
    fn snapshot_restores_history_soft_wraps_and_trailing_blank_rows() {
        let mut input = Vec::new();
        for n in 1..=30 {
            input.extend_from_slice(format!("line {n}\r\n").as_bytes());
        }
        // Soft-wrapped, styled, wide, then a screen with blank rows below.
        input.extend_from_slice(
            "\x1b[1;31mred\x1b[0m 0123456789abcdefghijklmnopqrstuvwxyz 漢字\r\n".as_bytes(),
        );
        input.extend_from_slice(b"\x1b[2J\x1b[Hprompt $ ");
        restores(20, 6, &input, b"typed\r\nmore\r\n");
        // Few rows, no history; the cursor in the middle of a blank screen.
        restores(20, 6, b"one\r\ntwo\x1b[5;7H", b"x");
        // Pending wrap at the last column.
        restores(10, 3, b"0123456789", b"wrapped");
        restores(10, 3, b"", b"first");
    }

    #[test]
    fn snapshot_restores_modes_title_and_the_alternate_screen() {
        let mut input = Vec::new();
        for n in 1..=12 {
            input.extend_from_slice(format!("shell {n}\r\n").as_bytes());
        }
        input.extend_from_slice(b"$ vim\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h");
        input.extend_from_slice(b"\x1b]4;1;rgb:12/34/56\x1b\\\x1b]10;rgb:aa/bb/cc\x07");
        input.extend_from_slice(b"\x1b]2;editor title\x07\x1b]7;file://host/tmp\x07\x1b[5 q");
        input.extend_from_slice(
            b"\x1b[?1049h\x1b[H\x1b[44mstatus\x1b[0m\x1b[4;3Hbody\x1b[4h\x1b[?25l",
        );
        let (source, copy) = restores(24, 6, &input, b"\x1b[?1049l\x1b[4l$ back\r\n");
        assert_eq!(state(&copy), state(&source));
        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&copy.terminal).unwrap();
        assert_eq!(
            snapshot.cursor_visual_style().unwrap(),
            CursorVisualStyle::Bar
        );
        // Also with the legacy alternate screen, which keeps no cursor.
        restores(24, 6, b"before\r\n\x1b[?47hin alt", b"\x1b[?47lout");
    }

    #[test]
    fn snapshot_carries_a_split_sequence_over() {
        // Output continues mid-sequence, mid-character after the snapshot.
        restores(20, 4, b"abc\x1b]2;ti", b"tle\x07\x1b[31mred");
        restores(20, 4, b"abc\x1b[3", b"1mred\x1b[0m");
        restores(
            20,
            4,
            "x\u{6f22}".as_bytes().split_at(3).0,
            &"x\u{6f22}y".as_bytes()[3..],
        );
    }

    #[test]
    fn alternate_screen_restores_shell_and_resize_preserves_history() {
        let mut engine = Engine::new(10, 2).unwrap();
        engine.feed(b"shell\r\nline two\r\nline three").unwrap();
        assert!(engine.terminal.scrollback_rows().unwrap() > 0);
        engine.feed(b"\x1b[?1049heditor").unwrap();
        assert_eq!(engine.terminal.active_screen().unwrap(), Screen::Alternate);
        engine.feed(b"\x1b[?1049l").unwrap();
        assert_eq!(engine.terminal.active_screen().unwrap(), Screen::Primary);
        engine.terminal.resize(20, 4, 0, 0).unwrap();
        engine.terminal.scroll_viewport(ScrollViewport::Top);
        assert_eq!(engine.terminal.cols().unwrap(), 20);
    }
}

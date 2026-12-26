//! Embedded terminal for remote TUIs.
//!
//! `magpie tui` expects a real terminal. Instead of tearing down
//! remote-state's UI and handing over the alternate screen, the SSH child runs
//! in a local pseudo-terminal, its output is parsed with `vt100`, and the live
//! screen is drawn inside a bordered modal. Terminal queries from the remote
//! program (foreground/background colour, cursor position, device attributes,
//! window size) are answered by this wrapper, so they never block waiting for
//! a reply.

use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{
    native_pty_system, Child, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize,
};
use ratatui::backend::Backend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use vt100::{Color as VtColor, Parser, Screen};

use crate::render::Tone;

pub type Rgb8 = (u8, u8, u8);

/// Terminal foreground/background learned from the user's real terminal at
/// startup. Embedded remote TUIs receive these answers when they query the
/// terminal, so their theme matches the surrounding UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalPalette {
    pub fg: Rgb8,
    pub bg: Rgb8,
}

impl TerminalPalette {
    /// Fallback when the real terminal did not answer the startup colour
    /// query. `COLORFGBG` gives a useful light/dark hint when present.
    pub fn fallback() -> Self {
        let light = std::env::var("COLORFGBG")
            .ok()
            .and_then(|v| v.rsplit(';').next()?.trim().parse::<u8>().ok())
            .is_some_and(|bg| matches!(bg, 7 | 15));
        if light {
            Self {
                fg: (30, 30, 30),
                bg: (250, 250, 250),
            }
        } else {
            Self {
                fg: (212, 212, 212),
                bg: (30, 30, 30),
            }
        }
    }
}

pub struct TuiSpec {
    /// Short title shown in the modal border, e.g. `Magpie TUI`.
    pub title: &'static str,
    pub alias: String,
    pub program: String,
    pub args: Vec<String>,
}

/// Run the remote TUI inside the framed modal until it exits or the user
/// presses Ctrl-]. The outer `io::Result` is for local terminal I/O failures;
/// the inner result is the remote/PTY outcome shown as a notice.
pub fn run<B: Backend>(
    terminal: &mut Terminal<B>,
    spec: &TuiSpec,
    palette: Option<TerminalPalette>,
) -> io::Result<Result<(), String>> {
    let size = terminal.size()?;
    let initial = layout_for(Rect::new(0, 0, size.width, size.height));
    let rows = initial.screen.height.max(1);
    let cols = initial.screen.width.max(1);
    let palette = palette.unwrap_or_else(TerminalPalette::fallback);
    let mut session = match PtySession::spawn(&spec.program, &spec.args, rows, cols) {
        Ok(session) => session,
        Err(e) => return Ok(Err(e)),
    };
    let mut parser = Parser::new(rows, cols, 0);
    let mut queries = TerminalQueries::new(rows, cols, palette);
    let mut received = false;
    let mut dirty = true;
    let mut error_hold: Option<String> = None;
    let mut flash: Option<(String, bool, Instant)> = None;

    loop {
        let mut got_output = false;
        while let Ok(chunk) = session.try_recv() {
            received = true;
            got_output = true;
            handle_remote_chunk(&chunk, &mut parser, &mut queries, &mut session);
        }

        if error_hold.is_none() {
            match session.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(Ok(()));
                    }
                    // Give the reader a brief moment to flush the last bytes
                    // (for example ssh's own error message) before freezing
                    // the failure screen.
                    let mut deadline = Instant::now() + Duration::from_millis(150);
                    loop {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        match session.recv_timeout(left.min(Duration::from_millis(25))) {
                            Ok(chunk) => {
                                received = true;
                                got_output = true;
                                handle_remote_chunk(
                                    &chunk,
                                    &mut parser,
                                    &mut queries,
                                    &mut session,
                                );
                                deadline = Instant::now() + Duration::from_millis(60);
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    error_hold = Some(exit_message(spec, &status));
                    dirty = true;
                }
                Ok(None) => {}
                Err(e) => {
                    error_hold = Some(format!("{}: {e}", spec.title));
                    dirty = true;
                }
            }
        }

        if flash
            .as_ref()
            .is_some_and(|(_, _, until)| Instant::now() >= *until)
        {
            flash = None;
            dirty = true;
        }
        if got_output {
            dirty = true;
        }
        if dirty {
            let active_flash = flash.as_ref().map(|(text, ok, _)| (text.as_str(), *ok));
            terminal.draw(|f| {
                draw_frame(
                    f,
                    spec,
                    &parser,
                    received,
                    error_hold.as_deref(),
                    active_flash,
                );
            })?;
            dirty = false;
        }

        let poll_ms = if error_hold.is_some() { 80 } else { 16 };
        if event::poll(Duration::from_millis(poll_ms))? {
            match event::read()? {
                Event::Key(k) => {
                    if is_copy_key(&k) {
                        let (text, count) = copy_text(spec, parser.screen(), error_hold.as_deref());
                        let (msg, ok) = match crate::set_clipboard(&text) {
                            Ok(()) => (format!("copied {count} lines"), true),
                            Err(e) => (format!("copy failed: {e}"), false),
                        };
                        flash = Some((msg, ok, Instant::now() + Duration::from_secs(2)));
                        dirty = true;
                    } else if let Some(err) = error_hold.take() {
                        return Ok(Err(err));
                    } else if is_exit_key(&k) {
                        session.terminate();
                        return Ok(Ok(()));
                    } else if let Some(bytes) = encode_key(&k, parser.screen().application_cursor())
                    {
                        session.send(&bytes);
                    }
                }
                Event::Resize(_, _) => {
                    let size = terminal.size()?;
                    let layout = layout_for(Rect::new(0, 0, size.width, size.height));
                    let rows = layout.screen.height.max(1);
                    let cols = layout.screen.width.max(1);
                    session.resize(rows, cols);
                    parser.set_size(rows, cols);
                    queries.set_size(rows, cols);
                    dirty = true;
                }
                Event::Mouse(_) => {}
                _ => {}
            }
        }
    }
}

fn exit_message(spec: &TuiSpec, status: &ExitStatus) -> String {
    match status.signal() {
        Some(signal) => format!("{} terminated by {}", spec.title, signal),
        None => format!("{} exited with status {}", spec.title, status.exit_code()),
    }
}

fn handle_remote_chunk(
    bytes: &[u8],
    parser: &mut Parser,
    queries: &mut TerminalQueries,
    session: &mut PtySession,
) {
    parser.process(bytes);
    for response in queries.feed(bytes) {
        session.send(&response);
    }
}

fn is_copy_key(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('C'))
}

fn is_exit_key(k: &KeyEvent) -> bool {
    if !k.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    // Legacy terminal input encodes Ctrl-] as 0x1d, which crossterm reports
    // as Ctrl+5 (the same byte); accept both spellings plus shift-].
    matches!(
        k.code,
        KeyCode::Char(']') | KeyCode::Char('}') | KeyCode::Char('5')
    )
}

fn encode_key(k: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let maybe_alt = |bytes: Vec<u8>| {
        if alt {
            let mut out = Vec::with_capacity(bytes.len() + 1);
            out.push(0x1b);
            out.extend_from_slice(&bytes);
            out
        } else {
            bytes
        }
    };
    let arrow =
        |normal: &[u8], app: &[u8]| maybe_alt(if app_cursor { app } else { normal }.to_vec());
    match k.code {
        KeyCode::Char(c) => {
            if ctrl {
                let lower = c.to_ascii_lowercase();
                let byte = match lower {
                    'a'..='z' => Some((lower as u8).saturating_sub(b'a').saturating_add(1)),
                    ' ' | '@' => Some(0),
                    '[' => Some(27),
                    '\\' | '4' => Some(28),
                    ']' | '5' => Some(29),
                    '^' | '6' => Some(30),
                    '_' | '7' => Some(31),
                    _ => None,
                };
                byte.map(|b| maybe_alt(vec![b]))
            } else {
                let mut buf = [0u8; 4];
                let encoded = c.encode_utf8(&mut buf).as_bytes().to_vec();
                Some(maybe_alt(encoded))
            }
        }
        KeyCode::Enter => Some(maybe_alt(b"\r".to_vec())),
        KeyCode::Tab => Some(maybe_alt(b"\t".to_vec())),
        KeyCode::BackTab => Some(maybe_alt(b"\x1b[Z".to_vec())),
        KeyCode::Backspace => Some(maybe_alt(vec![0x7f])),
        KeyCode::Esc => Some(maybe_alt(vec![0x1b])),
        KeyCode::Up => Some(arrow(b"\x1b[A", b"\x1bOA")),
        KeyCode::Down => Some(arrow(b"\x1b[B", b"\x1bOB")),
        KeyCode::Right => Some(arrow(b"\x1b[C", b"\x1bOC")),
        KeyCode::Left => Some(arrow(b"\x1b[D", b"\x1bOD")),
        KeyCode::Home => Some(arrow(b"\x1b[H", b"\x1bOH")),
        KeyCode::End => Some(arrow(b"\x1b[F", b"\x1bOF")),
        KeyCode::PageUp => Some(maybe_alt(b"\x1b[5~".to_vec())),
        KeyCode::PageDown => Some(maybe_alt(b"\x1b[6~".to_vec())),
        KeyCode::Insert => Some(maybe_alt(b"\x1b[2~".to_vec())),
        KeyCode::Delete => Some(maybe_alt(b"\x1b[3~".to_vec())),
        KeyCode::F(n) => {
            let seq: &[u8] = match n {
                1 => b"\x1bOP",
                2 => b"\x1bOQ",
                3 => b"\x1bOR",
                4 => b"\x1bOS",
                5 => b"\x1b[15~",
                6 => b"\x1b[17~",
                7 => b"\x1b[18~",
                8 => b"\x1b[19~",
                9 => b"\x1b[20~",
                10 => b"\x1b[21~",
                11 => b"\x1b[23~",
                12 => b"\x1b[24~",
                _ => return None,
            };
            Some(maybe_alt(seq.to_vec()))
        }
        _ => None,
    }
}

/// Answers terminal queries emitted by the remote TUI. Partial escape
/// sequences are kept until the next chunk arrives, so chunk boundaries do
/// not matter.
struct TerminalQueries {
    pending: Vec<u8>,
    rows: u16,
    cols: u16,
    fg: Rgb8,
    bg: Rgb8,
}

impl TerminalQueries {
    fn new(rows: u16, cols: u16, palette: TerminalPalette) -> Self {
        Self {
            pending: Vec::new(),
            rows,
            cols,
            fg: palette.fg,
            bg: palette.bg,
        }
    }

    fn set_size(&mut self, rows: u16, cols: u16) {
        self.rows = rows;
        self.cols = cols;
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < self.pending.len() {
            if self.pending[i] != 0x1b {
                i += 1;
                continue;
            }
            let rest = &self.pending[i..];
            let mut wait = false;
            let mut matched = false;

            for (pat, code, rgb) in [
                (b"\x1b]11;?".as_slice(), "11", self.bg),
                (b"\x1b]10;?".as_slice(), "10", self.fg),
            ] {
                if rest.starts_with(pat) {
                    if let Some(tlen) = osc_terminator_len(&rest[pat.len()..]) {
                        out.push(color_response(code, rgb));
                        i += pat.len() + tlen;
                        matched = true;
                    } else {
                        wait = true;
                    }
                    break;
                }
                if pat.starts_with(rest) {
                    wait = true;
                    break;
                }
            }
            if matched {
                continue;
            }
            if wait {
                break;
            }

            if rest.starts_with(b"\x1b[18t") {
                out.push(format!("\x1b[8;{};{}t", self.rows, self.cols).into_bytes());
                i += 5;
                continue;
            }
            if b"\x1b[18t".starts_with(rest) {
                break;
            }

            let fixed: [(&[u8], &[u8]); 6] = [
                (&b"\x1b[6n"[..], &b"\x1b[1;1R"[..]),
                (&b"\x1b[5n"[..], &b"\x1b[0n"[..]),
                (&b"\x1b[>0c"[..], &b"\x1b[>0;0;0c"[..]),
                (&b"\x1b[>c"[..], &b"\x1b[>0;0;0c"[..]),
                (&b"\x1b[0c"[..], &b"\x1b[?1;2c"[..]),
                (&b"\x1b[c"[..], &b"\x1b[?1;2c"[..]),
            ];
            for (pat, resp) in fixed {
                if rest.starts_with(pat) {
                    out.push(resp.to_vec());
                    i += pat.len();
                    matched = true;
                    break;
                }
                if pat.starts_with(rest) {
                    wait = true;
                    break;
                }
            }
            if wait {
                break;
            }
            if matched {
                continue;
            }
            i += 1;
        }
        if i > 0 {
            self.pending.drain(..i);
        }
        if self.pending.len() > 1024 {
            let cut = self.pending.len() - 256;
            self.pending.drain(..cut);
        }
        out
    }
}

fn osc_terminator_len(rest: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == 0x07 {
            return Some(i + 1);
        }
        if rest[i] == 0x1b && i + 1 < rest.len() && rest[i + 1] == b'\\' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn color_response(code: &str, rgb: Rgb8) -> Vec<u8> {
    let (r, g, b) = rgb;
    format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\").into_bytes()
}

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl PtySession {
    fn spawn(program: &str, args: &[String], rows: u16, cols: u16) -> Result<Self, String> {
        let pty_system = native_pty_system();
        let PtyPair { master, slave } = pty_system
            .openpty(pty_size(rows, cols))
            .map_err(|e| format!("cannot open pseudo-terminal: {e}"))?;
        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");
        let child = slave
            .spawn_command(cmd)
            .map_err(|e| format!("cannot start {}: {e}", program))?;
        // The child owns the slave side now. Dropping the parent's copy lets
        // reads from the master observe exit/HUP instead of hanging forever.
        drop(slave);
        let mut reader = master
            .try_clone_reader()
            .map_err(|e| format!("cannot read pseudo-terminal: {e}"))?;
        let writer = master
            .take_writer()
            .map_err(|e| format!("cannot write pseudo-terminal: {e}"))?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            master,
            child,
            writer,
            rx,
        })
    }

    fn resize(&self, rows: u16, cols: u16) {
        let _ = self.master.resize(pty_size(rows, cols));
    }

    fn send(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    fn try_recv(&self) -> Result<Vec<u8>, TryRecvError> {
        self.rx.try_recv()
    }

    fn recv_timeout(&self, wait: Duration) -> Result<Vec<u8>, RecvTimeoutError> {
        self.rx.recv_timeout(wait)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn terminate(&mut self) {
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

struct ModalLayout {
    outer: Rect,
    screen: Rect,
    footer: Rect,
}

fn layout_for(area: Rect) -> ModalLayout {
    let outer = if area.width >= 12 && area.height >= 6 {
        Rect {
            x: area.x + 1,
            y: area.y + 1,
            width: area.width - 2,
            height: area.height - 2,
        }
    } else {
        area
    };
    let inner_x = outer.x.saturating_add(1);
    let inner_y = outer.y.saturating_add(1);
    let inner_w = outer.width.saturating_sub(2);
    let inner_h = outer.height.saturating_sub(2);
    let footer_h = if inner_h >= 2 { 1 } else { 0 };
    let screen_h = inner_h.saturating_sub(footer_h);
    ModalLayout {
        outer,
        screen: Rect {
            x: inner_x,
            y: inner_y,
            width: inner_w,
            height: screen_h,
        },
        footer: Rect {
            x: inner_x,
            y: inner_y + screen_h,
            width: inner_w,
            height: footer_h,
        },
    }
}

fn draw_frame(
    f: &mut Frame,
    spec: &TuiSpec,
    parser: &Parser,
    received: bool,
    error_hold: Option<&str>,
    flash: Option<(&str, bool)>,
) {
    let layout = layout_for(f.area());
    f.render_widget(Clear, layout.outer);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(crate::style(Tone::Accent))
        .title(Span::styled(
            format!(" {} · {} ", spec.title, spec.alias),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    f.render_widget(block, layout.outer);
    if layout.screen.width > 0 && layout.screen.height > 0 {
        let lines = screen_lines(parser.screen(), layout.screen.height, layout.screen.width);
        f.render_widget(Paragraph::new(lines), layout.screen);
    }
    if layout.footer.height > 0 && layout.footer.width > 0 {
        f.render_widget(
            Paragraph::new(footer_line(spec, received, error_hold, flash)),
            layout.footer,
        );
    }
}

fn footer_line(
    spec: &TuiSpec,
    received: bool,
    error_hold: Option<&str>,
    flash: Option<(&str, bool)>,
) -> Line<'static> {
    if let Some((text, ok)) = flash {
        let tone = if ok { Tone::Green } else { Tone::Red };
        return Line::from(Span::styled(text.to_string(), crate::style(tone)));
    }
    if let Some(err) = error_hold {
        return Line::from(vec![
            Span::styled(err.to_string(), crate::style(Tone::Red)),
            Span::styled(
                "  ·  any key closes  ·  Ctrl-C copy screen",
                crate::style(Tone::Accent),
            ),
        ]);
    }
    if !received {
        return Line::from(Span::styled(
            format!(
                "connecting to {}…  ·  Ctrl-] return to remote-state",
                spec.alias
            ),
            crate::style(Tone::Dim),
        ));
    }
    Line::from(vec![
        Span::styled("Ctrl-C copy screen", crate::style(Tone::Accent)),
        Span::styled("  ·  ", crate::style(Tone::Dim)),
        Span::styled("Ctrl-] return to remote-state", crate::style(Tone::Accent)),
        Span::styled("  ·  keys go to the remote TUI", crate::style(Tone::Dim)),
    ])
}

fn vt_color(color: VtColor) -> Color {
    match color {
        VtColor::Default => Color::Reset,
        VtColor::Idx(i) => Color::Indexed(i),
        VtColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let mut modifiers = Modifier::empty();
    if cell.bold() {
        modifiers |= Modifier::BOLD;
    }
    if cell.italic() {
        modifiers |= Modifier::ITALIC;
    }
    if cell.underline() {
        modifiers |= Modifier::UNDERLINED;
    }
    if cell.inverse() {
        modifiers |= Modifier::REVERSED;
    }
    Style::default()
        .fg(vt_color(cell.fgcolor()))
        .bg(vt_color(cell.bgcolor()))
        .add_modifier(modifiers)
}

fn screen_lines(screen: &Screen, rows: u16, cols: u16) -> Vec<Line<'static>> {
    let (cursor_row, cursor_col) = screen.cursor_position();
    let show_cursor = !screen.hide_cursor();
    let mut lines = Vec::with_capacity(rows as usize);
    for row in 0..rows {
        let mut spans = Vec::with_capacity(cols as usize);
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                spans.push(Span::raw(" "));
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let contents = cell.contents();
            let text = if contents.is_empty() {
                " ".to_string()
            } else {
                contents
            };
            let mut style = cell_style(cell);
            if show_cursor && row == cursor_row && col == cursor_col {
                style = style.add_modifier(Modifier::REVERSED);
            }
            spans.push(Span::styled(text, style));
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn screen_text(screen: &Screen) -> (String, usize) {
    let (rows, cols) = screen.size();
    let mut lines = Vec::with_capacity(rows as usize);
    for row in 0..rows {
        let mut line = String::new();
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                line.push(' ');
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let contents = cell.contents();
            if contents.is_empty() {
                line.push(' ');
            } else {
                line.push_str(&contents);
            }
        }
        lines.push(line.trim_end().to_string());
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let count = lines.iter().filter(|line| !line.is_empty()).count();
    (lines.join("\n"), count)
}

fn copy_text(spec: &TuiSpec, screen: &Screen, error_hold: Option<&str>) -> (String, usize) {
    let (body, mut count) = screen_text(screen);
    let mut out = format!("{} · {}\n\n", spec.title, spec.alias);
    out.push_str(&body);
    if let Some(err) = error_hold {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(err);
        count += 1;
    }
    out.push('\n');
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rs-embedded-tui-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn palette() -> TerminalPalette {
        TerminalPalette {
            fg: (0x12, 0x34, 0x56),
            bg: (0x1e, 0x1e, 0x1e),
        }
    }

    #[test]
    fn queries_answer_colors_cursor_device_attributes_and_size() {
        let mut q = TerminalQueries::new(30, 100, palette());
        let out = q.feed(b"\x1b]11;?\x1b\\\x1b[6n");
        assert_eq!(out.len(), 2);
        assert_eq!(
            String::from_utf8(out[0].clone()).unwrap(),
            "\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"
        );
        assert_eq!(String::from_utf8(out[1].clone()).unwrap(), "\x1b[1;1R");

        let out = q.feed(b"\x1b[18t\x1b[c\x1b[>c\x1b[5n");
        let text: Vec<String> = out
            .into_iter()
            .map(|r| String::from_utf8(r).unwrap())
            .collect();
        assert_eq!(
            text,
            vec!["\x1b[8;30;100t", "\x1b[?1;2c", "\x1b[>0;0;0c", "\x1b[0n"]
        );

        q.set_size(24, 80);
        let out = q.feed(b"\x1b]10;?\x07\x1b[18t");
        assert_eq!(
            String::from_utf8(out[0].clone()).unwrap(),
            "\x1b]10;rgb:1212/3434/5656\x1b\\"
        );
        assert_eq!(String::from_utf8(out[1].clone()).unwrap(), "\x1b[8;24;80t");
    }

    #[test]
    fn queries_survive_split_chunks_and_ignore_plain_output() {
        let mut q = TerminalQueries::new(24, 80, palette());
        assert!(q.feed(b"hello \x1b]1").is_empty());
        assert!(q.feed(b"1;?\x1b").is_empty());
        let out = q.feed(b"\\");
        assert_eq!(out.len(), 1);
        assert_eq!(
            String::from_utf8(out[0].clone()).unwrap(),
            "\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"
        );
        // The answered query is consumed; the next chunk is not answered twice.
        assert!(q.feed(b"world").is_empty());

        assert!(q.feed(b"\x1b[").is_empty());
        let out = q.feed(b"6n");
        assert_eq!(out.len(), 1);
        assert_eq!(String::from_utf8(out[0].clone()).unwrap(), "\x1b[1;1R");
    }

    #[test]
    fn encodes_common_keys_and_application_cursor_sequences() {
        let key = |code, mods| KeyEvent::new(code, mods);
        assert_eq!(
            encode_key(&key(KeyCode::Char('a'), KeyModifiers::NONE), false),
            Some(b"a".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            Some(vec![3])
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('x'), KeyModifiers::ALT), false),
            Some(vec![0x1b, b'x'])
        );
        assert_eq!(
            encode_key(&key(KeyCode::Enter, KeyModifiers::NONE), false),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::Backspace, KeyModifiers::NONE), false),
            Some(vec![0x7f])
        );
        assert_eq!(
            encode_key(&key(KeyCode::Up, KeyModifiers::NONE), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::Up, KeyModifiers::NONE), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::PageDown, KeyModifiers::NONE), false),
            Some(b"\x1b[6~".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::F(5), KeyModifiers::NONE), false),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char(']'), KeyModifiers::CONTROL), false),
            Some(vec![29])
        );
        // crossterm reports legacy Ctrl-\ .. Ctrl-_ bytes as Ctrl+4 .. Ctrl+7.
        assert_eq!(
            encode_key(&key(KeyCode::Char('4'), KeyModifiers::CONTROL), false),
            Some(vec![28])
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('6'), KeyModifiers::CONTROL), false),
            Some(vec![30])
        );
        assert!(is_exit_key(&key(KeyCode::Char(']'), KeyModifiers::CONTROL)));
        assert!(is_exit_key(&key(KeyCode::Char('5'), KeyModifiers::CONTROL)));
        assert!(!is_exit_key(&key(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_exit_key(&key(KeyCode::Char(']'), KeyModifiers::NONE)));
    }

    #[test]
    fn renders_screen_cells_with_vt100_colours_and_cursor() {
        let mut parser = Parser::new(2, 6, 0);
        parser.process(b"\x1b[31mhi\x1b[0m\x1b[?25l");
        let lines = screen_lines(parser.screen(), 2, 6);
        assert_eq!(lines.len(), 2);
        let row: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(row, "hi    ");
        assert_eq!(lines[0].spans[0].content.as_ref(), "h");
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Indexed(1)));

        let (text, count) = screen_text(parser.screen());
        assert_eq!(text, "hi");
        assert_eq!(count, 1);

        parser.process(b"\x1b[?25h\x1b[2;3HX\x1b[2;3H");
        let lines = screen_lines(parser.screen(), 2, 6);
        let cursor_span = &lines[1].spans[2];
        assert_eq!(cursor_span.content.as_ref(), "X");
        assert!(
            cursor_span.style.add_modifier.contains(Modifier::REVERSED),
            "{:?}",
            cursor_span.style
        );

        let spec = TuiSpec {
            title: "Magpie TUI",
            alias: "gpu-a".into(),
            program: "ssh".into(),
            args: Vec::new(),
        };
        let (copy, count) = copy_text(
            &spec,
            parser.screen(),
            Some("Magpie TUI exited with status 255"),
        );
        assert!(copy.starts_with("Magpie TUI · gpu-a\n\nhi\n"), "{copy:?}");
        assert!(
            copy.contains("Magpie TUI exited with status 255"),
            "{copy:?}"
        );
        assert_eq!(count, 3);
    }

    #[test]
    fn layout_frames_the_remote_screen_and_pins_a_footer() {
        let layout = layout_for(Rect::new(0, 0, 120, 36));
        assert_eq!(layout.outer, Rect::new(1, 1, 118, 34));
        assert_eq!(layout.screen.width, 116);
        assert_eq!(layout.screen.height, 31);
        assert_eq!(layout.footer, Rect::new(2, 33, 116, 1));
        // Tiny terminals do not panic or underflow.
        let tiny = layout_for(Rect::new(0, 0, 4, 2));
        assert_eq!(tiny.outer, Rect::new(0, 0, 4, 2));
        assert_eq!(tiny.screen.height, 0);
    }

    #[cfg(unix)]
    #[test]
    fn pty_session_gives_child_a_terminal_and_reports_output() {
        let dir = tmpdir("pty");
        let script = "test -t 0 && test -t 1 && printf 'TTY_OK'";
        let mut session = PtySession::spawn("/bin/sh", &["-c".into(), script.into()], 12, 40)
            .expect("spawn pty child");
        let mut output = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut status = None;
        while Instant::now() < deadline {
            while let Ok(chunk) = session.try_recv() {
                output.extend_from_slice(&chunk);
            }
            if status.is_none() {
                status = session.try_wait().unwrap();
            }
            if status.is_some() {
                // Drain once more after exit.
                while let Ok(chunk) = session.try_recv() {
                    output.extend_from_slice(&chunk);
                }
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("TTY_OK"), "{text:?}");
        let status = status.expect("child should exit");
        assert!(status.success(), "{status:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pty_session_terminate_stops_a_long_running_child() {
        let mut session = PtySession::spawn("/bin/sh", &["-c".into(), "sleep 30".into()], 12, 40)
            .expect("spawn pty child");
        thread::sleep(Duration::from_millis(60));
        session.terminate();
        let status = session.try_wait().unwrap();
        assert!(status.is_some(), "terminated child must be reaped");
    }
}

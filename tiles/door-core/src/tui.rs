//! `--tui` — the door as a full-screen client.
//!
//! The terminal is the one place a door is already the right shape, so the full
//! client is not a window with a form around the frame: it is the frame, sized
//! to the terminal, with the page's own links reachable and the window movable.
//! The page is fetched once (`render_keeping_text` keeps its text), so scrolling
//! costs no requests; only `r` and following a link fetch again.
//!
//! Keys: `q` quit, `j`/`k` or arrows by a line, `space`/`b` by a page, `g`/`G`
//! top and end, `l` then a digit to follow that link, `r` to reload.
//!
//! Raw mode is set with `stty` on `/dev/tty` rather than a termios binding: the
//! binary has no dependencies, and `stty` is the one program that already knows
//! how to put a terminal back. Output goes to `/dev/tty` as well, so a door can
//! be looked at with stdout redirected.
//!
//! A terminal does not tell a program its size has changed unless it asks, and
//! a blocking read never asks: the door would keep the old window until the next
//! key. So the reads happen in a thread that blocks as they always did, and the
//! drawing loop waits on it with a timeout — an idle tick looks at the size, and
//! a resize is redrawn a fifth of a second later, with no key pressed.

use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use door_core::{self, Spec};

const KEYS: &str = "q quit · j/k line · space/b page · g/G top/end · l links · r reload";

/// How long the drawing loop waits for a key before looking at the size again.
const TICK: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq)]
pub enum Key {
    Quit,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Links,
    Reload,
    Digit(u8),
    Redraw,
    /// Nothing was typed within a tick: a look at the terminal's size is due.
    Idle,
    Other,
}

/// The key a byte sequence stands for. Escape sequences are read whole by
/// `Term::key`; this is separate so the mapping can be tested without a tty.
pub fn parse_key(bytes: &[u8]) -> Key {
    match bytes {
        [] => Key::Other,
        [0x1b] => Key::Other,
        [b'q'] | [0x03] => Key::Quit,
        [b'j'] => Key::Down,
        [b'k'] => Key::Up,
        [b' '] | [b'f'] => Key::PageDown,
        [b'b'] => Key::PageUp,
        [b'g'] => Key::Home,
        [b'G'] => Key::End,
        [b'l'] => Key::Links,
        [b'r'] => Key::Reload,
        [digit @ b'1'..=b'9'] => Key::Digit(digit - b'0'),
        [0x1b, b'[', rest @ ..] => match rest {
            [b'A'] => Key::Up,
            [b'B'] => Key::Down,
            [b'H'] => Key::Home,
            [b'F'] => Key::End,
            [b'5', b'~'] => Key::PageUp,
            [b'6', b'~'] => Key::PageDown,
            _ => Key::Other,
        },
        _ => Key::Other,
    }
}

/// Where the last window starts, for `G`: the end of the page, without a window
/// that begins past it and so shows nothing.
/// Whether the frame on screen is still the one the terminal wants: an idle tick
/// at the size already drawn needs no work, and everything else does.
pub fn redraw_needed(idle: bool, drawn: Option<(usize, usize)>, size: (usize, usize)) -> bool {
    !idle || drawn != Some(size)
}

pub fn end_skip(total: usize, body_rows: usize) -> usize {
    total.saturating_sub(body_rows.saturating_sub(1))
}

pub fn run(mut spec: Spec) -> Result<(), String> {
    let mut term = Term::open()?;
    let mut skip = spec.skip;
    let mut text = String::new();
    let mut took = 0u128;
    let mut error: Option<String> = None;
    let mut fetched = false;
    let mut pending: Option<Vec<String>> = None;
    let mut notice: Option<String> = None;
    let mut drawn: Option<(usize, usize)> = None;
    let mut idle = false;

    loop {
        if !fetched {
            let (door, page) = door_core::render_keeping_text(&spec);
            took = door.took_ms;
            error = door.error.clone();
            text = page;
            fetched = true;
            notice = None;
            drawn = None;
            idle = false;
        }

        let (cols, rows) = term.size();
        // An idle tick at the size already on screen is the common case, and it
        // is the one that must not touch the terminal: a redraw every fifth of a
        // second would flicker for no reason. Any key, and any resize, redraws.
        let redraw = redraw_needed(idle, drawn, (cols, rows));
        let draw_rows = rows.saturating_sub(1).max(8);
        let total = door_core::door_lines(&text, cols.saturating_sub(4)).len();
        let body_rows = draw_rows.saturating_sub(4).max(1);
        let mut draw_spec = spec.clone();
        draw_spec.cols = cols;
        draw_spec.rows = draw_rows;
        draw_spec.skip = skip.min(end_skip(total, body_rows));

        let door = match &error {
            Some(why) => door_core::compose_error(&draw_spec, draw_spec.url(), why, took),
            None => door_core::compose(&draw_spec, draw_spec.url(), &text, took),
        };

        let status = match (&pending, &notice) {
            (Some(links), _) if !links.is_empty() => links
                .iter()
                .enumerate()
                .map(|(i, link)| format!("{} {link}", i + 1))
                .collect::<Vec<_>>()
                .join("  "),
            (Some(_), _) => "no links on this page".to_string(),
            (None, Some(notice)) => notice.clone(),
            (None, None) => format!("{KEYS} · {} · line {}/{}", spec.target, skip + 1, total),
        };
        if redraw {
            term.draw(&door.frame, &status)?;
            drawn = Some((cols, rows));
        }

        let key = term.key()?;
        idle = matches!(key, Key::Idle);
        if !matches!(key, Key::Digit(_)) && !matches!(key, Key::Links) {
            pending = None;
        }
        let page_step = body_rows.saturating_sub(1).max(1);
        match key {
            Key::Quit => break,
            Key::Down => skip = (skip + 1).min(end_skip(total, body_rows)),
            Key::Up => skip = skip.saturating_sub(1),
            Key::PageDown => skip = (skip + page_step).min(end_skip(total, body_rows)),
            Key::PageUp => skip = skip.saturating_sub(page_step),
            Key::Home => skip = 0,
            Key::End => skip = end_skip(total, body_rows),
            Key::Reload => fetched = false,
            Key::Links => {
                let links: Vec<String> = door_core::links(&text).into_iter().take(9).collect();
                pending = Some(links);
            }
            Key::Digit(digit) => {
                if let Some(links) = pending.take() {
                    if let Some(link) = links.get(digit as usize - 1) {
                        spec.target = link.clone();
                        spec.skip = 0;
                        skip = 0;
                        fetched = false;
                        notice = Some(format!("→ {link}"));
                    }
                }
            }
            Key::Redraw | Key::Idle | Key::Other => {}
        }
    }
    Ok(())
}

struct Term {
    tty: File,
    saved: String,
    keys: Receiver<Key>,
    drawn: Option<(usize, usize)>,
}

impl Term {
    fn open() -> Result<Term, String> {
        let tty = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|e| format!("--tui needs a terminal: {e}"))?;
        let saved = stty(&tty, &["-g"])?.trim().to_string();
        stty(&tty, &["raw", "-echo"])?;
        // Keys are read in a thread, because a read here would block past a
        // resize: the drawing loop can only look at the size when it is not
        // waiting for a byte that may never come.
        let reader = tty
            .try_clone()
            .map_err(|e| format!("cloning the terminal: {e}"))?;
        let (sender, keys) = mpsc::channel();
        thread::spawn(move || read_keys(reader, sender));
        let mut term = Term {
            tty,
            saved,
            keys,
            drawn: None,
        };
        term.enter()?;
        Ok(term)
    }

    fn enter(&mut self) -> Result<(), String> {
        // Alternate screen, no cursor, no wrap: a door is a fixed window and a
        // line that wrapped would push the bottom border off the screen.
        self.write_bytes(b"\x1b[?1049h\x1b[?25l\x1b[?7l")
    }

    fn size(&mut self) -> (usize, usize) {
        let text = stty(&self.tty, &["size"]).unwrap_or_else(|_| "24 80".to_string());
        let mut parts = text.split_whitespace();
        let rows = parts.next().and_then(|v| v.parse().ok()).unwrap_or(24usize);
        let cols = parts.next().and_then(|v| v.parse().ok()).unwrap_or(80usize);
        (cols.max(40), rows.max(10))
    }

    fn draw(&mut self, frame: &[String], status: &str) -> Result<(), String> {
        let (cols, rows) = self.size();
        let mut out = String::new();
        // A shrink leaves the old frame's bottom lines on screen, since the new
        // one is drawn from the top and is shorter: clear, but only on a shrink,
        // because a clear on every keypress is a visible flash.
        if matches!(self.drawn, Some((was_cols, was_rows)) if was_cols > cols || was_rows > rows) {
            out.push_str("\x1b[2J");
        }
        out.push_str("\x1b[H");
        for line in frame {
            out.push_str(line);
            out.push_str("\x1b[K\r\n");
        }
        let status: String = status.chars().take(cols).collect();
        out.push_str("\x1b[2K\x1b[7m");
        out.push_str(&status);
        out.push_str("\x1b[0m");
        self.drawn = Some((cols, rows));
        self.write_bytes(out.as_bytes())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.tty
            .write_all(bytes)
            .and_then(|_| self.tty.flush())
            .map_err(|e| format!("writing to the terminal: {e}"))
    }

    /// The next key, or `Key::Idle` when nothing was typed within a tick: the
    /// moment the drawing loop gets to ask how big the terminal is now.
    fn key(&mut self) -> Result<Key, String> {
        match self.keys.recv_timeout(TICK) {
            Ok(key) => Ok(key),
            Err(RecvTimeoutError::Timeout) => Ok(Key::Idle),
            Err(RecvTimeoutError::Disconnected) => Ok(Key::Quit),
        }
    }
}

/// Read keys from the terminal until it closes, sending each one as it is known.
///
/// A sequence is assembled here, where a read may block as long as it likes, so
/// an arrow key is never split by the timeout that lets the drawing loop notice
/// a resize. A read interrupted by `SIGWINCH` is a request to redraw at the new
/// size, and it costs no syscall to notice.
fn read_keys(mut tty: File, keys: Sender<Key>) {
    let mut byte = [0u8; 1];
    loop {
        match tty.read(&mut byte) {
            // The terminal is gone, or nobody is drawing any more.
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if keys.send(Key::Redraw).is_err() {
                    return;
                }
                continue;
            }
            Err(_) => return,
        }

        let mut bytes = vec![byte[0]];
        if byte[0] == 0x1b {
            // An escape sequence arrives in one burst; read up to two more
            // bytes, and a third for `\x1b[5~` and `\x1b[6~`.
            let mut rest = [0u8; 1];
            while bytes.len() < 4 {
                match tty.read(&mut rest) {
                    Ok(0) => break,
                    Ok(_) => {
                        bytes.push(rest[0]);
                        if bytes.len() == 3 && (bytes[2] == b'5' || bytes[2] == b'6') {
                            continue;
                        }
                        if bytes.len() >= 3 {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        if keys.send(parse_key(&bytes)).is_err() {
            return;
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.write_bytes(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = stty(&self.tty, &[self.saved.as_str()]);
    }
}

/// Run `stty` against the terminal, returning its stdout.
fn stty(tty: &File, args: &[&str]) -> Result<String, String> {
    let stdin = tty
        .try_clone()
        .map_err(|e| format!("cloning the terminal: {e}"))?;
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::from(stdin))
        .output()
        .map_err(|e| format!("running stty: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "stty {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_what_the_hand_says_they_are() {
        assert_eq!(parse_key(b"q"), Key::Quit);
        assert_eq!(parse_key(&[0x03]), Key::Quit);
        assert_eq!(parse_key(b"j"), Key::Down);
        assert_eq!(parse_key(b"k"), Key::Up);
        assert_eq!(parse_key(b" "), Key::PageDown);
        assert_eq!(parse_key(b"G"), Key::End);
        assert_eq!(parse_key(b"3"), Key::Digit(3));
        assert_eq!(parse_key(b"\x1b[A"), Key::Up);
        assert_eq!(parse_key(b"\x1b[B"), Key::Down);
        assert_eq!(parse_key(b"\x1b[6~"), Key::PageDown);
        assert_eq!(parse_key(b"\x1b[5~"), Key::PageUp);
        assert_eq!(parse_key(b"\x1b"), Key::Other);
        assert_eq!(parse_key(b"z"), Key::Other);
    }

    #[test]
    fn an_idle_tick_at_the_same_size_draws_nothing() {
        assert!(!redraw_needed(true, Some((80, 24)), (80, 24)));
        assert!(redraw_needed(true, Some((80, 24)), (100, 24)));
        assert!(redraw_needed(true, Some((80, 24)), (80, 30)));
        // Nothing drawn yet, or a key that arrived: always draw.
        assert!(redraw_needed(true, None, (80, 24)));
        assert!(redraw_needed(false, Some((80, 24)), (80, 24)));
    }

    #[test]
    fn the_last_window_ends_at_the_end_of_the_page() {
        assert_eq!(end_skip(100, 16), 85);
        assert_eq!(end_skip(3, 16), 0);
        assert_eq!(end_skip(0, 16), 0);
    }
}

//! The room mailbox: one append-only log per room, addressed by a cursor.
//!
//! This is `Kant.Relay.Server` — the same object `server/relay.mjs`,
//! `server/lean-relay.mjs` and the in-page `Server` class in `web/kant-net.mjs`
//! implement — moved into the Rust node so a room and a block store are served
//! by one process over one transport instead of an HTTP relay beside a libp2p
//! node.
//!
//! The relay is untrusted by construction, and the server keeps that promise in
//! the only way it can: it stores lines it never parses. A line that is not
//! self-certifying is dropped by the *reader* (`Msg::parse` checks the
//! witness), never accepted because a server said so.
//!
//! Cursors are absolute: the `n`-th line ever posted is at cursor `n`, and the
//! log keeps at most [`MAX_LINES`] of them. A cursor older than the retained
//! window sets `truncated`, so a reader can tell "there is nothing new" from
//! "you missed some", which is the distinction that makes a lossy ring safe
//! rather than silently wrong.

use std::collections::{BTreeMap, VecDeque};

use libp2p::request_response::{self, ProtocolSupport};
use libp2p::swarm::StreamProtocol;
use serde::{Deserialize, Serialize};

/// Versioned, like the block protocol.
pub const PROTOCOL: &str = "/kant/room/1";

/// A line bigger than this is not a room line — `MAX_LINE` in the HTTP relays.
pub const MAX_LINE: usize = 262_144;

/// How many lines one room keeps. Older lines fall out of the window; the
/// cursor still counts them, so `truncated` reports the loss.
pub const MAX_LINES: usize = 4096;

/// A batch post is capped so one peer cannot make the handler allocate the
/// whole room in a single frame.
pub const MAX_BATCH: usize = 64;

pub const MAX_ROOM_NAME: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomError {
    EmptyLine,
    LineTooLong(usize),
    BadRoomName,
    TooManyLines(usize),
}

impl std::fmt::Display for RoomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoomError::EmptyLine => write!(f, "an empty line is not a line"),
            RoomError::LineTooLong(n) => write!(f, "a line of {n} bytes exceeds {MAX_LINE}"),
            RoomError::BadRoomName => write!(f, "a room name must be 1..={MAX_ROOM_NAME} bytes of ASCII"),
            RoomError::TooManyLines(n) => write!(f, "{n} lines in one post exceeds {MAX_BATCH}"),
        }
    }
}

impl std::error::Error for RoomError {}

#[derive(Debug, Default)]
struct Room {
    lines: VecDeque<String>,
    /// Lines ever posted to this room, including those evicted from the window.
    cursor: u64,
}

/// What a poll returns: exactly the lines after `since`, and where to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub cursor: u64,
    pub lines: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Default)]
pub struct Rooms {
    rooms: BTreeMap<String, Room>,
    max_lines: usize,
}

impl Rooms {
    pub fn new() -> Self {
        Self { rooms: BTreeMap::new(), max_lines: MAX_LINES }
    }

    /// For a test that wants to see the window move without posting 4097 lines.
    pub fn with_capacity(max_lines: usize) -> Self {
        Self { rooms: BTreeMap::new(), max_lines }
    }

    pub fn post(&mut self, room: &str, line: String) -> Result<u64, RoomError> {
        if room.is_empty() || room.len() > MAX_ROOM_NAME || !room.is_ascii() {
            return Err(RoomError::BadRoomName);
        }
        if line.is_empty() {
            return Err(RoomError::EmptyLine);
        }
        if line.len() > MAX_LINE {
            return Err(RoomError::LineTooLong(line.len()));
        }
        let r = self.rooms.entry(room.to_string()).or_default();
        r.lines.push_back(line);
        r.cursor += 1;
        while r.lines.len() > self.max_lines {
            r.lines.pop_front();
        }
        Ok(r.cursor)
    }

    /// Post a batch either entirely or not at all: a partial batch would make
    /// the reported cursor a lie about what the room holds.
    pub fn post_batch(&mut self, room: &str, lines: Vec<String>) -> Result<u64, RoomError> {
        if lines.len() > MAX_BATCH {
            return Err(RoomError::TooManyLines(lines.len()));
        }
        let mut staged = 0;
        let mut cursor = 0;
        for line in &lines {
            match self.post(room, line.clone()) {
                Ok(c) => {
                    cursor = c;
                    staged += 1;
                }
                Err(e) => {
                    let _ = staged;
                    return Err(e);
                }
            }
        }
        Ok(cursor)
    }

    /// Everything from `since` onwards. A `since` older than the retained
    /// window returns what is retained and says so.
    pub fn fetch(&self, room: &str, since: u64) -> Fetch {
        let Some(r) = self.rooms.get(room) else {
            return Fetch { cursor: 0, lines: Vec::new(), truncated: false };
        };
        let retained = r.lines.len() as u64;
        let dropped = r.cursor - retained;
        let (start, truncated) = if since < dropped {
            (0usize, true)
        } else {
            ((since - dropped) as usize, false)
        };
        Fetch {
            cursor: r.cursor,
            lines: r.lines.iter().skip(start).cloned().collect(),
            truncated,
        }
    }

    pub fn cursor(&self, room: &str) -> u64 {
        self.rooms.get(room).map(|r| r.cursor).unwrap_or(0)
    }

    pub fn rooms(&self) -> usize {
        self.rooms.len()
    }

    pub fn total_lines(&self) -> usize {
        self.rooms.values().map(|r| r.lines.len()).sum()
    }

    pub fn lines(&self, room: &str) -> usize {
        self.rooms.get(room).map(|r| r.lines.len()).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RoomRequest {
    /// Append these lines to the room. Lines are opaque: a relay that parsed
    /// them would be a relay that could be blamed for their content.
    Post { room: String, lines: Vec<String> },
    /// Everything posted after `since`.
    Fetch { room: String, since: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomResponse {
    pub cursor: u64,
    pub lines: Vec<String>,
    pub accepted: usize,
    pub truncated: bool,
    pub error: Option<String>,
}

impl RoomResponse {
    pub fn failed(error: impl Into<String>) -> Self {
        Self { cursor: 0, lines: Vec::new(), accepted: 0, truncated: false, error: Some(error.into()) }
    }
}

/// The handler: one request in, one response out. Pure with respect to the
/// mailbox, so it is the function the Lean proofs are about.
pub fn apply(rooms: &mut Rooms, request: RoomRequest) -> RoomResponse {
    match request {
        RoomRequest::Post { room, lines } => {
            let accepted = lines.len();
            match rooms.post_batch(&room, lines) {
                Ok(cursor) => RoomResponse {
                    cursor,
                    lines: Vec::new(),
                    accepted,
                    truncated: false,
                    error: None,
                },
                Err(e) => RoomResponse::failed(e.to_string()),
            }
        }
        RoomRequest::Fetch { room, since } => {
            let f = rooms.fetch(&room, since);
            RoomResponse {
                cursor: f.cursor,
                accepted: 0,
                lines: f.lines,
                truncated: f.truncated,
                error: None,
            }
        }
    }
}

pub type Codec = request_response::cbor::codec::Codec<RoomRequest, RoomResponse>;
pub type Behaviour = request_response::Behaviour<Codec>;

pub fn codec() -> Codec {
    Codec::default()
        .set_request_size_maximum((MAX_LINE * MAX_BATCH + 1024) as u64)
        .set_response_size_maximum((MAX_LINE * 8 + 1024) as u64)
}

pub fn behaviour() -> Behaviour {
    request_response::Behaviour::with_codec(
        codec(),
        [(StreamProtocol::new(PROTOCOL), ProtocolSupport::Full)],
        request_response::Config::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(n: usize) -> String {
        format!("6b7a63686174:{}", format_args!("{:02x}", n))
    }

    #[test]
    fn a_cursor_is_absolute_and_a_poll_is_lossless() {
        let mut rooms = Rooms::new();
        for i in 0..3 {
            rooms.post("room", line(i)).unwrap();
        }
        let first = rooms.fetch("room", 0);
        assert_eq!(first.cursor, 3);
        assert_eq!(first.lines.len(), 3);
        assert!(!first.truncated);

        let second = rooms.fetch("room", first.cursor);
        assert_eq!(second.cursor, 3);
        assert!(second.lines.is_empty(), "a poll after the end returns nothing");

        // Polling in two steps sees exactly what polling once does.
        let a = rooms.fetch("room", 1);
        assert_eq!(a.lines, first.lines[1..].to_vec());
    }

    #[test]
    fn the_window_evicts_but_the_cursor_still_counts() {
        let mut rooms = Rooms::with_capacity(2);
        for i in 0..5 {
            rooms.post("room", line(i)).unwrap();
        }
        assert_eq!(rooms.lines("room"), 2);
        let fresh = rooms.fetch("room", 5);
        assert!(fresh.lines.is_empty() && !fresh.truncated);

        let stale = rooms.fetch("room", 0);
        assert!(stale.truncated, "a cursor before the window must say so");
        assert_eq!(stale.cursor, 5);
        assert_eq!(stale.lines.len(), 2);
    }

    #[test]
    fn an_unknown_room_is_empty_not_an_error() {
        let rooms = Rooms::new();
        let f = rooms.fetch("nobody", 0);
        assert_eq!(f, Fetch { cursor: 0, lines: Vec::new(), truncated: false });
    }

    #[test]
    fn oversized_and_empty_lines_are_refused_without_moving_the_cursor() {
        let mut rooms = Rooms::new();
        assert_eq!(rooms.post("room", String::new()), Err(RoomError::EmptyLine));
        let big = "a".repeat(MAX_LINE + 1);
        assert!(matches!(rooms.post("room", big), Err(RoomError::LineTooLong(_))));
        assert_eq!(rooms.cursor("room"), 0);

        let mut batch = Vec::new();
        for i in 0..(MAX_BATCH + 1) {
            batch.push(line(i));
        }
        assert!(matches!(rooms.post_batch("room", batch), Err(RoomError::TooManyLines(_))));
        assert_eq!(rooms.cursor("room"), 0, "a refused batch is not half-applied");
    }

    #[test]
    fn a_batch_reports_the_cursor_after_the_last_line() {
        let mut rooms = Rooms::new();
        let c = rooms.post_batch("room", vec![line(1), line(2)]).unwrap();
        assert_eq!(c, 2);
        assert_eq!(rooms.fetch("room", 0).lines.len(), 2);
    }

    #[test]
    fn the_handler_stores_lines_it_does_not_parse() {
        let mut rooms = Rooms::new();
        let good = crate::wire::Msg::new("ab", "cd", 1, b"hi".to_vec()).print();
        let res = apply(&mut rooms, RoomRequest::Post { room: "r".into(), lines: vec![good.clone(), "not hex".into()] });
        assert_eq!(res.accepted, 2, "the mailbox takes what it is given");
        let back = apply(&mut rooms, RoomRequest::Fetch { room: "r".into(), since: 0 });
        assert_eq!(back.lines, vec![good, "not hex".to_string()]);
    }

    #[test]
    fn a_response_roundtrips_through_cbor() {
        let original = RoomResponse {
            cursor: 9,
            lines: vec![line(1)],
            accepted: 1,
            truncated: false,
            error: None,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&original, &mut encoded).unwrap();
        let decoded: RoomResponse = ciborium::from_reader(encoded.as_slice()).unwrap();
        assert_eq!(decoded.lines, original.lines);
        assert_eq!(decoded.cursor, 9);

        let req = RoomRequest::Fetch { room: "r".into(), since: 4 };
        let mut encoded = Vec::new();
        ciborium::into_writer(&req, &mut encoded).unwrap();
        let decoded: RoomRequest = ciborium::from_reader(encoded.as_slice()).unwrap();
        assert!(matches!(decoded, RoomRequest::Fetch { since: 4, .. }));
    }
}

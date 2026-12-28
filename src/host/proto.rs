//! Frames between a host and its client: `u8 kind, u32 little-endian length, payload`.

use super::RunState;
use super::Colors;
use anyhow::{Result, bail, ensure};

/// The longest payload; a longer output goes out in several frames.
pub const MAX_PAYLOAD: usize = 1024 * 1024;
const HEADER: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMsg {
    /// Shows the item on a terminal of this size. Another attached client is replaced.
    Attach { rows: u16, cols: u16 },
    Input(Vec<u8>),
    Resize { rows: u16, cols: u16 },
    Detach,
    Repaint,
    ExitSeen,
    /// The colors of the attached client's terminal.
    Colors(Colors),
    /// Ends the item, attached or not.
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostMsg {
    /// The whole screen, painted from the start.
    Screen(Vec<u8>),
    Output(Vec<u8>),
    State(RunState),
    /// The item ended; no code after a signal.
    Exit(Option<i32>, String),
    /// Another client attached.
    Replaced,
}

impl ClientMsg {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            ClientMsg::Attach { rows, cols } => frame(out, 1, &size(*rows, *cols)),
            ClientMsg::Input(bytes) => frames(out, 2, 2, bytes),
            ClientMsg::Resize { rows, cols } => frame(out, 3, &size(*rows, *cols)),
            ClientMsg::Detach => frame(out, 4, &[]),
            ClientMsg::Stop => frame(out, 5, &[]),
            ClientMsg::Repaint => frame(out, 6, &[]),
            ClientMsg::ExitSeen => frame(out, 7, &[]),
            ClientMsg::Colors(colors) => frame(out, 8, colors.to_arg().as_bytes()),
        }
    }

    pub fn decode(kind: u8, payload: Vec<u8>) -> Result<Self> {
        Ok(match (kind, payload.as_slice()) {
            (1, &[a, b, c, d]) => ClientMsg::Attach { rows: u16::from_le_bytes([a, b]), cols: u16::from_le_bytes([c, d]) },
            (2, _) => ClientMsg::Input(payload),
            (3, &[a, b, c, d]) => ClientMsg::Resize { rows: u16::from_le_bytes([a, b]), cols: u16::from_le_bytes([c, d]) },
            (4, []) => ClientMsg::Detach,
            (5, []) => ClientMsg::Stop,
            (6, []) => ClientMsg::Repaint,
            (7, []) => ClientMsg::ExitSeen,
            (8, arg) => ClientMsg::Colors(Colors::from_arg(&String::from_utf8_lossy(arg))),
            _ => bail!("not a client message: kind {kind}, {} bytes", payload.len()),
        })
    }
}

impl HostMsg {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            HostMsg::Screen(bytes) => frames(out, 16, 17, bytes),
            HostMsg::Output(bytes) => frames(out, 17, 17, bytes),
            HostMsg::State(state) => {
                let state = RunState::ALL.iter().position(|s| s == state).unwrap_or_default();
                frame(out, 18, &[state as u8]);
            }
            HostMsg::Exit(code, text) => {
                let mut payload = vec![u8::from(code.is_some())];
                if let Some(code) = code {
                    payload.extend_from_slice(&code.to_le_bytes());
                }
                payload.extend_from_slice(text.as_bytes());
                frame(out, 19, &payload);
            }
            HostMsg::Replaced => frame(out, 20, &[]),
        }
    }

    pub fn decode(kind: u8, payload: Vec<u8>) -> Result<Self> {
        Ok(match (kind, payload.as_slice()) {
            (16, _) => HostMsg::Screen(payload),
            (17, _) => HostMsg::Output(payload),
            (18, &[state]) if usize::from(state) < RunState::ALL.len() => HostMsg::State(RunState::ALL[usize::from(state)]),
            (19, [0, text @ ..]) => HostMsg::Exit(None, String::from_utf8_lossy(text).into_owned()),
            (19, &[1, a, b, c, d, ref text @ ..]) => HostMsg::Exit(Some(i32::from_le_bytes([a, b, c, d])),
                String::from_utf8_lossy(text).into_owned()),
            (20, []) => HostMsg::Replaced,
            _ => bail!("not a host message: kind {kind}, {} bytes", payload.len()),
        })
    }
}

fn size(rows: u16, cols: u16) -> [u8; 4] {
    let ([a, b], [c, d]) = (rows.to_le_bytes(), cols.to_le_bytes());
    [a, b, c, d]
}

fn frame(out: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

/// One frame of kind `first`, and what does not fit into it in frames of kind `rest`.
fn frames(out: &mut Vec<u8>, first: u8, rest: u8, bytes: &[u8]) {
    let (head, tail) = bytes.split_at(bytes.len().min(MAX_PAYLOAD));
    frame(out, first, head);
    for chunk in tail.chunks(MAX_PAYLOAD) {
        frame(out, rest, chunk);
    }
}

/// Puts frames together from bytes that arrive in any pieces.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame. After an error the peer is not to be read any more.
    pub fn frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        let Some((&[kind, a, b, c, d], body)) = self.buf.split_first_chunk::<HEADER>() else { return Ok(None) };
        let len = u32::from_le_bytes([a, b, c, d]) as usize;
        ensure!(len <= MAX_PAYLOAD, "a frame of {len} bytes");
        let Some(payload) = body.get(..len).map(<[u8]>::to_vec) else { return Ok(None) };
        self.buf.drain(..HEADER + len);
        Ok(Some((kind, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_any_split() {
        let client = [
            ClientMsg::Colors(crate::host::Colors([Some([1, 2, 3]), None, Some([255, 0, 9])])),
            ClientMsg::Attach { rows: 40, cols: 300 }, ClientMsg::Input(b"ls\n".to_vec()), ClientMsg::Input(Vec::new()),
            ClientMsg::Resize { rows: 1, cols: 2 }, ClientMsg::Detach, ClientMsg::Stop,
        ];
        let host = [
            HostMsg::Screen(b"\x1b[2J".to_vec()), HostMsg::Output(b"hi".to_vec()), HostMsg::State(RunState::NeedsYou),
            HostMsg::State(RunState::Done), HostMsg::Exit(Some(-3), "last line".into()), HostMsg::Exit(None, String::new()), HostMsg::Replaced,
        ];
        let mut bytes = Vec::new();
        client.iter().for_each(|m| m.encode(&mut bytes));
        host.iter().for_each(|m| m.encode(&mut bytes));
        for step in [1, 3, bytes.len()] {
            let mut reader = FrameReader::default();
            let mut frames = Vec::new();
            for chunk in bytes.chunks(step) {
                reader.push(chunk);
                while let Some(f) = reader.frame().unwrap() {
                    frames.push(f);
                }
            }
            let (c, h) = frames.split_at(client.len());
            assert_eq!(c.iter().map(|(k, p)| ClientMsg::decode(*k, p.clone()).unwrap()).collect::<Vec<_>>(), client);
            assert_eq!(h.iter().map(|(k, p)| HostMsg::decode(*k, p.clone()).unwrap()).collect::<Vec<_>>(), host);
        }
    }

    #[test]
    fn a_long_screen_goes_out_in_several_frames() {
        let long: Vec<u8> = (0..MAX_PAYLOAD * 2 + 7).map(|i| i as u8).collect();
        let mut bytes = Vec::new();
        HostMsg::Screen(long.clone()).encode(&mut bytes);
        let mut reader = FrameReader::default();
        reader.push(&bytes);
        let mut got = Vec::new();
        let mut kinds = Vec::new();
        while let Some((kind, payload)) = reader.frame().unwrap() {
            assert!(payload.len() <= MAX_PAYLOAD);
            match HostMsg::decode(kind, payload).unwrap() {
                HostMsg::Screen(b) => { kinds.push("screen"); got.extend(b) }
                HostMsg::Output(b) => { kinds.push("output"); got.extend(b) }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(kinds, ["screen", "output", "output"]);
        assert!(got == long);
    }

    #[test]
    fn broken_frames_are_errors() {
        let mut reader = FrameReader::default();
        reader.push(&[2, 1, 0, 16, 0]); // 1 MiB + 1, refused before the payload comes
        assert!(reader.frame().is_err());
        for (kind, len) in [(0, 0), (1, 3), (3, 5), (4, 1), (5, 1), (6, 1), (17, 0)] {
            assert!(ClientMsg::decode(kind, vec![0; len]).is_err(), "client {kind} {len}");
        }
        for (kind, payload) in [(2, vec![]), (18, vec![]), (18, vec![5]), (19, vec![1]), (20, vec![1])] {
            assert!(HostMsg::decode(kind, payload.clone()).is_err(), "host {kind} {payload:?}");
        }
    }
}

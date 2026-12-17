//! Messages between a watcher and the commands asking it what changed:
//! a big-endian length, then a body in butter's binary encoding. Paths are
//! bytes, since they needn't be UTF-8.

use std::io::{self, Read, Write};

use butter_store::encoding::{DecodeError, Reader, Writer};

use super::Token;

/// The largest message either side accepts.
pub const MAX_MESSAGE: usize = 16 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// What changed since `since`, or since the watcher started.
    Changes {
        since: Option<Token>,
    },
    Status,
    Stop,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Response {
    /// The paths that changed, relative to the root, and the token to ask
    /// with next time.
    Changes {
        token: Token,
        paths: Vec<Vec<u8>>,
    },
    /// The watcher can't say what changed since the token: scan everything,
    /// then ask with this token next time.
    Rescan {
        token: Token,
    },
    Status {
        pid: u32,
        token: Token,
    },
    Stopping,
}

const CHANGES: u8 = 1;
const STATUS: u8 = 2;
const STOP: u8 = 3;
const RESCAN: u8 = 4;

fn token(w: &mut Writer, token: &Token) {
    w.str(&token.watcher);
    w.u64(token.seq);
}

fn read_token(r: &mut Reader) -> Result<Token, DecodeError> {
    Ok(Token {
        watcher: r.str()?.to_owned(),
        seq: r.u64()?,
    })
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Request::Changes { since } => {
                w.u8(CHANGES);
                match since {
                    Some(since) => {
                        w.u8(1);
                        token(&mut w, since);
                    }
                    None => w.u8(0),
                }
            }
            Request::Status => w.u8(STATUS),
            Request::Stop => w.u8(STOP),
        }
        w.into_bytes()
    }

    pub fn decode(data: &[u8]) -> Result<Request, DecodeError> {
        let mut r = Reader::new(data);
        let request = match r.u8()? {
            CHANGES => Request::Changes {
                since: match r.u8()? {
                    0 => None,
                    1 => Some(read_token(&mut r)?),
                    _ => return Err(DecodeError::new("a bad token marker")),
                },
            },
            STATUS => Request::Status,
            STOP => Request::Stop,
            _ => return Err(DecodeError::new("an unknown request")),
        };
        r.finish()?;
        Ok(request)
    }
}

impl Response {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Response::Changes { token: at, paths } => {
                w.u8(CHANGES);
                token(&mut w, at);
                w.length(paths.len());
                for path in paths {
                    w.bytes(path);
                }
            }
            Response::Rescan { token: at } => {
                w.u8(RESCAN);
                token(&mut w, at);
            }
            Response::Status { pid, token: at } => {
                w.u8(STATUS);
                w.u64(u64::from(*pid));
                token(&mut w, at);
            }
            Response::Stopping => w.u8(STOP),
        }
        w.into_bytes()
    }

    pub fn decode(data: &[u8]) -> Result<Response, DecodeError> {
        let mut r = Reader::new(data);
        let response = match r.u8()? {
            CHANGES => {
                let at = read_token(&mut r)?;
                let count = r.count(1)?;
                let mut paths = Vec::with_capacity(count);
                for _ in 0..count {
                    paths.push(r.bytes()?.to_vec());
                }
                Response::Changes { token: at, paths }
            }
            RESCAN => Response::Rescan {
                token: read_token(&mut r)?,
            },
            STATUS => Response::Status {
                pid: u32::try_from(r.u64()?).map_err(|_| DecodeError::new("a bad process ID"))?,
                token: read_token(&mut r)?,
            },
            STOP => Response::Stopping,
            _ => return Err(DecodeError::new("an unknown response")),
        };
        r.finish()?;
        Ok(response)
    }
}

pub fn send(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let len = u32::try_from(message.len())
        .ok()
        .filter(|len| *len as usize <= MAX_MESSAGE)
        .ok_or_else(|| io::Error::other("a watcher message is too large"))?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(message)?;
    stream.flush()
}

pub fn receive(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(io::Error::other("a watcher message is too large"));
    }
    let mut message = vec![0; len];
    stream.read_exact(&mut message)?;
    Ok(message)
}

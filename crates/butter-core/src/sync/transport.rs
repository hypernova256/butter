//! How requests reach a host. Core speaks the protocol through this trait;
//! the CLI provides HTTPS, and tests provide a scripted stand-in.

use std::io::{self, Read};

/// A request to a host.
pub struct Request {
    pub method: &'static str,
    pub url: String,
    /// Header names and values, such as `("Content-Type", "application/json")`.
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

/// A request body.
pub enum Body {
    Empty,
    Bytes(Vec<u8>),
    /// Streamed, such as a push pack in a temporary file.
    Reader(Box<dyn Read + Send>),
}

/// A host's response.
pub struct Response {
    pub status: u16,
    /// The `Content-Type` header, without parameters, or empty.
    pub content_type: String,
    /// Whether the response had a `Content-Encoding` header, which the
    /// protocol forbids.
    pub encoded: bool,
    pub body: Box<dyn Read + Send>,
}

pub trait Transport {
    /// Sends `request` and returns the response, whatever its status.
    /// Redirects are never followed: they come back as responses.
    fn send(&self, request: Request) -> io::Result<Response>;
}

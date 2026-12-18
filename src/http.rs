//! Just enough HTTP/1.1 for the agent's calls (§6): one request per connection, a body only
//! with `Content-Length`, and limits on every size.

use std::io::{Read, Write};
use std::net::TcpStream;

/// The most bytes of request line and headers, the blank line that ends them included.
pub const MAX_HEAD: usize = 16 << 10;
/// The largest request body accepted.
pub const MAX_BODY: usize = 64 << 10;
/// The most headers a request may have.
pub const MAX_HEADERS: usize = 64;

/// A request this module can't read, or a header that appears twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadRequest;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Bytes(Vec<u8>),
    /// No `Content-Length` header.
    NoLength,
    /// `Content-Length` over `MAX_BODY`.
    TooLarge,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Header names in lowercase, values as sent.
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Body,
}

impl Request {
    /// The value of the only header called `name` (lowercase). `Err` when it appears more than
    /// once.
    pub fn header(&self, name: &str) -> Result<Option<&[u8]>, BadRequest> {
        let mut found = self.headers.iter().filter(|(n, _)| n == name);
        match (found.next(), found.next()) {
            (None, _) => Ok(None),
            (Some((_, v)), None) => Ok(Some(v)),
            _ => Err(BadRequest),
        }
    }

    pub fn header_str(&self, name: &str) -> Result<Option<&str>, BadRequest> {
        match self.header(name)? {
            None => Ok(None),
            Some(v) => std::str::from_utf8(v).map(Some).map_err(|_| BadRequest),
        }
    }
}

/// Reads one request. `Err` for anything that isn't a request this module can read: the
/// caller answers 400 and closes.
pub fn read_request(stream: &mut impl Read) -> Result<Request, BadRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_len = loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(n)) => break n,
            Ok(httparse::Status::Partial) => {}
            Err(_) => return Err(BadRequest),
        }
        if buf.len() >= MAX_HEAD {
            return Err(BadRequest);
        }
        let n = stream.read(&mut chunk).map_err(|_| BadRequest)?;
        if n == 0 {
            return Err(BadRequest);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    // However the bytes arrived: the last read can carry the head past the limit.
    if head_len > MAX_HEAD {
        return Err(BadRequest);
    }
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(&buf).map_err(|_| BadRequest)?;
    let method = req.method.ok_or(BadRequest)?.to_owned();
    let path = req.path.ok_or(BadRequest)?.to_owned();
    let headers: Vec<(String, Vec<u8>)> = req
        .headers
        .iter()
        .map(|h| (h.name.to_ascii_lowercase(), h.value.to_vec()))
        .collect();
    let mut request = Request {
        method,
        path,
        headers,
        body: Body::NoLength,
    };
    if request.header("transfer-encoding")?.is_some() {
        return Err(BadRequest);
    }
    let Some(length) = request.header_str("content-length")? else {
        return Ok(request);
    };
    if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) || length.len() > 9 {
        return Err(BadRequest);
    }
    let length: usize = length.parse().map_err(|_| BadRequest)?;
    if length > MAX_BODY {
        request.body = Body::TooLarge;
        return Ok(request);
    }
    // Bytes past `Content-Length` are ignored: one request per connection.
    let mut body = buf[head_len..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).map_err(|_| BadRequest)?;
        if n == 0 {
            return Err(BadRequest);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    request.body = Body::Bytes(body);
    Ok(request)
}

/// A response: status, extra headers and an optional JSON body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<Vec<u8>>,
}

impl Response {
    pub fn empty(status: u16) -> Self {
        Response {
            status,
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn json(status: u16, body: String) -> Self {
        Response {
            status,
            headers: Vec::new(),
            body: Some(body.into_bytes()),
        }
    }

    pub fn with_header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    pub fn write_to(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        let body = self.body.as_deref().unwrap_or_default();
        if self.body.is_some() {
            out.push_str("Content-Type: application/json\r\n");
        }
        out.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));
        stream.write_all(out.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        503 => "Service Unavailable",
        _ => "",
    }
}

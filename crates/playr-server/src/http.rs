//! The web page's HTTP server, on std sockets, with request heads parsed by
//! `httparse`.
//!
//! Every request needs the token, from the cookie that `GET /?token=` sets,
//! unless the server is open. Open or not, the `Host` header must name this
//! machine, not a domain an attacker could point at it, and a POST's `Origin`
//! must match it. A POST also needs the [`POST_HEADER`], which a form cannot
//! send and another site's script cannot without a CORS preflight that this
//! server never grants: a browser may leave `Origin` out. Every response
//! closes its
//! connection, so no request waits behind another.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use playr_app::action::Action;
use serde_json::{json, Value};

use crate::owner::{Query, Refused, Reply, Request};
use crate::state::Latest;
use crate::{token, web};

/// The page, with its script and styles inline.
const PAGE: &str = include_str!("page.html");

const COOKIE: &str = "playr_token";

/// The header every POST carries, with any value; the page sends it.
pub const POST_HEADER: &str = "x-playr";

/// The largest request head and body read; more is refused.
const HEAD_LIMIT: usize = 8 * 1024;
const BODY_LIMIT: usize = 4 * 1024;

/// Connections open at once, most of them event streams.
const CONNECTIONS: usize = 32;

/// Connections open at once from one address, so one host on the network
/// cannot hold every one. A browser opens six to a host. Loopback is exempt:
/// a reverse proxy on this machine carries every client's requests.
const PER_PEER: usize = 8;

/// Event streams open at once. The rest of [`CONNECTIONS`] is kept for
/// requests, so pages left open cannot lock out the commands.
const EVENT_STREAMS: usize = 24;

/// How long a client may take to send a whole request, or to take a write.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Least time between two states sent to one page.
const EVENT_INTERVAL: Duration = Duration::from_millis(66);

/// How long a request waits for the owner to answer.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Longest silence on an event stream; a comment is sent after it, so a
/// client that has gone is found and its connection closed.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// What the server checks requests against.
pub struct Config {
    /// The token every request needs, or `None` to need none, on a network
    /// whose every device is trusted.
    pub token: Option<String>,
    /// Host names accepted besides IP addresses, `localhost` and `.local`
    /// names, compared without case.
    pub hosts: Vec<String>,
    /// Whether the library had a recorded root when the server started. The
    /// page may re-scan those roots but cannot name a directory, and nothing
    /// can add one while the server holds the instance lock, so this is read
    /// once.
    pub rescan: bool,
    /// [`TIMEOUT`], shorter in tests.
    pub timeout: Duration,
    /// [`ANSWER_WITHIN`], shorter in tests.
    pub answer_within: Duration,
}

/// What every connection's thread shares.
struct Context {
    config: Config,
    requests: SyncSender<Request>,
    latest: Arc<Latest>,
    open: AtomicUsize,
    streams: AtomicUsize,
    /// Connections open from each address but loopback.
    peers: Peers,
}

/// Connections open from each address but loopback.
#[derive(Default)]
struct Peers(Mutex<HashMap<IpAddr, usize>>);

impl Peers {
    /// Counts a connection from `peer`, or refuses it at [`PER_PEER`].
    fn admit(&self, peer: Option<IpAddr>) -> bool {
        let Some(peer) = peer.filter(|p| !p.is_loopback()) else {
            return true;
        };
        let mut peers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let open = peers.entry(peer).or_default();
        if *open == PER_PEER {
            return false;
        }
        *open += 1;
        true
    }

    /// Uncounts a connection [`Peers::admit`] counted.
    fn leave(&self, peer: Option<IpAddr>) {
        let Some(peer) = peer.filter(|p| !p.is_loopback()) else {
            return;
        };
        let mut peers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(open) = peers.get_mut(&peer) {
            *open -= 1;
            if *open == 0 {
                peers.remove(&peer);
            }
        }
    }
}

/// Serves `listener` until accepting fails, a thread per connection.
pub fn serve(
    listener: TcpListener,
    config: Config,
    requests: SyncSender<Request>,
    latest: Arc<Latest>,
) -> io::Result<()> {
    let context = Arc::new(Context {
        config,
        requests,
        latest,
        open: AtomicUsize::new(0),
        streams: AtomicUsize::new(0),
        peers: Peers::default(),
    });
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            // As when out of file descriptors: retrying at once would spin.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let peer = stream.peer_addr().ok().map(|a| a.ip());
        if !context.peers.admit(peer) {
            let _ = respond(&mut stream, 503, "text/plain", &[], b"too many connections");
            continue;
        }
        if context.open.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS {
            context.open.fetch_sub(1, Ordering::SeqCst);
            context.peers.leave(peer);
            let _ = respond(&mut stream, 503, "text/plain", &[], b"too many connections");
            continue;
        }
        let context = context.clone();
        std::thread::spawn(move || {
            let _ = handle(&mut stream, &context);
            context.open.fetch_sub(1, Ordering::SeqCst);
            context.peers.leave(peer);
        });
    }
    Ok(())
}

/// A request as read: method, path, query, headers with lowercase names, body.
struct Incoming {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Incoming {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The value of `name` in the `Cookie` header.
    fn cookie(&self, name: &str) -> Option<&str> {
        self.header("cookie")?
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v)
    }

    /// The value of `name` in the query string, undecoded: tokens are hex.
    fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v)
    }
}

/// Why a request could not be read, as the status to answer with.
enum Unreadable {
    Status(u16, &'static str),
    Io,
}

impl From<io::Error> for Unreadable {
    fn from(_: io::Error) -> Self {
        Unreadable::Io
    }
}

fn handle(stream: &mut TcpStream, context: &Context) -> io::Result<()> {
    stream.set_write_timeout(Some(context.config.timeout))?;
    let request = match read(stream, Instant::now() + context.config.timeout) {
        Ok(request) => request,
        Err(Unreadable::Status(status, why)) => {
            respond(stream, status, "text/plain", &[], why.as_bytes())?;
            return linger(stream);
        }
        Err(Unreadable::Io) => return Ok(()),
    };
    let text = |stream: &mut TcpStream, status, body: &str| {
        respond(stream, status, "text/plain", &[], body.as_bytes())
    };

    let Some(host) = request
        .header("host")
        .filter(|h| host_allowed(h, &context.config.hosts))
    else {
        return text(stream, 403, "unknown host; see --host");
    };
    let config = &context.config;
    if let Some(token) = &config.token {
        if request.method == "GET" && request.path == "/" {
            if let Some(given) = request.query_value("token") {
                if !token::matches(token, given) {
                    return text(stream, 401, "wrong token");
                }
                // The cookie carries the token from here, and the address bar drops it.
                let cookie = format!(
                    "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000"
                );
                return respond(
                    stream,
                    303,
                    "text/plain",
                    &[("Location", "/"), ("Set-Cookie", &cookie)],
                    b"",
                );
            }
        }
        if !request
            .cookie(COOKIE)
            .is_some_and(|given| token::matches(token, given))
        {
            return text(
                stream,
                401,
                "open the address playr-server printed at startup, with its token",
            );
        }
    }
    // Behind a proxy serving TLS, the page's origin is https.
    let same_site = |origin: &str| {
        origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            == Some(host)
    };
    if request.method == "POST"
        && (request.header("origin").is_some_and(|o| !same_site(o))
            || request.header(POST_HEADER).is_none())
    {
        return text(stream, 403, "request from another site");
    }

    let Ok(body) = std::str::from_utf8(&request.body) else {
        return text(stream, 400, "not UTF-8");
    };
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => respond(
            stream,
            200,
            "text/html; charset=utf-8",
            &[("Content-Security-Policy", PAGE_POLICY)],
            PAGE.as_bytes(),
        ),
        ("GET", "/events") => {
            if context.streams.fetch_add(1, Ordering::SeqCst) >= EVENT_STREAMS {
                context.streams.fetch_sub(1, Ordering::SeqCst);
                return text(stream, 503, "too many pages open");
            }
            let streamed = events(stream, &context.latest);
            context.streams.fetch_sub(1, Ordering::SeqCst);
            streamed
        }
        ("GET", "/config") => json(
            stream,
            &json!({ "rescan": config.rescan, "version": playr_app::VERSION }),
        ),
        ("POST", "/command") => {
            let line = body.trim().to_string();
            refusable(stream, context, |reply| Request::Command { line, reply })
        }
        ("POST", "/key") => {
            let name = body.trim().to_string();
            refusable(stream, context, |reply| Request::Key { name, reply })
        }
        ("POST", "/row") => {
            let parsed = serde_json::from_str::<Value>(body).ok().and_then(|v| {
                Some((
                    web::view_named(v["view"].as_str()?)?,
                    usize::try_from(v["row"].as_u64()?).ok()?,
                    v["key"].as_str()?.to_string(),
                    match &v["command"] {
                        Value::Null => None,
                        command => Some(command.as_str()?.to_string()),
                    },
                ))
            });
            let Some((view, row, key, command)) = parsed else {
                return text(
                    stream,
                    400,
                    r#"send {"view": name, "row": number, "key": text, "command": text or null}"#,
                );
            };
            refusable(stream, context, |reply| Request::Row {
                view,
                row,
                key,
                command,
                reply,
            })
        }
        ("POST", "/search") => {
            let parsed = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| Some((v["query"].as_str()?.to_string(), v["done"].as_bool()?)));
            let Some((query, done)) = parsed else {
                return text(
                    stream,
                    400,
                    r#"send {"query": text, "done": true or false}"#,
                );
            };
            perform(stream, context, Request::Search { query, done })
        }
        ("POST", "/answer") => match body.trim() {
            "yes" => perform(stream, context, Request::Answer(true)),
            "no" => perform(stream, context, Request::Answer(false)),
            _ => text(stream, 400, "send yes or no"),
        },
        ("POST", "/draft") => {
            use playr_app::model::DraftAnswer;
            let answer = match body.trim() {
                "overwrite" => Some(DraftAnswer::Overwrite),
                "append" => Some(DraftAnswer::Append),
                "save" => Some(DraftAnswer::Save),
                "cancel" => None,
                _ => return text(stream, 400, "send overwrite, append, save or cancel"),
            };
            perform(stream, context, Request::Draft(answer))
        }
        ("POST", "/name") => perform(stream, context, Request::Name(body.trim().to_string())),
        ("POST", "/close") => perform(stream, context, Request::Close),
        ("POST", "/rescan") if config.rescan => {
            perform(stream, context, Request::Perform(Action::Rescan))
        }
        ("POST", "/rescan") => text(stream, 404, "the library has no directory to re-scan"),
        ("GET", "/rows") => {
            let number = |name| {
                request
                    .query_value(name)
                    .and_then(|v| v.parse::<usize>().ok())
            };
            let view = request.query_value("view").and_then(web::view_named);
            let (Some(view), Some(start), Some(count)) = (view, number("start"), number("count"))
            else {
                return text(stream, 400, "send view, start and count");
            };
            query(stream, context, Query::Rows { view, start, count })
        }
        ("GET", "/keys") => query(stream, context, Query::Keys),
        ("GET", "/help") => match request.query_value("list") {
            Some("keys") => query(stream, context, Query::Help { commands: false }),
            Some("commands") => query(stream, context, Query::Help { commands: true }),
            _ => text(stream, 400, "send list=keys or list=commands"),
        },
        ("POST", "/complete") => query(stream, context, Query::Completions(body.to_string())),
        (
            _,
            "/" | "/events" | "/config" | "/command" | "/key" | "/row" | "/search" | "/answer"
            | "/draft" | "/name" | "/close" | "/rescan" | "/rows" | "/keys" | "/help" | "/complete",
        ) => text(stream, 405, "method not allowed"),
        _ => text(stream, 404, "not found"),
    }
}

/// Sends `request` to the owner, and answers 204 once it is queued.
fn perform(stream: &mut TcpStream, context: &Context, request: Request) -> io::Result<()> {
    match context.requests.try_send(request) {
        Ok(()) => respond(stream, 204, "text/plain", &[], b""),
        Err(TrySendError::Full(_)) => respond(stream, 503, "text/plain", &[], b"playr is busy"),
        Err(TrySendError::Disconnected(_)) => {
            respond(stream, 503, "text/plain", &[], b"playr is stopping")
        }
    }
}

/// Sends the request `make` builds around a reply, and waits for the owner's
/// answer. `None` means the request was not done, and never will be.
fn ask<T>(context: &Context, make: impl FnOnce(Reply<T>) -> Request) -> Option<T> {
    let (reply, answer) = Reply::new();
    context.requests.try_send(make(reply)).ok()?;
    answer.wait(context.config.answer_within)
}

/// Answers 204 once the owner has done the request, or its refusal.
fn refusable(
    stream: &mut TcpStream,
    context: &Context,
    make: impl FnOnce(Reply<Result<(), Refused>>) -> Request,
) -> io::Result<()> {
    match ask(context, make) {
        Some(Ok(())) => respond(stream, 204, "text/plain", &[], b""),
        Some(Err((status, why))) => respond(stream, status, "text/plain", &[], why.as_bytes()),
        None => respond(stream, 503, "text/plain", &[], b"playr did not answer"),
    }
}

/// Answers with what the owner reads.
fn query(stream: &mut TcpStream, context: &Context, query: Query) -> io::Result<()> {
    match ask(context, |reply| Request::Read { query, reply }) {
        Some(body) => json(stream, &body),
        None => respond(stream, 503, "text/plain", &[], b"playr did not answer"),
    }
}

fn json(stream: &mut TcpStream, body: &Value) -> io::Result<()> {
    respond(
        stream,
        200,
        "application/json",
        &[],
        body.to_string().as_bytes(),
    )
}

/// Inline script and styles only, fetches to this server, and no framing.
///
/// `'unsafe-inline'` is acceptable here: the page is one bundled file,
/// `PAGE`, compiled into the binary, with no third-party origin and no route
/// that serves files or echoes request input into HTML. Inline script would
/// only run an attacker's code if they could already change `PAGE`, and
/// `default-src 'none'` with `connect-src 'self'` keeps anything injected from
/// loading or sending elsewhere. Moving the script to a hashed or nonced
/// `<script>` would tighten this further, at the cost of a build step.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; \
    style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'";

/// Whether `host`, a `Host` header, names this machine: an IP address,
/// `localhost`, a `.local` name, or one of `extra`. A domain an attacker owns
/// can resolve to this machine, but its name is not on the list.
pub fn host_allowed(host: &str, extra: &[String]) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        },
    };
    let name = name.to_ascii_lowercase();
    name.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || (name.ends_with(".local") && name.len() > ".local".len())
        || extra.iter().any(|h| h.eq_ignore_ascii_case(&name))
}

/// Reads into `buf` what arrives before `deadline`, at least a byte.
fn read_by(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize, Unreadable> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Unreadable::Io);
    }
    stream.set_read_timeout(Some(left))?;
    match stream.read(buf)? {
        0 => Err(Unreadable::Io),
        n => Ok(n),
    }
}

/// Reads one request, head and body, by `deadline`: a client sending a byte
/// at a time holds a connection no longer than one sending all at once.
fn read(stream: &mut TcpStream, deadline: Instant) -> Result<Incoming, Unreadable> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let (head_len, mut request) = loop {
        let n = read_by(stream, &mut chunk, deadline)?;
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut parsed = httparse::Request::new(&mut headers);
        match parsed.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => break (len, incoming(&parsed)),
            Ok(httparse::Status::Partial) if buf.len() < HEAD_LIMIT => continue,
            Ok(httparse::Status::Partial) => {
                return Err(Unreadable::Status(431, "request head too large"))
            }
            Err(_) => return Err(Unreadable::Status(400, "malformed request")),
        }
    };
    if request.header("transfer-encoding").is_some() {
        return Err(Unreadable::Status(411, "send a Content-Length"));
    }
    let length = match request.header("content-length") {
        None if request.method == "POST" => {
            return Err(Unreadable::Status(411, "send a Content-Length"))
        }
        None => 0,
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| Unreadable::Status(400, "bad Content-Length"))?,
    };
    if length > BODY_LIMIT {
        return Err(Unreadable::Status(413, "body too large"));
    }
    let mut body = buf.split_off(head_len.min(buf.len()));
    body.truncate(length);
    let mut filled = body.len();
    body.resize(length, 0);
    while filled < length {
        filled += read_by(stream, &mut body[filled..], deadline)?;
    }
    request.body = body;
    Ok(request)
}

fn incoming(parsed: &httparse::Request) -> Incoming {
    let target = parsed.path.unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Incoming {
        method: parsed.method.unwrap_or_default().to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers: parsed
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_ascii_lowercase(),
                    String::from_utf8_lossy(h.value).into_owned(),
                )
            })
            .collect(),
        body: Vec::new(),
    }
}

/// Closes after a request left unread. Closing with bytes still to read
/// resets the connection, and the client can lose the response sent before it.
fn linger(stream: &mut TcpStream) -> io::Result<()> {
    stream.shutdown(std::net::Shutdown::Write)?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut sink = [0u8; 4096];
    let mut left: usize = 64 * 1024;
    while left > 0 {
        match read_by(stream, &mut sink, deadline) {
            Ok(n) => left = left.saturating_sub(n),
            Err(_) => break,
        }
    }
    Ok(())
}

/// Sends each new state as a server-sent event until the client goes.
fn events(stream: &mut TcpStream, latest: &Latest) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\n\
          Content-Type: text/event-stream\r\n\
          Cache-Control: no-store\r\n\
          X-Accel-Buffering: no\r\n\
          Connection: close\r\n\r\n",
    )?;
    let mut seen = 0;
    loop {
        let sent = Instant::now();
        match latest.newer_than(seen, KEEPALIVE) {
            Some((number, text)) => {
                seen = number;
                write!(stream, "data: {text}\n\n")?;
            }
            None => stream.write_all(b": keepalive\n\n")?,
        }
        stream.flush()?;
        std::thread::sleep(EVENT_INTERVAL.saturating_sub(sent.elapsed()));
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_holds_at_most_its_share_and_loopback_any() {
        let peers = Peers::default();
        let lan = Some(IpAddr::from([192, 168, 1, 20]));
        for _ in 0..PER_PEER {
            assert!(peers.admit(lan));
        }
        assert!(!peers.admit(lan), "past the share");
        assert!(peers.admit(Some(IpAddr::from([192, 168, 1, 21]))));
        peers.leave(lan);
        assert!(peers.admit(lan), "a closed connection's place is free");
        for _ in 0..CONNECTIONS {
            assert!(peers.admit(Some(IpAddr::from([127, 0, 0, 1]))));
        }
    }
}

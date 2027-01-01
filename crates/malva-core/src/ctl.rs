//! `malva-ctl/1`: how apps, `malvactl` and the services talk to a service.
//!
//! A Unix stream socket (`<runtime>/malva/<service>.sock`, mode 0600, same user only). The client writes one request line,
//! the server answers with zero or more `row` lines and one final status line:
//!
//! ```text
//! request  :  <verb>[\t<arg>]*\n                 fields escaped as in `escape` (\t \n \r \\)
//! reply    :  row[\t<field>]*\n ...  then  ok\n   or   err\t<message>\n
//! stream   :  ok\n  then  event[\t<field>]*\n  lines until either side closes   (verbs like `watch`)
//! ```
//!
//! Every service answers `ping` and `version`; the rest of the verbs are the service's own (see `docs/PROTOCOLS.md`).
//! A connection can carry any number of requests one after the other; a client that says nothing for 30 s is dropped.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::escape;
use crate::fsutil;
use crate::paths::Dirs;
use crate::signals::Waker;

pub const PROTOCOL: &str = "malva-ctl/1";
/// The longest request line; a longer one is refused and the connection closed.
pub const MAX_LINE: usize = 64 * 1024;
pub const MAX_CONNECTIONS: usize = 64;
const IDLE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub verb: String,
    pub args: Vec<String>,
}

impl Request {
    pub fn new(verb: &str, args: &[&str]) -> Request {
        Request { verb: verb.to_ascii_lowercase(), args: args.iter().map(|a| a.to_string()).collect() }
    }

    pub fn parse(line: &str) -> Result<Request, String> {
        let mut f = escape::split(line);
        let verb = f.remove(0).trim().to_ascii_lowercase();
        if verb.is_empty() {
            return Err("empty request".into());
        }
        Ok(Request { verb, args: f })
    }

    pub fn to_line(&self) -> String {
        let mut f = vec![self.verb.as_str()];
        f.extend(self.args.iter().map(String::as_str));
        escape::join(&f)
    }

    pub fn arg(&self, i: usize) -> Option<&str> {
        self.args.get(i).map(String::as_str)
    }

    /// Argument `i`, or the error text "`<verb>` needs <what>".
    pub fn need(&self, i: usize, what: &str) -> Result<&str, String> {
        self.arg(i).ok_or_else(|| format!("{} needs {what}", self.verb))
    }
}

/// The rows of a reply.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub rows: Vec<Vec<String>>,
}

impl Reply {
    pub fn row<S: AsRef<str>>(&mut self, fields: &[S]) {
        self.rows.push(fields.iter().map(|f| f.as_ref().to_string()).collect());
    }

    /// A one-field row.
    pub fn one(&mut self, value: impl Into<String>) {
        self.rows.push(vec![value.into()]);
    }
}

pub trait Handler: Send + Sync + 'static {
    /// Answers `req` by adding rows to `reply`; `Err` becomes an `err` status (rows added so far are still sent).
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String>;

    /// For streaming verbs: `Some(Ok(rx))` turns the connection into an event stream fed by `rx` (the stream ends when the
    /// sender is dropped); `Some(Err(msg))` refuses; `None` means `req` is an ordinary request for [`Handler::handle`].
    fn watch(&self, req: &Request) -> Option<Result<Receiver<Vec<String>>, String>> {
        let _ = req;
        None
    }
}

/// The error text for a verb the service does not have.
pub fn unknown(req: &Request) -> String {
    format!("unknown command `{}`", req.verb)
}

#[derive(Clone, Debug)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

pub struct Server {
    path: PathBuf,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Waits for the accept loop to end (it ends when the waker says shutdown) and removes the socket file.
    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Creates the socket, replacing a stale file a crashed run left behind. An error when another instance answers on it.
fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fsutil::private_dir(dir)?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("another instance is already listening on {}", path.display())));
        }
        std::fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The user id on the other end of `stream`.
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for the size getsockopt is told, and the descriptor is open.
    let r = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len)
    };
    (r == 0).then_some(cred.uid)
}

fn peer_closed(fd: i32) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
    // SAFETY: one valid pollfd, zero timeout.
    let r = unsafe { libc::poll(&mut p, 1, 0) };
    r > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// Starts serving on `path`; the accept loop and every connection run on their own threads.
pub fn serve(path: &Path, info: ServerInfo, handler: Arc<dyn Handler>, waker: Arc<Waker>) -> io::Result<Server> {
    let listener = bind(path)?;
    listener.set_nonblocking(true)?;
    let sock_path = path.to_path_buf();
    let info = Arc::new(info);
    let active = Arc::new(AtomicUsize::new(0));
    let my_uid = crate::paths::uid();
    let thread = thread::Builder::new().name(format!("{}-accept", info.name)).spawn({
        let sock_path = sock_path.clone();
        move || {
            let fd = listener.as_raw_fd();
            while !waker.is_shutdown() {
                let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd; 200 ms so shutdown is noticed.
                unsafe { libc::poll(&mut p, 1, 200) };
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            if peer_uid(&stream).is_some_and(|u| u != my_uid) {
                                continue; // somebody else's connection: dropped without a word
                            }
                            if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                                active.fetch_sub(1, Ordering::SeqCst);
                                let mut s = stream;
                                let _ = s.write_all(b"err\tbusy: too many connections\n");
                                continue;
                            }
                            let guard = ConnGuard(active.clone());
                            let (info, handler, waker) = (info.clone(), handler.clone(), waker.clone());
                            let spawned = thread::Builder::new().name(format!("{}-conn", info.name)).spawn(move || {
                                let _guard = guard;
                                let _ = serve_conn(stream, &info, handler.as_ref(), &waker);
                            });
                            if spawned.is_err() {
                                crate::log_warn!("could not start a connection thread");
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            crate::log_warn!("accept failed: {e}");
                            thread::sleep(Duration::from_millis(100));
                            break;
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&sock_path);
        }
    })?;
    Ok(Server { path: sock_path, thread: Some(thread) })
}

/// One request line, without its newline. `None` at the end of the stream.
fn read_line<R: BufRead>(r: &mut R) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = r.by_ref().take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "request too long"));
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn write_row(out: &mut impl Write, tag: &str, fields: &[String]) -> io::Result<()> {
    if fields.is_empty() {
        writeln!(out, "{tag}")
    } else {
        writeln!(out, "{tag}\t{}", escape::join(fields))
    }
}

fn write_err(out: &mut impl Write, msg: &str) -> io::Result<()> {
    writeln!(out, "err\t{}", escape::escape(msg))
}

fn serve_conn(stream: UnixStream, info: &ServerInfo, handler: &dyn Handler, waker: &Waker) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let fd = stream.as_raw_fd();
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = io::BufWriter::new(stream);
    loop {
        let line = match read_line(&mut reader) {
            Ok(Some(l)) => l,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                write_err(&mut out, "request too long")?;
                return out.flush();
            }
            Err(_) => return Ok(()), // idle too long, or the peer vanished
        };
        let req = match Request::parse(&line) {
            Ok(r) => r,
            Err(e) => {
                write_err(&mut out, &e)?;
                out.flush()?;
                continue;
            }
        };
        match req.verb.as_str() {
            "ping" => writeln!(out, "ok")?,
            "version" => {
                write_row(&mut out, "row", &[PROTOCOL.into(), info.name.clone(), info.version.clone()])?;
                writeln!(out, "ok")?;
            }
            _ => {
                let watch = catch_unwind(AssertUnwindSafe(|| handler.watch(&req))).unwrap_or_else(|_| Some(Err("internal error".into())));
                if let Some(w) = watch {
                    match w {
                        Err(e) => write_err(&mut out, &e)?,
                        Ok(rx) => {
                            writeln!(out, "ok")?;
                            out.flush()?;
                            return stream_events(&mut out, &rx, waker, fd);
                        }
                    }
                } else {
                    let mut reply = Reply::default();
                    let result = catch_unwind(AssertUnwindSafe(|| handler.handle(&req, &mut reply))).unwrap_or_else(|_| {
                        crate::log_error!("`{}` panicked; the request was answered with an error", req.verb);
                        Err("internal error".into())
                    });
                    for row in &reply.rows {
                        write_row(&mut out, "row", row)?;
                    }
                    match result {
                        Ok(()) => writeln!(out, "ok")?,
                        Err(e) => write_err(&mut out, &e)?,
                    }
                }
            }
        }
        out.flush()?;
    }
}

fn stream_events(out: &mut impl Write, rx: &Receiver<Vec<String>>, waker: &Waker, fd: i32) -> io::Result<()> {
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(fields) => {
                write_row(out, "event", &fields)?;
                out.flush()?;
            }
            Err(RecvTimeoutError::Timeout) => {
                if waker.is_shutdown() || peer_closed(fd) {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[derive(Debug)]
pub enum CtlError {
    /// The socket could not be reached or broke.
    Io(io::Error),
    /// The service answered `err`.
    Remote(String),
    /// The service said something that is not `malva-ctl/1`.
    Protocol(String),
}

impl CtlError {
    /// True when nothing is listening: the service is not running.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, CtlError::Io(e) if matches!(e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
    }
}

impl std::fmt::Display for CtlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CtlError::Io(e) if self.is_unreachable() => write!(f, "not running ({e})"),
            CtlError::Io(e) => write!(f, "{e}"),
            CtlError::Remote(m) => write!(f, "{m}"),
            CtlError::Protocol(m) => write!(f, "unexpected reply: {m}"),
        }
    }
}

impl std::error::Error for CtlError {}

impl From<io::Error> for CtlError {
    fn from(e: io::Error) -> Self {
        CtlError::Io(e)
    }
}

pub type Rows = Vec<Vec<String>>;

#[derive(Clone, Debug)]
pub struct Client {
    path: PathBuf,
    timeout: Duration,
}

fn parse_row(line: &str, tag: &str) -> Option<Vec<String>> {
    let rest = line.strip_prefix(tag)?;
    if rest.is_empty() {
        return Some(Vec::new());
    }
    rest.strip_prefix('\t').map(escape::split)
}

impl Client {
    pub fn new(path: impl Into<PathBuf>) -> Client {
        Client { path: path.into(), timeout: Duration::from_secs(5) }
    }

    /// The client for the service called `service` under `dirs`.
    pub fn at(dirs: &Dirs, service: &str) -> Client {
        Client::new(dirs.socket(service))
    }

    pub fn with_timeout(mut self, t: Duration) -> Client {
        self.timeout = t;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn connect(&self) -> Result<UnixStream, CtlError> {
        let s = UnixStream::connect(&self.path)?;
        s.set_read_timeout(Some(self.timeout))?;
        s.set_write_timeout(Some(self.timeout))?;
        Ok(s)
    }

    /// Sends one request and collects the rows of the reply.
    pub fn call(&self, verb: &str, args: &[&str]) -> Result<Rows, CtlError> {
        let mut s = self.connect()?;
        writeln!(s, "{}", Request::new(verb, args).to_line())?;
        let mut r = BufReader::new(s);
        let mut rows = Vec::new();
        loop {
            let Some(line) = read_line(&mut r)? else {
                return Err(CtlError::Protocol("the connection closed before the reply ended".into()));
            };
            if line == "ok" {
                return Ok(rows);
            }
            if let Some(m) = line.strip_prefix("err\t") {
                return Err(CtlError::Remote(escape::unescape(m)));
            }
            if line == "err" {
                return Err(CtlError::Remote(String::new()));
            }
            match parse_row(&line, "row") {
                Some(f) => rows.push(f),
                None => return Err(CtlError::Protocol(line)),
            }
        }
    }

    /// Like [`Client::call`] for a verb that answers one value: the first field of the first row.
    pub fn call_one(&self, verb: &str, args: &[&str]) -> Result<String, CtlError> {
        let rows = self.call(verb, args)?;
        rows.into_iter().next().and_then(|r| r.into_iter().next()).ok_or_else(|| CtlError::Protocol("the reply had no value".into()))
    }

    pub fn ping(&self) -> Result<(), CtlError> {
        self.call("ping", &[]).map(|_| ())
    }

    /// (protocol, service name, service version).
    pub fn version(&self) -> Result<(String, String, String), CtlError> {
        let rows = self.call("version", &[])?;
        match rows.into_iter().next().as_deref() {
            Some([p, n, v]) => Ok((p.clone(), n.clone(), v.clone())),
            _ => Err(CtlError::Protocol("bad version reply".into())),
        }
    }

    /// Opens an event stream (`watch`-style verbs).
    pub fn watch(&self, verb: &str, args: &[&str]) -> Result<Watch, CtlError> {
        let mut s = self.connect()?;
        writeln!(s, "{}", Request::new(verb, args).to_line())?;
        let mut r = BufReader::new(s);
        match read_line(&mut r)? {
            Some(l) if l == "ok" => Ok(Watch { reader: r }),
            Some(l) => match l.strip_prefix("err\t") {
                Some(m) => Err(CtlError::Remote(escape::unescape(m))),
                None => Err(CtlError::Protocol(l)),
            },
            None => Err(CtlError::Protocol("the connection closed".into())),
        }
    }
}

/// An open event stream. Dropping it closes the connection.
pub struct Watch {
    reader: BufReader<UnixStream>,
}

impl Watch {
    /// Waits for the next event. `Ok(None)` when the service closed the stream; an error of kind `TimedOut` or
    /// `WouldBlock` when `timeout` passed with nothing to read (the stream is still open).
    pub fn next_event(&mut self, timeout: Option<Duration>) -> io::Result<Option<Vec<String>>> {
        self.reader.get_ref().set_read_timeout(timeout)?;
        loop {
            let Some(line) = read_line(&mut self.reader)? else {
                return Ok(None);
            };
            if let Some(f) = parse_row(&line, "event") {
                return Ok(Some(f));
            }
            // anything else on a stream is ignored, so a later version can add line kinds
        }
    }
}

impl Iterator for Watch {
    type Item = Vec<String>;
    /// Blocks until the next event; ends when the stream closes.
    fn next(&mut self) -> Option<Vec<String>> {
        self.next_event(None).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::Mutex;

    struct Test {
        feed: Mutex<Option<mpsc::Receiver<Vec<String>>>>,
    }

    impl Handler for Test {
        fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
            match req.verb.as_str() {
                "echo" => {
                    for a in &req.args {
                        reply.one(a.clone());
                    }
                    Ok(())
                }
                "empty-row" => {
                    reply.row::<&str>(&[]);
                    reply.row(&[""]);
                    Ok(())
                }
                "fail" => {
                    reply.one("partial");
                    Err("it failed\nbadly".into())
                }
                "boom" => panic!("handler bug"),
                "many" => {
                    for i in 0..5000 {
                        reply.row(&[i.to_string(), "x".into()]);
                    }
                    Ok(())
                }
                _ => Err(unknown(req)),
            }
        }
        fn watch(&self, req: &Request) -> Option<Result<Receiver<Vec<String>>, String>> {
            (req.verb == "watch").then(|| self.feed.lock().unwrap().take().ok_or_else(|| "only one watcher".to_string()))
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        waker: Arc<Waker>,
        server: Option<Server>,
        feed: mpsc::Sender<Vec<String>>,
    }

    impl Rig {
        fn new() -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let waker = Waker::new();
            let (tx, rx) = mpsc::channel();
            let h = Arc::new(Test { feed: Mutex::new(Some(rx)) });
            let server =
                serve(&dir.path().join("run/t.sock"), ServerInfo { name: "testd".into(), version: "9.9".into() }, h, waker.clone())
                    .unwrap();
            Rig { dir, waker, server: Some(server), feed: tx }
        }
        fn client(&self) -> Client {
            Client::new(self.dir.path().join("run/t.sock"))
        }
        fn stop(&mut self) {
            self.waker.shutdown();
            self.server.take().unwrap().join();
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.waker.shutdown();
            if let Some(s) = self.server.take() {
                s.join();
            }
        }
    }

    #[test]
    fn ping_and_version() {
        let r = Rig::new();
        r.client().ping().unwrap();
        assert_eq!(r.client().version().unwrap(), ("malva-ctl/1".into(), "testd".into(), "9.9".into()));
    }

    #[test]
    fn awkward_text_survives_the_round_trip() {
        let r = Rig::new();
        let rows = r.client().call("echo", &["a\tb", "line1\nline2", "back\\slash", "", "ünïcode ✓"]).unwrap();
        let got: Vec<&str> = rows.iter().map(|x| x[0].as_str()).collect();
        assert_eq!(got, ["a\tb", "line1\nline2", "back\\slash", "", "ünïcode ✓"]);
    }

    #[test]
    fn empty_rows_stay_distinct_from_rows_with_one_empty_field() {
        let r = Rig::new();
        let rows = r.client().call("empty-row", &[]).unwrap();
        assert_eq!(rows, vec![Vec::<String>::new(), vec![String::new()]]);
    }

    #[test]
    fn errors_and_unknown_verbs() {
        let r = Rig::new();
        match r.client().call("fail", &[]) {
            Err(CtlError::Remote(m)) => assert_eq!(m, "it failed\nbadly"),
            other => panic!("{other:?}"),
        }
        match r.client().call("nope", &[]) {
            Err(CtlError::Remote(m)) => assert_eq!(m, "unknown command `nope`"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_panicking_handler_costs_one_request_not_the_service() {
        let r = Rig::new();
        match r.client().call("boom", &[]) {
            Err(CtlError::Remote(m)) => assert_eq!(m, "internal error"),
            other => panic!("{other:?}"),
        }
        r.client().ping().unwrap();
    }

    #[test]
    fn many_rows_and_one_connection_for_several_requests() {
        let r = Rig::new();
        assert_eq!(r.client().call("many", &[]).unwrap().len(), 5000);
        // two requests on one connection
        let mut s = UnixStream::connect(r.dir.path().join("run/t.sock")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"ping\nversion\n").unwrap();
        let mut rd = BufReader::new(s);
        let mut l = String::new();
        rd.read_line(&mut l).unwrap();
        assert_eq!(l, "ok\n");
        l.clear();
        rd.read_line(&mut l).unwrap();
        assert_eq!(l, "row\tmalva-ctl/1\ttestd\t9.9\n");
    }

    #[test]
    fn events_stream_until_the_sender_goes() {
        let r = Rig::new();
        let mut w = r.client().watch("watch", &[]).unwrap();
        r.feed.send(vec!["a".into(), "1".into()]).unwrap();
        r.feed.send(vec!["b\tx".into()]).unwrap();
        assert_eq!(w.next_event(Some(Duration::from_secs(2))).unwrap(), Some(vec!["a".to_string(), "1".to_string()]));
        assert_eq!(w.next_event(Some(Duration::from_secs(2))).unwrap(), Some(vec!["b\tx".to_string()]));
        // nothing to read: a timeout, not the end
        let e = w.next_event(Some(Duration::from_millis(50))).unwrap_err();
        assert!(matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
        drop(r.feed.clone());
        // a second watcher is refused
        assert!(matches!(r.client().watch("watch", &[]), Err(CtlError::Remote(_))));
    }

    #[test]
    fn the_stream_ends_when_the_service_stops() {
        let mut r = Rig::new();
        let mut w = r.client().watch("watch", &[]).unwrap();
        r.stop();
        assert_eq!(w.next_event(Some(Duration::from_secs(3))).unwrap(), None);
    }

    #[test]
    fn a_watcher_that_leaves_is_noticed() {
        let r = Rig::new();
        let w = r.client().watch("watch", &[]).unwrap();
        drop(w);
        // the server thread notices the closed peer by itself; a send after that fails because the receiver is gone
        let t0 = std::time::Instant::now();
        loop {
            if r.feed.send(vec!["x".into()]).is_err() {
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(5), "the closed watcher was never noticed");
            thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn the_socket_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let r = Rig::new();
        let p = r.dir.path().join("run/t.sock");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_second_instance_is_refused_and_a_stale_file_is_replaced() {
        let mut r = Rig::new();
        let p = r.dir.path().join("run/t.sock");
        let again =
            serve(&p, ServerInfo { name: "x".into(), version: "1".into() }, Arc::new(Test { feed: Mutex::new(None) }), Waker::new());
        assert_eq!(again.err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        r.stop();
        assert!(!p.exists(), "the socket file is removed on shutdown");
        // a crashed run leaves the file behind: bind and drop without cleaning up
        drop(UnixListener::bind(&p).unwrap());
        assert!(p.exists());
        let w = Waker::new();
        let s =
            serve(&p, ServerInfo { name: "x".into(), version: "1".into() }, Arc::new(Test { feed: Mutex::new(None) }), w.clone()).unwrap();
        Client::new(&p).ping().unwrap();
        w.shutdown();
        s.join();
    }

    #[test]
    fn a_missing_service_is_unreachable() {
        let d = tempfile::tempdir().unwrap();
        let e = Client::new(d.path().join("none.sock")).ping().unwrap_err();
        assert!(e.is_unreachable());
        assert!(e.to_string().starts_with("not running"));
    }

    #[test]
    fn a_too_long_request_is_refused() {
        let r = Rig::new();
        let mut s = UnixStream::connect(r.dir.path().join("run/t.sock")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let big = vec![b'a'; MAX_LINE + 10];
        let _ = s.write_all(&big);
        let _ = s.write_all(b"\n");
        let mut got = String::new();
        let _ = BufReader::new(s).read_line(&mut got);
        assert_eq!(got, "err\trequest too long\n");
        r.client().ping().unwrap();
    }

    #[test]
    fn many_clients_at_once() {
        let r = Rig::new();
        let hs: Vec<_> = (0..16)
            .map(|i| {
                let c = r.client();
                thread::spawn(move || {
                    for j in 0..20 {
                        let v = format!("{i}-{j}");
                        assert_eq!(c.call_one("echo", &[&v]).unwrap(), v);
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    }

    #[test]
    fn request_parsing() {
        assert!(Request::parse("").is_err());
        let r = Request::parse("GET\tkey\\tname\tx").unwrap();
        assert_eq!(r.verb, "get");
        assert_eq!(r.args, ["key\tname", "x"]);
        assert_eq!(Request::parse(&r.to_line()).unwrap(), r);
        assert_eq!(r.need(5, "a thing"), Err("get needs a thing".into()));
    }
}

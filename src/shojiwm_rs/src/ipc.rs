//! A Unix-socket IPC server for external clients (bars, launchers), speaking
//! the same newline-delimited JSON as `shoji_wm/ipc`:
//!
//! ```text
//! client -> server   { "id"?: number, "method": string, "params"?: any }
//! server -> client   { "id": number, "result": any }        (response)
//!                    { "id": number }                       (response, no result)
//!                    { "id": number, "error": string }      (error)
//!                    { "event": string, "payload": any }    (broadcast)
//! ```
//!
//! Sockets are served on background threads; handlers run on the compositor
//! thread like every other config callback. Writes are handed to a
//! per-client writer thread, so a client that stops reading never stalls the
//! compositor: it is dropped once its queue is full.
//!
//! ```no_run
//! use shojiwm_rs::{ipc::IpcServer, prelude::*};
//!
//! let ipc = IpcServer::new().expect("socket");
//! ipc.handle("ping", |_params| Ok(serde_json::json!("pong")));
//! // Push to the caller only, e.g. for a subscription.
//! ipc.handle_with_client("subscribe", |_params, client| {
//!     client.send("subscribed", serde_json::json!({ "client": client.id() }));
//!     Ok(None)
//! });
//! ipc.broadcast("hello", serde_json::json!({ "from": "config" }));
//! ```
//!
//! What a client asked for can be held for as long as it stays connected:
//! [`IpcServer::handle_from`] says which connection a request came on and
//! [`IpcServer::on_disconnect`] when one is gone.

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::net::{UnixListener, UnixStream},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    time::Duration,
};

use serde_json::{Value, json};

use crate::{compositor::COMPOSITOR, runtime};

/// One connection, for as long as the server runs: no later connection gets
/// the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(u64);

impl ClientId {
    /// The number naming the connection, counting up from 0 in the order
    /// connections came, like `IpcClient.id` in TypeScript.
    pub fn get(self) -> u64 {
        self.0
    }
}

type Handler = Rc<dyn Fn(&Value, &IpcClient) -> Result<Option<Value>, String>>;
type Gone = Rc<dyn Fn(ClientId)>;

/// What a client's reader thread hands the compositor thread. One channel
/// carries both, so a connection is reported gone after its last request.
enum Message {
    Request {
        client: Arc<Client>,
        id: Option<Value>,
        method: String,
        params: Value,
    },
    Gone(Arc<Client>),
}

/// Frames a client may have waiting before it counts as stuck.
const CLIENT_QUEUE_FRAMES: usize = 1024;

struct Client {
    id: ClientId,
    /// Both are released on disconnect, so a dead connection holds no socket
    /// and no writer thread however long the config keeps an [`IpcClient`].
    stream: Mutex<Option<UnixStream>>,
    /// Frames for the client's writer thread.
    outbox: Mutex<Option<SyncSender<String>>>,
    /// Until its last request is handled: answers still go out.
    alive: Arc<AtomicBool>,
    /// From the moment it stops sending.
    hung_up: AtomicBool,
}

impl Client {
    fn write(&self, message: &Value) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let mut frame = message.to_string();
        frame.push('\n');
        // Full: the client has stopped reading. Disconnected: its writer is gone.
        let queued = self
            .outbox
            .lock()
            .ok()
            .and_then(|outbox| outbox.as_ref().map(|outbox| outbox.try_send(frame).is_ok()))
            .unwrap_or(false);
        if !queued {
            self.disconnect();
        }
    }

    /// The client hung up and its last request is handled: the writer thread
    /// writes what is still queued, then lets go of the socket.
    fn finish(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Ok(mut outbox) = self.outbox.lock() {
            outbox.take();
        }
        if let Ok(mut stream) = self.stream.lock() {
            stream.take();
        }
    }

    fn disconnect(&self) {
        self.alive.store(false, Ordering::Relaxed);
        // Ends the writer thread once it has written what is queued...
        if let Ok(mut outbox) = self.outbox.lock() {
            outbox.take();
        }
        // ...or at once if it is stuck on a full socket buffer.
        if let Ok(mut stream) = self.stream.lock()
            && let Some(stream) = stream.take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The connection a request came from: answer it beyond the reply, e.g. push
/// events to only the clients that asked for them.
#[derive(Clone)]
pub struct IpcClient(Arc<Client>);

impl IpcClient {
    /// Push `{ event, payload }` to this client only.
    pub fn send(&self, event: &str, payload: Value) {
        self.0.write(&json!({ "event": event, "payload": payload }));
    }

    /// Whether the connection is still open. Not from the moment the client
    /// hangs up, though it still gets the answers to what it asked before.
    pub fn is_alive(&self) -> bool {
        self.0.alive.load(Ordering::Relaxed) && !self.0.hung_up.load(Ordering::Relaxed)
    }

    /// Unique per connection, for keying per-client state: the number of the
    /// [`ClientId`] that [`IpcServer::on_disconnect`] reports.
    pub fn id(&self) -> u64 {
        self.0.id.get()
    }
}

/// The socket path `shoji_wm/ipc` uses: `$XDG_RUNTIME_DIR/shojiwm-$WAYLAND_DISPLAY.sock`.
///
/// Inside the compositor the display is its own socket name, not
/// `WAYLAND_DISPLAY`: the config runs before the compositor points that
/// variable at itself, and nested in another compositor it would name the
/// parent, whose IPC socket this would then replace.
pub fn default_socket_path() -> PathBuf {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let display = crate::runtime::wayland_display()
        .or_else(|| std::env::var("WAYLAND_DISPLAY").ok())
        .unwrap_or_else(|| "wayland-0".into());
    PathBuf::from(runtime_dir).join(format!("shojiwm-{display}.sock"))
}

/// A running IPC server. Clone it freely; it stops when [`close`](Self::close)d.
#[derive(Clone)]
pub struct IpcServer {
    handlers: Rc<RefCell<HashMap<String, Handler>>>,
    gone: Rc<RefCell<Vec<Gone>>>,
    clients: Arc<Mutex<Vec<Arc<Client>>>>,
    closed: Arc<AtomicBool>,
    path: Rc<RefCell<Option<PathBuf>>>,
}

impl IpcServer {
    /// Serve on [`default_socket_path`]. The path names the compositor's
    /// `WAYLAND_DISPLAY`, which is only known once the config is enabled, so
    /// a server created while the config is set up starts listening then;
    /// handlers can be registered right away either way. A failure to listen
    /// at that point (see [`bind`](Self::bind)) can only be logged, so this
    /// returns an error only when the config is already enabled.
    pub fn new() -> std::io::Result<Self> {
        Self::deferred(default_socket_path)
    }

    fn deferred(path: impl Fn() -> PathBuf + 'static) -> std::io::Result<Self> {
        let server = Self::unbound();
        if runtime::is_enabled() {
            server.listen(path())?;
        } else {
            let deferred = server.clone();
            COMPOSITOR.on_enable(move |_| {
                if let Err(error) = deferred.listen(path()) {
                    tracing::warn!(%error, "config IPC socket unavailable");
                }
            });
        }
        Ok(server)
    }

    /// Serve on `path` right away. A socket file nothing answers on is
    /// replaced; a path another server still answers on fails with
    /// `AddrInUse`, and one that is not a socket is never removed.
    pub fn bind(path: PathBuf) -> std::io::Result<Self> {
        let server = Self::unbound();
        server.listen(path)?;
        Ok(server)
    }

    fn unbound() -> Self {
        Self {
            handlers: Rc::default(),
            gone: Rc::default(),
            clients: Arc::default(),
            closed: Arc::new(AtomicBool::new(false)),
            path: Rc::default(),
        }
    }

    fn listen(&self, path: PathBuf) -> std::io::Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Ok(());
        }
        remove_stale_socket(&path)?;
        let listener = UnixListener::bind(&path)?;
        *self.path.borrow_mut() = Some(path);

        let sender = {
            let handlers = self.handlers.clone();
            let gone = self.gone.clone();
            let clients = self.clients.clone();
            let closed = self.closed.clone();
            COMPOSITOR.channel(move |message: Message| {
                let (client, id, method, params) = match message {
                    Message::Request {
                        client,
                        id,
                        method,
                        params,
                    } => (client, id, method, params),
                    Message::Gone(client) => {
                        // Only now: a client that closed just its end for
                        // writing still reads the answers to what it asked.
                        client.finish();
                        if let Ok(mut clients) = clients.lock() {
                            clients.retain(|other| !Arc::ptr_eq(other, &client));
                        }
                        // The connections `close` ends are not reported.
                        if closed.load(Ordering::Relaxed) {
                            return;
                        }
                        let listeners = gone.borrow().clone();
                        for listener in listeners {
                            listener(client.id);
                        }
                        return;
                    }
                };
                let handler = handlers.borrow().get(&method).cloned();
                let _noted = crate::watchdog::note(&format!("ipc {method}"));
                let response = match handler {
                    Some(handler) => match handler(&params, &IpcClient(client.clone())) {
                        Ok(Some(result)) => json!({ "result": result }),
                        // Like a TypeScript handler that returns nothing.
                        Ok(None) => json!({}),
                        Err(error) => json!({ "error": error }),
                    },
                    None => json!({ "error": format!("unknown method: {method}") }),
                };
                if let Some(id) = id {
                    let mut response = response;
                    response["id"] = id;
                    client.write(&response);
                }
            })
        };

        let clients = self.clients.clone();
        let closed = self.closed.clone();
        let mut next_id = 0;
        std::thread::Builder::new()
            .name("shoji-ipc-accept".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            // Out of file descriptors, accept() fails at once and keeps
                            // failing while the connection waits; back off, don't spin.
                            tracing::debug!(%error, "IPC accept failed");
                            std::thread::sleep(Duration::from_millis(100));
                            continue;
                        }
                    };
                    let (Ok(reader), Ok(mut writer)) = (stream.try_clone(), stream.try_clone())
                    else {
                        continue;
                    };
                    let (outbox, frames) = sync_channel::<String>(CLIENT_QUEUE_FRAMES);
                    let alive = Arc::new(AtomicBool::new(true));
                    {
                        let alive = alive.clone();
                        let _ = std::thread::Builder::new()
                            .name("shoji-ipc-writer".into())
                            .spawn(move || {
                                // Ends when the client is dropped (its outbox closes)
                                // or the socket fails.
                                for frame in frames {
                                    if writer.write_all(frame.as_bytes()).is_err() {
                                        alive.store(false, Ordering::Relaxed);
                                        break;
                                    }
                                }
                            });
                    }
                    let client = Arc::new(Client {
                        id: ClientId(next_id),
                        stream: Mutex::new(Some(stream)),
                        outbox: Mutex::new(Some(outbox)),
                        alive,
                        hung_up: AtomicBool::new(false),
                    });
                    next_id += 1;
                    {
                        let Ok(mut clients) = clients.lock() else {
                            client.disconnect();
                            continue;
                        };
                        // close() sets `closed` before draining under this lock, so a
                        // connection accepted while it runs is turned away here.
                        if closed.load(Ordering::Relaxed) {
                            client.disconnect();
                            break;
                        }
                        // Clients that went away hold their socket until
                        // dropped here: a config that never broadcasts
                        // (where `broadcast` prunes them) would otherwise
                        // keep one open per connection, and a client that
                        // connects for every call (a polling lock screen)
                        // runs the compositor out of file descriptors.
                        clients.retain(|client| client.alive.load(Ordering::Relaxed));
                        clients.push(client.clone());
                    }
                    let sender = sender.clone();
                    let _ = std::thread::Builder::new()
                        .name("shoji-ipc-client".into())
                        .spawn(move || {
                            for line in BufReader::new(reader).lines() {
                                let Ok(line) = line else {
                                    break;
                                };
                                let Ok(message) = serde_json::from_str::<Value>(line.trim())
                                else {
                                    continue;
                                };
                                let Some(method) =
                                    message.get("method").and_then(Value::as_str)
                                else {
                                    continue;
                                };
                                sender.send(Message::Request {
                                    client: client.clone(),
                                    id: message.get("id").filter(|id| !id.is_null()).cloned(),
                                    method: method.to_owned(),
                                    params: message
                                        .get("params")
                                        .cloned()
                                        .unwrap_or(Value::Null),
                                });
                            }
                            // The connection is released once the compositor
                            // thread has answered what the client asked before.
                            client.hung_up.store(true, Ordering::Relaxed);
                            sender.send(Message::Gone(client));
                        });
                }
            })?;

        Ok(())
    }

    /// Answer `method`; the result (or error) goes back to the caller when
    /// it sent an `id`.
    pub fn handle(
        &self,
        method: &str,
        handler: impl Fn(&Value) -> Result<Value, String> + 'static,
    ) {
        self.handle_with_client(method, move |params, _client| handler(params).map(Some));
    }

    /// [`handle`](Self::handle), told which connection asked.
    pub fn handle_from(
        &self,
        method: &str,
        handler: impl Fn(ClientId, &Value) -> Result<Value, String> + 'static,
    ) {
        self.handle_with_client(method, move |params, client| {
            handler(client.0.id, params).map(Some)
        });
    }

    /// Like [`handle`](Self::handle), but the handler also gets the calling
    /// client. Returning `Ok(None)` replies `{ "id" }` without a `result`,
    /// as a TypeScript handler that returns nothing does.
    pub fn handle_with_client(
        &self,
        method: &str,
        handler: impl Fn(&Value, &IpcClient) -> Result<Option<Value>, String> + 'static,
    ) {
        self.handlers
            .borrow_mut()
            .insert(method.to_owned(), Rc::new(handler));
    }

    /// Run `listener` when a connection is gone: closed by its client, or
    /// lost. It runs after the handler of the last request the connection
    /// sent, and not for the connections [`close`](Self::close) ends.
    pub fn on_disconnect(&self, listener: impl Fn(ClientId) + 'static) {
        self.gone.borrow_mut().push(Rc::new(listener));
    }

    /// Push `{ event, payload }` to every connected client.
    pub fn broadcast(&self, event: &str, payload: Value) {
        let message = json!({ "event": event, "payload": payload });
        let clients: Vec<Arc<Client>> = match self.clients.lock() {
            Ok(mut clients) => {
                clients.retain(|client| client.alive.load(Ordering::Relaxed));
                clients.clone()
            }
            Err(_) => return,
        };
        for client in clients {
            client.write(&message);
        }
    }

    pub fn client_count(&self) -> usize {
        self.clients
            .lock()
            .map(|clients| {
                clients
                    .iter()
                    .filter(|client| client.alive.load(Ordering::Relaxed))
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Some(path) = self.path.borrow_mut().take() {
            // Unblock the accept loop.
            let _ = UnixStream::connect(&path);
            let _ = std::fs::remove_file(&path);
        }
        if let Ok(mut clients) = self.clients.lock() {
            for client in clients.drain(..) {
                client.disconnect();
            }
        }
    }
}

/// Clear a socket file left behind by a server that is gone, but never take
/// over one that still answers: that is another compositor's live socket,
/// e.g. the session's own while this one runs nested inside it.
fn remove_stale_socket(path: &Path) -> std::io::Result<()> {
    match UnixStream::connect(path) {
        Ok(_) => Err(std::io::Error::new(
            ErrorKind::AddrInUse,
            format!("{} is served by another process", path.display()),
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
            // connect() is also refused on a regular file; leave those alone.
            if !std::fs::symlink_metadata(path)?.file_type().is_socket() {
                return Err(std::io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            std::fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicUsize, time::Instant};

    /// A directory for one test's sockets, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "shojiwm-rs-ipc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bind_leaves_a_live_socket_alone() {
        let scratch = Scratch::new();
        let path = scratch.path("live.sock");
        let live = UnixListener::bind(&path).expect("live server");

        let error = IpcServer::bind(path.clone())
            .err()
            .expect("a served path must be refused");
        assert_eq!(error.kind(), ErrorKind::AddrInUse);

        // The live server keeps its socket and still accepts.
        assert!(path.exists());
        let _client = UnixStream::connect(&path).expect("live socket still answers");
        assert!(live.accept().is_ok());
    }

    #[test]
    fn bind_replaces_a_stale_socket() {
        let scratch = Scratch::new();
        let path = scratch.path("stale.sock");
        drop(UnixListener::bind(&path).expect("old server"));
        assert!(path.exists(), "a dropped listener leaves its file behind");

        let server = IpcServer::bind(path.clone()).expect("a stale socket is taken over");
        assert!(UnixStream::connect(&path).is_ok());
        server.close();
        assert!(!path.exists());
    }

    /// Run the queued requests as a runtime turn would, until `done`.
    fn serve_until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            let channels = runtime::with_registry(|registry| registry.channels.clone());
            for channel in channels {
                channel();
            }
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("IPC request was not served");
    }

    fn connect(path: &Path) -> (UnixStream, BufReader<UnixStream>) {
        let stream = UnixStream::connect(path).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let reader = BufReader::new(stream.try_clone().expect("clone"));
        (stream, reader)
    }

    fn try_read(reader: &mut BufReader<UnixStream>) -> Option<Value> {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(n) if n > 0 => Some(serde_json::from_str(line.trim()).expect("frame is JSON")),
            _ => None,
        }
    }

    #[test]
    fn handlers_can_answer_their_caller_only() {
        runtime::reset();
        let scratch = Scratch::new();
        let path = scratch.path("clients.sock");
        let server = IpcServer::bind(path.clone()).expect("server");
        server.handle_with_client("subscribe", |_params, client| {
            client.send("subscribed", json!({ "client": client.id() }));
            Ok(Some(json!(client.id())))
        });
        server.handle_with_client("quiet", |_params, _client| Ok(None));

        let (mut caller, mut caller_in) = connect(&path);
        let (_bystander, mut bystander_in) = connect(&path);
        writeln!(caller, r#"{{"id":1,"method":"subscribe"}}"#).expect("send");

        let mut frames = Vec::new();
        serve_until(|| {
            while let Some(frame) = try_read(&mut caller_in) {
                frames.push(frame);
            }
            frames.len() == 2
        });
        let id = frames[1]["result"]
            .as_u64()
            .expect("the reply carries the client id");
        assert_eq!(
            frames[0],
            json!({ "event": "subscribed", "payload": { "client": id } })
        );
        assert!(
            try_read(&mut bystander_in).is_none(),
            "the other client gets nothing"
        );

        writeln!(caller, r#"{{"id":2,"method":"quiet"}}"#).expect("send");
        let mut reply = None;
        serve_until(|| {
            reply = reply.take().or_else(|| try_read(&mut caller_in));
            reply.is_some()
        });
        assert_eq!(
            reply,
            Some(json!({ "id": 2 })),
            "no result key, like a void TS handler"
        );
        server.close();
        runtime::reset();
    }

    #[test]
    fn bind_never_removes_a_file_that_is_not_a_socket() {
        let scratch = Scratch::new();
        let path = scratch.path("file.sock");
        std::fs::write(&path, "not a socket").expect("file");

        let error = IpcServer::bind(path.clone())
            .err()
            .expect("a regular file must be refused");
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&path).expect("file kept"),
            "not a socket"
        );
    }

    #[test]
    fn a_client_that_stops_reading_is_dropped_without_stalling() {
        runtime::reset();
        let scratch = Scratch::new();
        let path = scratch.path("stuck.sock");
        let server = IpcServer::bind(path.clone()).expect("server");
        let _stuck = UnixStream::connect(&path).expect("connect");
        wait_for(|| server.client_count() == 1);

        // Keep broadcasting until the socket buffer and the queue are both
        // full. Every call must return at once: a blocking write would stall
        // the compositor thread for the write timeout.
        let payload = json!("x".repeat(16 * 1024));
        let mut slowest = Duration::ZERO;
        for _ in 0..4096 {
            let started = Instant::now();
            server.broadcast("flood", payload.clone());
            slowest = slowest.max(started.elapsed());
            if server.client_count() == 0 {
                break;
            }
        }
        assert!(
            slowest < Duration::from_millis(100),
            "a broadcast blocked for {slowest:?}"
        );
        assert_eq!(server.client_count(), 0, "the stuck client is dropped");
        server.close();
        runtime::reset();
    }

    #[test]
    fn a_client_that_disconnects_is_released_at_once() {
        runtime::reset();
        let scratch = Scratch::new();
        let path = scratch.path("gone.sock");
        let server = IpcServer::bind(path.clone()).expect("server");
        let kept = Rc::new(RefCell::new(None::<IpcClient>));
        {
            let kept = kept.clone();
            server.handle_with_client("hello", move |_params, client| {
                *kept.borrow_mut() = Some(client.clone());
                Ok(None)
            });
        }
        let mut client = UnixStream::connect(&path).expect("connect");
        writeln!(client, r#"{{"method":"hello"}}"#).expect("send");
        serve_until(|| kept.borrow().is_some());
        drop(client);

        // No broadcast prunes it: the server lets go of the connection as
        // soon as the client hangs up, even while the config holds a handle.
        serve_until(|| {
            server
                .clients
                .lock()
                .map(|clients| clients.is_empty())
                .unwrap_or(false)
        });
        let kept = kept.borrow().clone().expect("handle");
        assert!(!kept.is_alive());
        assert!(kept.0.stream.lock().expect("stream").is_none());
        assert!(kept.0.outbox.lock().expect("outbox").is_none());
        kept.send("late", json!(null));
        server.close();
        runtime::reset();
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }

    #[test]
    fn a_server_made_during_setup_listens_once_enabled() {
        runtime::reset();
        let scratch = Scratch::new();
        let path = scratch.path("deferred.sock");
        let server = {
            let path = path.clone();
            IpcServer::deferred(move || path.clone()).expect("server")
        };
        assert!(!path.exists(), "nothing is bound during setup");

        runtime::set_enabled(true);
        runtime::emit(
            |listeners| listeners.enable.clone(),
            |listener| {
                listener(&crate::compositor::EnableEvent {
                    reason: "initial".into(),
                })
            },
        );
        assert!(UnixStream::connect(&path).is_ok(), "listening after enable");
        server.close();
        runtime::reset();
    }
}

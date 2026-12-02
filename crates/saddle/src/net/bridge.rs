use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::Result as HostResult;
use serde_json::json;

use saddle_cap::sandbox::{NetBridge, PROXY_PORT};
use saddle_cap::{Principal, Scope, validate_unix_socket_path};
use saddle_limits::net_connections;
use saddle_policy::{Kind, Request};

use super::proxy::{self, Mode, Peer, UnixUpstream, Upstream};
use super::unix::PinnedSocket;
use crate::net::client::{self as fetch, Target};
use crate::session::Session;

const THROTTLE_PAUSE: Duration = Duration::from_millis(5);
const EXHAUSTED_PAUSE: Duration = Duration::from_millis(20);

#[derive(Clone, Default)]
pub struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn take(&self, limit: usize) -> Option<Permit> {
        let mut held = self.0.load(Ordering::Acquire);
        loop {
            if held >= limit {
                return None;
            }
            match self
                .0
                .compare_exchange_weak(held, held + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(Permit(self.0.clone())),
                Err(now) => held = now,
            }
        }
    }
}

struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

enum Ask {
    Decide {
        net: Net,
        reply: Sender<Result<Vec<SocketAddr>, String>>,
    },
    UnixConnect {
        path: String,
        reply: Sender<Result<(), String>>,
    },
}

struct Net {
    method: String,
    scheme: String,
    host: String,
    port: u16,
    path: String,
    headers: Vec<String>,
}

#[derive(Default)]
pub struct NamedCeiling {
    pub https_hosts: Vec<String>,
    pub ssh_hosts: Vec<String>,
    pub unix_paths: Vec<PathBuf>,
    pub forbidden_unix_paths: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
pub struct NamedCeilingRef<'a> {
    pub https_hosts: &'a [String],
    pub ssh_hosts: &'a [String],
    pub unix_paths: &'a [PathBuf],
    pub forbidden_unix_paths: &'a [PathBuf],
}

impl NamedCeiling {
    pub fn as_ref(&self) -> NamedCeilingRef<'_> {
        NamedCeilingRef {
            https_hosts: &self.https_hosts,
            ssh_hosts: &self.ssh_hosts,
            unix_paths: &self.unix_paths,
            forbidden_unix_paths: &self.forbidden_unix_paths,
        }
    }
}

struct Active {
    guest: UnixStream,
    upstream: Option<UnixStream>,
}

struct Connections {
    active: Mutex<Option<HashMap<u64, Active>>>,
    next: AtomicU64,
}

struct Connection {
    all: Arc<Connections>,
    id: u64,
}

impl Connections {
    fn new() -> Self {
        Self {
            active: Mutex::new(Some(HashMap::new())),
            next: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<HashMap<u64, Active>>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(self: &Arc<Self>, stream: &UnixStream) -> io::Result<Connection> {
        let mut active = self.lock();
        let active = active.as_mut().ok_or_else(closed)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        active.insert(
            id,
            Active {
                guest: stream.try_clone()?,
                upstream: None,
            },
        );
        Ok(Connection {
            all: self.clone(),
            id,
        })
    }

    fn shutdown(&self) {
        if let Some(active) = self.lock().take() {
            for Active { guest, upstream } in active.into_values() {
                let _ = guest.shutdown(Shutdown::Both);
                if let Some(upstream) = upstream {
                    let _ = upstream.shutdown(Shutdown::Both);
                }
            }
        }
    }
}

impl Connection {
    fn connect(&self, socket: PinnedSocket) -> io::Result<UnixUpstream> {
        let mut active = self.all.lock();
        let active = active
            .as_mut()
            .and_then(|a| a.get_mut(&self.id))
            .ok_or_else(closed)?;
        let guest = active.guest.try_clone()?;
        let stream = socket.connect()?;
        active.upstream = Some(stream.try_clone()?);
        Ok(UnixUpstream { stream, guest })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(active) = self.all.lock().as_mut() {
            active.remove(&self.id);
        }
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the bridge ended")
}

struct Remote {
    asks: Sender<Ask>,
    allowed: Option<(String, u16, Vec<SocketAddr>)>,
    unix_allowed: Option<String>,
    connection: Option<Connection>,
    unix_requested: bool,
}

impl Peer for Remote {
    fn decide(&mut self, req: &Request<'_>) -> Result<(), String> {
        self.allowed = None;
        self.unix_allowed = None;
        if let Request::UnixConnect { path } = req {
            self.unix_requested = true;
            if self.connection.is_none() {
                return Err("unix socket tunnels require a named launch proxy".into());
            }
            let (reply, answer) = mpsc::channel();
            self.asks
                .send(Ask::UnixConnect {
                    path: (*path).into(),
                    reply,
                })
                .map_err(|_| "the session ended".to_owned())?;
            answer
                .recv()
                .map_err(|_| "the session ended".to_owned())??;
            self.unix_allowed = Some((*path).into());
            return Ok(());
        }
        let Request::Net {
            method,
            scheme,
            host,
            port,
            path,
            headers,
        } = req
        else {
            return Err("the proxy asked about something that is not a request".to_owned());
        };
        let net = Net {
            method: (*method).to_owned(),
            scheme: (*scheme).to_owned(),
            host: (*host).to_owned(),
            port: *port,
            path: (*path).to_owned(),
            headers: headers.to_vec(),
        };
        let (reply, answer) = mpsc::channel();
        self.asks
            .send(Ask::Decide { net, reply })
            .map_err(|_| "the session ended".to_owned())?;
        let addresses = answer
            .recv()
            .map_err(|_| "the session ended".to_owned())??;
        self.allowed = Some(((*host).into(), *port, addresses));
        Ok(())
    }

    fn dial(&mut self, host: &str, port: u16) -> io::Result<Upstream> {
        let (_, _, addrs) = self
            .allowed
            .take()
            .filter(|(name, p, _)| name == host && *p == port)
            .ok_or_else(|| io::Error::other("no matching proxy decision"))?;
        let mut last = io::Error::other("no address to connect to");
        for addr in addrs {
            match TcpStream::connect(addr) {
                Ok(stream) => {
                    let reader = Box::new(stream.try_clone()?) as Box<dyn Read + Send>;
                    return Ok(Upstream {
                        reader,
                        writer: Box::new(stream),
                    });
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn dial_unix(&mut self, path: &str) -> io::Result<UnixUpstream> {
        if self.unix_allowed.take().as_deref() != Some(path) {
            return Err(io::Error::other("no matching Unix socket decision"));
        }
        let connection = self.connection.as_ref().ok_or_else(closed)?;
        connection.connect(PinnedSocket::open(path)?)
    }
}

pub struct Bridge {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    asks: Receiver<Ask>,
    denials: Receiver<(Scope, String)>,
    listener: Option<thread::JoinHandle<()>>,
    connections: Option<Arc<Connections>>,
}

impl Bridge {
    pub fn start(dir: &Path, in_flight: InFlight) -> io::Result<Self> {
        Self::bind(dir, false, in_flight)
    }

    pub fn start_named(dir: &Path, in_flight: InFlight) -> io::Result<Self> {
        Self::bind(dir, true, in_flight)
    }

    fn bind(dir: &Path, named: bool, in_flight: InFlight) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("net-{}-{n}.sock", process::id()));
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let (ask_tx, asks) = mpsc::channel();
        let (denial_tx, denials) = mpsc::channel();

        let connections = named.then(|| Arc::new(Connections::new()));
        let thread_connections = connections.clone();
        let thread_stop = stop.clone();
        let thread_path = path.clone();
        let limit = net_connections();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let Some(permit) = in_flight.take(limit) else {
                    thread::sleep(THROTTLE_PAUSE);
                    continue;
                };
                match listener.accept() {
                    Ok((stream, _)) => {
                        let connection = if let Some(all) = &thread_connections {
                            let Ok(connection) = all.start(&stream) else {
                                continue;
                            };
                            Some(connection)
                        } else {
                            None
                        };
                        let asks = ask_tx.clone();
                        let denials = denial_tx.clone();
                        let spawned = thread::Builder::new().name("net-carry".into()).spawn({
                            move || {
                                let _permit = permit;
                                for why in answer(stream, asks, connection) {
                                    let _ = denials.send(why);
                                }
                            }
                        });
                        if spawned.is_err() {
                            thread::sleep(EXHAUSTED_PAUSE);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) if exhausted(&e) || e.kind() == io::ErrorKind::Interrupted => {
                        thread::sleep(EXHAUSTED_PAUSE);
                    }
                    Err(_) => break,
                }
            }
            let _ = fs::remove_file(&thread_path);
        });

        Ok(Self {
            path,
            stop,
            asks,
            denials,
            listener: Some(handle),
            connections,
        })
    }

    pub fn spec(&self) -> NetBridge {
        NetBridge {
            socket: self.path.clone(),
            proxy_port: PROXY_PORT,
        }
    }

    pub fn service(&mut self, session: &mut Session) -> Vec<String> {
        while let Ok(ask) = self.asks.try_recv() {
            match ask {
                Ask::Decide { net, reply } => {
                    let _ = reply.send(decide(session, &net));
                }
                Ask::UnixConnect { reply, .. } => {
                    let _ = reply.send(Err(
                        "unix socket tunnels require a named launch proxy".into()
                    ));
                }
            }
        }
        let denials: Vec<_> = self.denials.try_iter().collect();
        for (scope, why) in &denials {
            let _ = session.audit.event(
                Kind::Decision,
                Some(&Principal::Agent),
                Some(*scope),
                Some(false),
                json!({ "via": "exec" }),
                why,
            );
        }
        denials.into_iter().map(|(_, why)| why).collect()
    }

    pub fn service_as(
        &mut self,
        session: &mut Session,
        who: &Principal,
        call: Option<&str>,
    ) -> HostResult<Vec<String>> {
        self.service_bounded(session, who, call, None)
    }

    pub fn service_bounded(
        &mut self,
        session: &mut Session,
        who: &Principal,
        call: Option<&str>,
        ceiling: Option<NamedCeilingRef<'_>>,
    ) -> HostResult<Vec<String>> {
        while let Ok(ask) = self.asks.try_recv() {
            let (net, reply) = match ask {
                Ask::Decide { net, reply } => (net, reply),
                Ask::UnixConnect { path, reply } => {
                    match decide_unix(session, who, call, &path, ceiling, &self.path) {
                        Ok(result) => {
                            let _ = reply.send(result);
                        }
                        Err(error) => {
                            let _ = reply.send(Err("unix socket host failure".into()));
                            return Err(error);
                        }
                    }
                    continue;
                }
            };
            let result = if ceiling
                .is_none_or(|c| within_launch_ceiling(&net, c.https_hosts, c.ssh_hosts))
            {
                decide_as(session, who, call, &net)
            } else {
                let why = "network target is outside the named launch host lists";
                session.audit.event(Kind::Decision, Some(who), Some(Scope::Net), Some(false), json!({"call_id":call, "via":"run-binary", "scheme":net.scheme,"host":net.host,"port":net.port}), why)?;
                Ok(Err(why.into()))
            };
            match result {
                Ok(result) => {
                    let _ = reply.send(result);
                }
                Err(error) => {
                    let _ = reply.send(Err("network host failure".into()));
                    return Err(error);
                }
            }
        }
        let denials: Vec<(Scope, String)> = self
            .denials
            .try_iter()
            .take(32)
            .map(|(scope, why)| (scope, why.chars().take(1024).collect()))
            .collect();
        for (scope, why) in &denials {
            session.audit.event(
                Kind::Decision,
                Some(who),
                Some(*scope),
                Some(false),
                json!({"via":if *scope == Scope::UnixSockets { "run-binary" } else { "exec" }, "call_id":call}),
                why,
            )?;
        }
        Ok(denials.into_iter().map(|(_, why)| why).collect())
    }

    pub fn finish(self) {}
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(connections) = &self.connections {
            connections.shutdown();
        }
        if let Some(handle) = self.listener.take() {
            let _ = handle.join();
        }
    }
}

fn exhausted(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::ENOBUFS) | Some(libc::ENOMEM)
    )
}

fn within_launch_ceiling(net: &Net, https: &[String], ssh: &[String]) -> bool {
    let hosts = match (net.scheme.as_str(), net.port, net.method.as_str()) {
        ("https", 443, _) => https,
        ("ssh", 22, "connect") => ssh,
        _ => return false,
    };
    hosts
        .iter()
        .any(|host| host.eq_ignore_ascii_case(&net.host))
}

fn answer(
    stream: UnixStream,
    asks: Sender<Ask>,
    connection: Option<Connection>,
) -> Vec<(Scope, String)> {
    let Ok(mut reader) = stream.try_clone().map(BufReader::new) else {
        return Vec::new();
    };
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return Vec::new();
    }
    let mode = match line.trim() {
        "tls" => Mode::Tls,
        "http" => Mode::Http,
        "proxy" if connection.is_some() => Mode::NamedProxy,
        "proxy" => Mode::Proxy,
        _ => return Vec::new(),
    };
    let mut remote = Remote {
        asks,
        allowed: None,
        unix_allowed: None,
        connection,
        unix_requested: false,
    };
    let mut guest_write = stream;
    match proxy::serve(&mut reader, &mut guest_write, mode, &mut remote) {
        Ok(outcome) => {
            let scope = if remote.unix_requested {
                Scope::UnixSockets
            } else {
                Scope::Net
            };
            outcome
                .denials
                .into_iter()
                .map(|why| (scope, why))
                .collect()
        }
        Err(_) => Vec::new(),
    }
}

fn unix_ceiling(
    path: &str,
    ceiling: Option<NamedCeilingRef<'_>>,
    bridge: &Path,
) -> Result<(), &'static str> {
    validate_unix_socket_path(path)?;
    let path = Path::new(path);
    let ceiling = ceiling.ok_or("unix socket tunnels require a named launch ceiling")?;
    if !ceiling
        .unix_paths
        .iter()
        .any(|allowed| path.as_os_str() == allowed.as_os_str())
    {
        return Err("unix socket is outside the named launch socket list");
    }
    if path == bridge
        || ceiling
            .forbidden_unix_paths
            .iter()
            .any(|root| path.starts_with(root))
    {
        return Err("unix socket is inside a forbidden write reach or is the proxy itself");
    }
    Ok(())
}

fn decide_unix(
    session: &mut Session,
    who: &Principal,
    call: Option<&str>,
    path: &str,
    ceiling: Option<NamedCeilingRef<'_>>,
    bridge: &Path,
) -> HostResult<Result<(), String>> {
    let request = Request::UnixConnect { path };
    if let Err(why) = unix_ceiling(path, ceiling, bridge) {
        session.audit.event(
            Kind::Decision,
            Some(who),
            Some(Scope::UnixSockets),
            Some(false),
            json!({"request":request.args(), "call_id":call, "via":"run-binary"}),
            why,
        )?;
        return Ok(Err(why.into()));
    }
    let decision = session.engine.decide(who, &request);
    session.audit.decision_for_call_details(
        who,
        &request,
        &decision,
        call.unwrap_or("native-exec"),
        json!({"via":"run-binary"}),
    )?;
    Ok(if decision.allow {
        Ok(())
    } else {
        Err(decision.explanation)
    })
}

fn decide(session: &mut Session, net: &Net) -> Result<Vec<SocketAddr>, String> {
    let who = Principal::Agent;
    let target = Target {
        scheme: net.scheme.clone(),
        host: net.host.clone(),
        port: net.port,
        path: net.path.clone(),
    };
    if !session.net_names_host(&who, &target.host)
        && let Some(why) = fetch::local(&target)
    {
        return Err(why);
    }
    let d = session
        .decide(
            &who,
            &Request::Net {
                method: &net.method,
                scheme: &net.scheme,
                host: &net.host,
                port: net.port,
                path: &net.path,
                headers: &net.headers,
            },
        )
        .map_err(|e| format!("{e:#}"))?;
    if !d.allow {
        return Err(d.explanation);
    }
    resolve(session, &net.host, net.port)
}

fn decide_as(
    session: &mut Session,
    who: &Principal,
    call: Option<&str>,
    net: &Net,
) -> HostResult<Result<Vec<SocketAddr>, String>> {
    let target = Target {
        scheme: net.scheme.clone(),
        host: net.host.clone(),
        port: net.port,
        path: net.path.clone(),
    };
    let request = Request::Net {
        method: &net.method,
        scheme: &net.scheme,
        host: &net.host,
        port: net.port,
        path: &net.path,
        headers: &net.headers,
    };
    if !session.net_names_host(who, &net.host)
        && let Some(why) = fetch::local(&target)
    {
        session.audit.event(
            Kind::Decision,
            Some(who),
            Some(Scope::Net),
            Some(false),
            json!({"request":request.args(), "call_id":call}),
            &why,
        )?;
        return Ok(Err(why));
    }
    let decision = session.engine.decide(who, &request);
    session.audit.decision_for_call_details(
        who,
        &request,
        &decision,
        call.unwrap_or("native-exec"),
        json!({"via":"exec"}),
    )?;
    if !decision.allow {
        return Ok(Err(decision.explanation));
    }
    Ok(resolve_as(session, who, &net.host, net.port))
}

fn resolve(session: &mut Session, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    resolve_as(session, &Principal::Agent, host, port)
}

fn resolve_as(
    session: &Session,
    who: &Principal,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host} has no address"));
    }
    let named = session.net_names_host(who, host);
    for addr in &addrs {
        if fetch::private(addr.ip()).is_none() {
            continue;
        }
        if !named && !session.net_names_host(who, &addr.ip().to_string()) {
            return Err(format!(
                "{host} resolves to {}, and no grant names that address",
                addr.ip()
            ));
        }
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::{InFlight, NamedCeiling, Net, exhausted, unix_ceiling, within_launch_ceiling};
    use saddle_cap::{Policy, Principal, Roots};
    use std::path::Path;

    #[cfg(target_os = "linux")]
    use super::{Ask, Bridge};
    #[cfg(target_os = "linux")]
    use std::io::{self, Read, Write};
    #[cfg(target_os = "linux")]
    use std::os::unix::net::{UnixListener, UnixStream};
    #[cfg(target_os = "linux")]
    use std::time::Duration;
    #[cfg(target_os = "linux")]
    use tempfile::tempdir;

    #[test]
    fn a_spent_in_flight_budget_refuses_until_a_permit_is_released() {
        let in_flight = InFlight::default();
        let first = in_flight.take(2).unwrap();
        let second = in_flight.take(2).unwrap();
        assert!(in_flight.take(2).is_none());
        let shared = in_flight.clone();
        drop(first);
        assert!(shared.take(2).is_some());
        drop(second);
        assert!(in_flight.take(2).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_spent_descriptor_table_is_retried_and_everything_else_ends_the_listener() {
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(exhausted(&io::Error::from_raw_os_error(code)));
        }
        for code in [libc::ECONNABORTED, libc::EBADF, libc::EINVAL] {
            assert!(!exhausted(&io::Error::from_raw_os_error(code)));
        }
    }

    #[test]
    fn unix_ceiling_is_exact_and_never_overrides_write_reach() {
        let bridge = Path::new("/tmp/bridge.sock");
        let path = "/run/agent/allowed.sock";
        let mut ceiling = NamedCeiling {
            unix_paths: vec![path.into(), bridge.into()],
            forbidden_unix_paths: vec!["/run/agent-other".into()],
            ..NamedCeiling::default()
        };
        assert!(unix_ceiling(path, None, bridge).is_err());
        assert!(unix_ceiling(path, Some(ceiling.as_ref()), bridge).is_ok());
        assert!(unix_ceiling("/run/agent/unlisted.sock", Some(ceiling.as_ref()), bridge).is_err());
        assert!(unix_ceiling("/tmp/bridge.sock", Some(ceiling.as_ref()), bridge).is_err());
        for forbidden in [path, "/run/agent", "/run", "/"] {
            ceiling.forbidden_unix_paths = vec![forbidden.into()];
            assert!(unix_ceiling(path, Some(ceiling.as_ref()), bridge).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn named_bridge_carries_buffered_bytes_and_shutdown_ends_both_sides() {
        let dir = tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let path = dir.join("service");
        let listener = match UnixListener::bind(&path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            other => other.unwrap(),
        };
        listener.set_nonblocking(true).unwrap();
        let bridge = Bridge::start_named(&dir, InFlight::default()).unwrap();
        let timeout = Duration::from_secs(2);
        let mut guest = UnixStream::connect(bridge.spec().socket).unwrap();
        guest.set_read_timeout(Some(timeout)).unwrap();
        write!(
            guest,
            "proxy\nCONNECT unix:{} HTTP/1.1\r\n\r\nping",
            path.display()
        )
        .unwrap();
        let Ask::UnixConnect {
            path: request,
            reply,
        } = bridge.asks.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a Unix socket request");
        };
        assert_eq!(Path::new(&request), path);
        reply.send(Ok(())).unwrap();
        let status = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut head = [0; b"HTTP/1.1 200 Connection Established\r\n\r\n".len()];
        guest.read_exact(&mut head).unwrap();
        assert_eq!(&head, status);
        let (mut service, _) = listener.accept().unwrap();
        service.set_read_timeout(Some(timeout)).unwrap();
        let mut payload = [0; 4];
        service.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"ping");
        service.write_all(b"pong").unwrap();
        guest.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"pong");
        bridge.finish();
        assert_eq!(guest.read(&mut payload).unwrap(), 0);
        assert_eq!(service.read(&mut payload).unwrap(), 0);
    }

    #[test]
    fn ssh_tunnels_need_the_ssh_ceiling_and_a_separate_net_grant() {
        let mut request = Net {
            method: "connect".into(),
            scheme: "ssh".into(),
            host: "github.com".into(),
            port: 22,
            path: String::new(),
            headers: vec![],
        };
        let hosts = ["github.com".into()];
        assert!(!within_launch_ceiling(&request, &hosts, &[]));
        assert!(within_launch_ceiling(&request, &[], &hosts));
        let policy = Policy::parse(
            "version = 1\n[agent]\nnet = [{host='github.com', scheme='https', port=22}, {host='github.com', scheme='ssh'}]",
            &Roots::default(),
        ).unwrap();
        let grants = &policy.grants(&Principal::Agent).unwrap().net;
        assert!(!grants[0].allows(&request.scheme, &request.host, request.port));
        assert!(grants[1].allows(&request.scheme, &request.host, request.port));
        request.method = "get".into();
        assert!(!within_launch_ceiling(&request, &[], &hosts));
        request.method = "connect".into();
        request.host = "other.example".into();
        assert!(!within_launch_ceiling(&request, &[], &hosts));
    }
}

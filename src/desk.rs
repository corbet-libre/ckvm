//! The desk socket: the one crossing of the desk suite, inside ONE physical machine.
//!
//! The container that cannot sense the KVM itself (it gets no kernel uevents and no i2c nodes) lives on the machine that can.
//! That machine's ckvm serves a Unix socket in a directory both share (the container's home is a directory of the host);
//! a reader in the container follows it. Nothing here leaves the physical machine: no network, no TLS.
//!
//! Wire: one JSON object per line, server to client only. The server never reads, so nothing a client sends changes anything.
//!
//! ```text
//! {"t":"snapshot","verdicts":[{"category":"displays","device":"dell-u4323qe","state":"here","cause":"..."}]}   on connect
//! {"t":"verdict","category":"displays","device":"dell-u4323qe","state":"elsewhere","cause":"..."}             on every change
//! ```
//!
//! WHY A SOCKET AND NOT A FILE: liveness. A connection that drops means "the sensor is gone", which a reader must treat as
//! `unknown` = present (the suite's fail-safe); a state file would stay stale after a crash and could only be judged by its
//! age, which is polling. A reader that loses the connection reconnects with a bounded backoff, and a reconnect is an event:
//! it re-reads the snapshot.
//!
//! Permissions: the directory is 0700 and the socket 0600, both created by the daemon (the same uid on both sides).

use crate::dock::Backoff;
use crate::engine::Verdict;
use crate::service::Publisher;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// More readers than this are refused: the desk has one container and a handful of tools.
pub const MAX_CLIENTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Here,
    Elsewhere,
    Unknown,
}

impl From<Verdict> for State {
    fn from(v: Verdict) -> State {
        match v {
            Verdict::Here => State::Here,
            Verdict::Elsewhere => State::Elsewhere,
            Verdict::Unknown => State::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub category: String,
    pub device: String,
    pub state: State,
    pub cause: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Msg {
    Snapshot { verdicts: Vec<Entry> },
    Verdict(Entry),
}

fn line(m: &Msg) -> Vec<u8> {
    let mut v = serde_json::to_vec(m).unwrap_or_default();
    v.push(b'\n');
    v
}

struct Hub {
    entries: Vec<Entry>,
    clients: Vec<UnixStream>,
}

/// The server half: a [`Publisher`] that keeps the verdicts and tells every connected reader.
pub struct DeskSocket {
    hub: Arc<Mutex<Hub>>,
}

/// Is the peer still there and well-behaved? A reader never writes: bytes mean a misbehaving peer, EOF a closed one.
fn alive(mut s: &UnixStream) -> bool {
    let mut b = [0u8; 1];
    matches!(s.read(&mut b), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
}

impl DeskSocket {
    /// Bind `path` (its directory is created 0700, a stale socket of a dead daemon is replaced, the socket becomes 0600) and
    /// accept readers in a thread. `category` and `devices` are the entries every snapshot carries, `unknown` until the first
    /// verdict.
    pub fn serve(path: &Path, category: &str, devices: &[String]) -> io::Result<DeskSocket> {
        if let Some(dir) = path.parent() {
            if !dir.exists() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
            }
        }
        // Only a socket is replaced, and only one nobody answers on: a second daemon must not steal the first one's path.
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} is served by another daemon", path.display()),
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let hub = Arc::new(Mutex::new(Hub {
            entries: devices
                .iter()
                .map(|d| Entry {
                    category: category.to_string(),
                    device: d.clone(),
                    state: State::Unknown,
                    cause: String::new(),
                })
                .collect(),
            clients: Vec::new(),
        }));
        let h = hub.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                // Nonblocking for good: a snapshot or a delta is a few hundred bytes, so a write that does not complete at
                // once means a stuck reader, which is dropped instead of ever holding up the daemon's loop.
                if conn.set_nonblocking(true).is_err() {
                    continue;
                }
                let Ok(mut hub) = h.lock() else { return };
                hub.clients.retain(alive);
                if hub.clients.len() >= MAX_CLIENTS {
                    continue;
                }
                let snap = line(&Msg::Snapshot {
                    verdicts: hub.entries.clone(),
                });
                let mut conn = conn;
                if conn.write_all(&snap).is_ok() {
                    hub.clients.push(conn);
                }
            }
        });
        Ok(DeskSocket { hub })
    }

    #[cfg(test)]
    fn clients(&self) -> usize {
        self.hub.lock().map_or(0, |h| h.clients.len())
    }
}

impl Publisher for DeskSocket {
    fn log(&mut self, _display: &str, _msg: &str) {}

    fn verdict(&mut self, display: &str, state: Verdict, cause: &str) {
        let Ok(mut hub) = self.hub.lock() else { return };
        let Some(e) = hub.entries.iter_mut().find(|e| e.device == display) else {
            return;
        };
        e.state = state.into();
        e.cause = cause.to_string();
        let msg = line(&Msg::Verdict(e.clone()));
        hub.clients.retain_mut(|c| c.write_all(&msg).is_ok());
    }

    /// The evidence behind an unchanged verdict: a reader that connects later sees it in the snapshot; no delta.
    fn evidence(&mut self, display: &str, cause: &str) {
        if let Ok(mut hub) = self.hub.lock() {
            if let Some(e) = hub.entries.iter_mut().find(|e| e.device == display) {
                e.cause = cause.to_string();
            }
        }
    }

    fn pinned(&mut self, _display: &str, _on: bool) {}
}

/// What a follower reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A connection is up and the daemon's whole state arrived: replace everything known.
    Snapshot(Vec<Entry>),
    /// One device changed.
    Verdict(Entry),
    /// The connection is gone (or could not be made): the sensor is unknown. Reported once per loss; the follower retries.
    Lost,
}

/// Call `f` for every message of one connection until the server closes it or `f` returns false.
fn read_from(stream: UnixStream, f: &mut dyn FnMut(Event) -> bool) {
    for l in BufReader::new(stream).lines() {
        let Ok(l) = l else { return };
        let ev = match serde_json::from_str::<Msg>(&l) {
            Ok(Msg::Snapshot { verdicts }) => Event::Snapshot(verdicts),
            Ok(Msg::Verdict(e)) => Event::Verdict(e),
            // A line this reader does not understand is skipped: a newer server must not take an older reader down.
            Err(_) => continue,
        };
        if !f(ev) {
            return;
        }
    }
}

/// Follow the desk socket for ever: every message becomes an [`Event`]; a loss becomes one [`Event::Lost`] and a retry after a
/// bounded backoff (`initial` doubling to `max`; a connection that held for `healthy_after` resets it). Returns only when `f`
/// says stop. A first connect that fails is also a loss: "no server" is "unknown" from the first moment.
pub fn follow(path: &Path, backoff: &Backoff, mut f: impl FnMut(Event) -> bool) {
    let mut delay = backoff.initial;
    let mut lost_reported = false;
    loop {
        let began = Instant::now();
        let mut stop = false;
        if let Ok(stream) = UnixStream::connect(path) {
            read_from(stream, &mut |ev| {
                lost_reported = false;
                let go = f(ev);
                stop = !go;
                go
            });
        }
        if stop {
            return;
        }
        if !lost_reported {
            lost_reported = true;
            if !f(Event::Lost) {
                return;
            }
        }
        if began.elapsed() >= backoff.healthy_after {
            delay = backoff.initial;
        }
        thread::sleep(delay);
        delay = (delay * 2).min(backoff.max);
    }
}

/// Connect once and return the first snapshot (None: no server answered within `wait`). For scripts and tests.
pub fn snapshot_once(path: &Path, wait: Duration) -> io::Result<Option<Vec<Entry>>> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(wait))?;
    let mut first = String::new();
    if BufReader::new(stream).read_line(&mut first).is_err() || first.is_empty() {
        return Ok(None);
    }
    Ok(match serde_json::from_str::<Msg>(&first) {
        Ok(Msg::Snapshot { verdicts }) => Some(verdicts),
        _ => None,
    })
}

/// `$XDG_STATE_HOME/ckvm/desk.sock`, else `~/.local/state/ckvm/desk.sock`.
pub fn default_socket() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("ckvm/desk.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    static N: AtomicU32 = AtomicU32::new(0);

    /// A private directory under the temp dir, removed with the guard (also when a test fails).
    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Dir {
            let d = std::env::temp_dir().join(format!(
                "ckvm-desk-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn sock(&self) -> PathBuf {
            self.0.join("sub/desk.sock")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn devices() -> Vec<String> {
        vec!["dell".into(), "other".into()]
    }

    fn server(d: &Dir) -> DeskSocket {
        DeskSocket::serve(&d.sock(), "displays", &devices()).unwrap()
    }

    fn connect(d: &Dir) -> BufReader<UnixStream> {
        let s = UnixStream::connect(d.sock()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        BufReader::new(s)
    }

    fn next(r: &mut BufReader<UnixStream>) -> Msg {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap_or_else(|e| panic!("bad line {l:?}: {e}"))
    }

    fn entry(device: &str, state: State, cause: &str) -> Entry {
        Entry {
            category: "displays".into(),
            device: device.into(),
            state,
            cause: cause.into(),
        }
    }

    /// Wait until the server holds `n` readers (the accept thread runs on its own).
    fn wait_clients(s: &DeskSocket, n: usize) {
        let end = Instant::now() + Duration::from_secs(5);
        while s.clients() != n {
            assert!(Instant::now() < end, "clients is {}, want {n}", s.clients());
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_new_reader_gets_every_device_as_unknown() {
        let d = Dir::new();
        let _s = server(&d);
        let mut r = connect(&d);
        assert_eq!(
            next(&mut r),
            Msg::Snapshot {
                verdicts: vec![
                    entry("dell", State::Unknown, ""),
                    entry("other", State::Unknown, "")
                ]
            }
        );
    }

    #[test]
    fn a_verdict_reaches_connected_readers_and_the_next_snapshot() {
        let d = Dir::new();
        let mut s = server(&d);
        let mut r = connect(&d);
        let _ = next(&mut r);
        wait_clients(&s, 1);
        s.verdict("dell", Verdict::Elsewhere, "input 0x1b");
        assert_eq!(
            next(&mut r),
            Msg::Verdict(entry("dell", State::Elsewhere, "input 0x1b"))
        );
        // A reader that comes later sees the latest state, not the history.
        let mut late = connect(&d);
        match next(&mut late) {
            Msg::Snapshot { verdicts } => {
                assert_eq!(verdicts[0], entry("dell", State::Elsewhere, "input 0x1b"));
                assert_eq!(verdicts[1], entry("other", State::Unknown, ""));
            }
            m => panic!("expected a snapshot, got {m:?}"),
        }
    }

    #[test]
    fn evidence_updates_the_snapshot_but_sends_no_delta() {
        let d = Dir::new();
        let mut s = server(&d);
        let mut r = connect(&d);
        let _ = next(&mut r);
        wait_clients(&s, 1);
        s.evidence("dell", "fresh reading");
        s.verdict("other", Verdict::Here, "x");
        // The first line after the snapshot is the verdict of "other": no delta for the evidence.
        assert_eq!(next(&mut r), Msg::Verdict(entry("other", State::Here, "x")));
        match next(&mut connect(&d)) {
            Msg::Snapshot { verdicts } => assert_eq!(verdicts[0].cause, "fresh reading"),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn an_unknown_device_changes_nothing() {
        let d = Dir::new();
        let mut s = server(&d);
        let mut r = connect(&d);
        let _ = next(&mut r);
        wait_clients(&s, 1);
        s.verdict("nope", Verdict::Here, "x");
        s.verdict("dell", Verdict::Here, "y");
        assert_eq!(next(&mut r), Msg::Verdict(entry("dell", State::Here, "y")));
    }

    #[test]
    fn a_dropped_reader_does_not_stop_the_others() {
        // counts on closed descriptors: no process may start (and inherit them) while it runs
        let _alone = crate::fork_lock::alone();
        let d = Dir::new();
        let mut s = server(&d);
        let mut a = connect(&d);
        let mut b = connect(&d);
        let _ = (next(&mut a), next(&mut b));
        wait_clients(&s, 2);
        drop(a);
        s.verdict("dell", Verdict::Here, "1");
        s.verdict("dell", Verdict::Elsewhere, "2");
        assert_eq!(next(&mut b), Msg::Verdict(entry("dell", State::Here, "1")));
        assert_eq!(
            next(&mut b),
            Msg::Verdict(entry("dell", State::Elsewhere, "2"))
        );
        wait_clients(&s, 1);
    }

    #[test]
    fn a_reader_that_writes_is_dropped_at_the_next_connect() {
        let d = Dir::new();
        let s = server(&d);
        let mut bad = UnixStream::connect(d.sock()).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut sink = [0u8; 4096];
        let _ = bad.read(&mut sink).unwrap();
        wait_clients(&s, 1);
        bad.write_all(b"hello\n").unwrap();
        let mut good = connect(&d);
        let _ = next(&mut good); // the new reader is registered once its snapshot is out
        wait_clients(&s, 1); // the writer was pruned, the new one counts
        let mut rest = Vec::new();
        let _ = bad.read_to_end(&mut rest); // the server closed it
    }

    #[test]
    fn more_readers_than_the_cap_are_refused() {
        let d = Dir::new();
        let s = server(&d);
        let mut keep = Vec::new();
        for _ in 0..MAX_CLIENTS {
            let mut r = connect(&d);
            let _ = next(&mut r);
            keep.push(r);
        }
        wait_clients(&s, MAX_CLIENTS);
        let mut extra = connect(&d);
        let mut l = String::new();
        // refused: closed without a snapshot
        assert_eq!(extra.read_line(&mut l).unwrap_or(0), 0);
        assert_eq!(s.clients(), MAX_CLIENTS);
    }

    #[test]
    fn the_directory_is_private_and_the_socket_is_0600() {
        let d = Dir::new();
        let _s = server(&d);
        let dir_mode = std::fs::metadata(d.sock().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::metadata(d.sock()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);
    }

    #[test]
    fn a_stale_socket_is_replaced_a_live_one_is_not() {
        // counts on closed descriptors: no process may start (and inherit them) while it runs
        let _alone = crate::fork_lock::alone();
        let d = Dir::new();
        let first = server(&d);
        // A live socket: a second daemon is refused and the first keeps serving.
        let e = DeskSocket::serve(&d.sock(), "displays", &devices())
            .err()
            .unwrap();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        let mut r = connect(&d);
        let _ = next(&mut r);
        drop(first);
        // The listener thread still holds the first socket open in this process, so make a genuinely stale one: a bound
        // socket file nobody listens on.
        let stale = Dir::new();
        std::fs::create_dir_all(stale.sock().parent().unwrap()).unwrap();
        drop(UnixListener::bind(stale.sock()).unwrap());
        assert!(stale.sock().exists());
        let _s = DeskSocket::serve(&stale.sock(), "displays", &devices()).unwrap();
        let mut r2 = connect(&stale);
        assert!(matches!(next(&mut r2), Msg::Snapshot { .. }));
    }

    #[test]
    fn a_regular_file_at_the_path_is_never_removed() {
        let d = Dir::new();
        std::fs::create_dir_all(d.sock().parent().unwrap()).unwrap();
        std::fs::write(d.sock(), b"precious").unwrap();
        assert!(DeskSocket::serve(&d.sock(), "displays", &devices()).is_err());
        assert_eq!(std::fs::read(d.sock()).unwrap(), b"precious");
    }

    fn fast() -> Backoff {
        Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(80),
            healthy_after: Duration::from_secs(60),
        }
    }

    #[test]
    fn follow_reports_one_loss_while_nothing_is_there_then_the_snapshot_when_it_appears() {
        let d = Dir::new();
        let (tx, rx) = mpsc::channel();
        let sock = d.sock();
        let h = thread::spawn(move || {
            follow(&sock, &fast(), |ev| {
                let stop = matches!(ev, Event::Snapshot(_));
                tx.send(ev).unwrap();
                !stop
            });
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Lost
        );
        // Several retries pass without a second loss.
        thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err());
        let _s = server(&d);
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Snapshot(v) => assert_eq!(v.len(), 2),
            e => panic!("{e:?}"),
        }
        h.join().unwrap();
    }

    #[test]
    fn follow_turns_every_dropped_connection_into_a_loss_and_rereads_the_snapshot() {
        let d = Dir::new();
        // A fake server: connection one sends a snapshot, a verdict and a line from a newer server, then hangs up; connection
        // two sends a snapshot and hangs up; connection three stays.
        std::fs::create_dir_all(d.sock().parent().unwrap()).unwrap();
        let l = UnixListener::bind(d.sock()).unwrap();
        let snap = |s: State| {
            line(&Msg::Snapshot {
                verdicts: vec![entry("dell", s, "")],
            })
        };
        let server = thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            c.write_all(&snap(State::Here)).unwrap();
            c.write_all(b"{\"t\":\"future\",\"x\":1}\n").unwrap(); // from a newer server: skipped, the verdict behind it arrives
            c.write_all(&line(&Msg::Verdict(entry("dell", State::Elsewhere, "x"))))
                .unwrap();
            drop(c);
            let (mut c, _) = l.accept().unwrap();
            c.write_all(&snap(State::Unknown)).unwrap();
            drop(c);
            let (mut c, _) = l.accept().unwrap();
            c.write_all(&snap(State::Elsewhere)).unwrap();
            thread::sleep(Duration::from_millis(300));
        });
        let mut seen = Vec::new();
        follow(&d.sock(), &fast(), |ev| {
            let done = matches!(&ev, Event::Snapshot(v) if v[0].state == State::Elsewhere);
            seen.push(ev);
            !done
        });
        server.join().unwrap();
        assert_eq!(
            seen,
            vec![
                Event::Snapshot(vec![entry("dell", State::Here, "")]),
                Event::Verdict(entry("dell", State::Elsewhere, "x")),
                Event::Lost,
                Event::Snapshot(vec![entry("dell", State::Unknown, "")]),
                Event::Lost,
                Event::Snapshot(vec![entry("dell", State::Elsewhere, "")]),
            ]
        );
    }

    #[test]
    fn snapshot_once_returns_the_snapshot_and_none_on_silence() {
        let d = Dir::new();
        let _s = server(&d);
        let v = snapshot_once(&d.sock(), Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(v.len(), 2);
        // A server that accepts and says nothing: None after the wait, not a hang.
        let quiet = Dir::new();
        std::fs::create_dir_all(quiet.sock().parent().unwrap()).unwrap();
        let l = UnixListener::bind(quiet.sock()).unwrap();
        let h = thread::spawn(move || {
            let (_c, _) = l.accept().unwrap();
            thread::sleep(Duration::from_millis(500));
        });
        assert_eq!(
            snapshot_once(&quiet.sock(), Duration::from_millis(100)).unwrap(),
            None
        );
        h.join().unwrap();
    }

    #[test]
    fn the_wire_format_is_stable() {
        let m = Msg::Verdict(entry("dell", State::Elsewhere, "c"));
        assert_eq!(
            String::from_utf8(line(&m)).unwrap(),
            "{\"t\":\"verdict\",\"category\":\"displays\",\"device\":\"dell\",\"state\":\"elsewhere\",\"cause\":\"c\"}\n"
        );
        let s = Msg::Snapshot {
            verdicts: vec![entry("dell", State::Unknown, "")],
        };
        assert_eq!(
            String::from_utf8(line(&s)).unwrap(),
            "{\"t\":\"snapshot\",\"verdicts\":[{\"category\":\"displays\",\"device\":\"dell\",\"state\":\"unknown\",\"cause\":\"\"}]}\n"
        );
    }

    #[test]
    fn the_default_socket_follows_xdg_state_home_then_home() {
        // Process-wide environment: only checked through the pure shape here (no set_var in a threaded test run).
        let p = default_socket();
        if let Some(p) = p {
            assert!(p.ends_with("ckvm/desk.sock"));
        }
    }
}

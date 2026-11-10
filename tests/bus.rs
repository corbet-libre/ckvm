//! End to end on a private session bus (skipped when `dbus-daemon` is missing): a fake cddc, the real
//! cddc client and signal watcher, the real service loop and bus face; the compositor is a fake that
//! records what it was told. No real display, no real compositor.

use ckvm::cddc::{spawn_signals, CddcClient};
use ckvm::dbus::{DbusPublisher, NAME, PATH};
use ckvm::desk::{follow, DeskSocket, Event, State};
use ckvm::dock::Backoff;
use ckvm::engine::{CompError, Compositor, Displays, Dock, Marker, OutputsView, Rules, Target};
use ckvm::service::{run, Driver, Fanout, Msg, Publisher, Settings};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::object_server::SignalEmitter;

struct FakeCddc {
    value: Arc<Mutex<Option<u32>>>,
}

#[zbus::interface(name = "ch.corbet.Cddc1")]
impl FakeCddc {
    fn read(&self, _display: String) -> (bool, u32) {
        match *self.value.lock().unwrap() {
            Some(n) => (true, n),
            None => (false, 0),
        }
    }
    #[zbus(signal)]
    async fn input_changed(
        emitter: &SignalEmitter<'_>,
        id: &str,
        input: u32,
        readable: bool,
        cause: &str,
    ) -> zbus::Result<()>;
}

struct Comp {
    active: Arc<AtomicBool>,
    cmds: Arc<Mutex<Vec<bool>>>,
}
impl Compositor for Comp {
    fn outputs(&self) -> Result<OutputsView, CompError> {
        Ok(OutputsView {
            target: if self.active.load(Ordering::SeqCst) {
                Target::Active
            } else {
                Target::Inactive
            },
            others: 1,
        })
    }
    fn set_enabled(&self, on: bool) -> Result<(), CompError> {
        self.active.store(on, Ordering::SeqCst);
        self.cmds.lock().unwrap().push(on);
        Ok(())
    }
}
struct NoDock;
impl Dock for NoDock {
    fn present(&self) -> bool {
        false
    }
}
struct Mark(Arc<AtomicBool>);
impl Marker for Mark {
    fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn set(&self, on: bool) {
        self.0.store(on, Ordering::SeqCst)
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!("timed out waiting for: {what}");
}

#[test]
fn a_foreign_input_takes_the_output_away_and_the_own_input_gives_it_back() {
    let Ok(mut bus) = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("dbus-daemon is not available: skipped");
        return;
    };
    let mut address = String::new();
    BufReader::new(bus.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", address.trim());

    // the fake cddc, on its own connection, owning the real name
    let value = Arc::new(Mutex::new(Some(0x1b_u32)));
    let cddc_conn = zbus::blocking::connection::Builder::session()
        .unwrap()
        .name("ch.corbet.Cddc1")
        .unwrap()
        .serve_at(
            "/ch/corbet/Cddc1",
            FakeCddc {
                value: value.clone(),
            },
        )
        .unwrap()
        .build()
        .unwrap();
    let announce = |n: u32| {
        let iface = cddc_conn
            .object_server()
            .interface::<_, FakeCddc>("/ch/corbet/Cddc1")
            .unwrap();
        zbus::block_on(FakeCddc::input_changed(
            iface.signal_emitter(),
            "dell-u4323qe",
            n,
            true,
            "udev",
        ))
        .unwrap();
    };

    let active = Arc::new(AtomicBool::new(true));
    let cmds = Arc::new(Mutex::new(Vec::new()));
    let marker = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Msg>();
    let (a2, c2, m2, tx2) = (active.clone(), cmds.clone(), marker.clone(), tx.clone());
    let desk_dir = std::env::temp_dir().join(format!("ckvm-bus-test-{}", std::process::id()));
    let desk_sock = desk_dir.join("ckvm/desk.sock");
    let sock2 = desk_sock.clone();
    let daemon = thread::spawn(move || {
        // The bus face and the desk socket together, as the daemon composes them.
        let dbus = DbusPublisher::serve(tx2, &["dell".to_string()]).expect("serve");
        let desk = DeskSocket::serve(&sock2, "displays", &["dell".to_string()]).expect("desk");
        let sinks: Vec<Box<dyn Publisher>> = vec![Box::new(dbus), Box::new(desk)];
        let mut publisher = Fanout(sinks);
        let mut drivers = vec![Driver {
            id: "dell".into(),
            engine: Displays::new(Rules {
                foreign: vec![0x12],
                confirm: Duration::from_millis(150),
                giveup: Duration::from_secs(5),
                hold: Duration::from_secs(60),
                dry_run: false,
            }),
            sensor: Box::new(CddcClient::connect("dell-u4323qe").expect("client")),
            comp: Some(Box::new(Comp {
                active: a2,
                cmds: c2,
            })),
            dock: Box::new(NoDock),
            marker: Box::new(Mark(m2)),
        }];
        run(
            rx,
            &mut drivers,
            &mut publisher,
            Settings {
                debounce: Duration::from_millis(40),
                settle: Duration::from_millis(300),
            },
        );
    });
    let _signals = spawn_signals("dell-u4323qe".into(), tx.clone());

    let client = zbus::blocking::Connection::session().unwrap();
    let proxy = zbus::blocking::Proxy::new(&client, NAME, PATH, NAME).unwrap();
    let verdict = || -> String {
        proxy
            .call::<_, _, Vec<(String, String, String)>>("Verdicts", &())
            .map(|v| v[0].2.clone())
            .unwrap_or_default()
    };

    wait_until("the start verdict (the display shows this machine)", || {
        verdict() == "here"
    });

    // a reader of the desk socket (the archlxc container's side): the snapshot already says "here"
    let (evtx, evrx) = mpsc::channel();
    let follower_sock = desk_sock.clone();
    let _follower = thread::spawn(move || {
        follow(
            &follower_sock,
            &Backoff {
                initial: Duration::from_millis(30),
                max: Duration::from_millis(100),
                healthy_after: Duration::from_secs(60),
            },
            |ev| evtx.send(ev).is_ok(),
        );
    });
    let next_event = |what: &str| -> Event {
        evrx.recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("no desk event: {what}"))
    };
    // the reader may start before the socket exists: skip losses until the snapshot
    let snap = loop {
        match next_event("snapshot") {
            Event::Lost => continue,
            e => break e,
        }
    };
    match snap {
        Event::Snapshot(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].device, "dell");
            assert_eq!(v[0].state, State::Here);
        }
        e => panic!("expected the snapshot first, got {e:?}"),
    }
    assert_eq!(
        proxy
            .call::<_, _, Vec<(String, String, String)>>("Verdicts", &())
            .unwrap(),
        vec![(
            "displays".to_string(),
            "dell".to_string(),
            "here".to_string()
        )]
    );

    // the KVM moves away: cddc says so, ckvm confirms and takes the output away
    *value.lock().unwrap() = Some(0x12);
    announce(0x12);
    wait_until("elsewhere", || verdict() == "elsewhere");
    match next_event("the delta for elsewhere") {
        Event::Verdict(e) => assert_eq!((e.device.as_str(), e.state), ("dell", State::Elsewhere)),
        e => panic!("{e:?}"),
    }
    wait_until("the output disabled", || !active.load(Ordering::SeqCst));
    assert_eq!(*cmds.lock().unwrap(), vec![false]);
    assert!(marker.load(Ordering::SeqCst));

    // and back
    *value.lock().unwrap() = Some(0x1b);
    announce(0x1b);
    wait_until("here again", || verdict() == "here");
    match next_event("the delta for here") {
        Event::Verdict(e) => assert_eq!((e.device.as_str(), e.state), ("dell", State::Here)),
        e => panic!("{e:?}"),
    }
    wait_until("the output enabled", || active.load(Ordering::SeqCst));
    assert_eq!(*cmds.lock().unwrap(), vec![false, true]);

    // explain, and the human's pin: with the pin on, a foreign input changes nothing
    let why: String = proxy.call("Explain", &("dell",)).unwrap();
    assert!(why.contains("here"), "{why}");
    assert!(
        proxy.call::<_, _, ()>("Pin", &("dell", "maybe")).is_err(),
        "only on|auto"
    );
    assert!(
        proxy.call::<_, _, ()>("Pin", &("nope", "on")).is_err(),
        "an unknown device is an error"
    );
    proxy.call::<_, _, ()>("Pin", &("dell", "on")).unwrap();
    *value.lock().unwrap() = Some(0x12);
    announce(0x12);
    wait_until("elsewhere while pinned", || verdict() == "elsewhere");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        *cmds.lock().unwrap(),
        vec![false, true],
        "pinned: no disable"
    );
    let why: String = proxy.call("Explain", &("dell",)).unwrap();
    assert!(why.contains("PINNED"), "{why}");

    tx.send(Msg::Shutdown).unwrap();
    daemon.join().unwrap();
    let _ = bus.kill();
    let _ = bus.wait();
    let _ = std::fs::remove_dir_all(&desk_dir);
}

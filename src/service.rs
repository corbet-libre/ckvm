//! The daemon's loop: events in, effects out. Time moves only on events and on the drivers' one-shot
//! deadlines (the confirmation read, the give-up); an event burst (a dock enumerating is dozens of udev
//! events) becomes one evaluation.

use crate::engine::{Compositor, Displays, Dock, Effect, Env, Marker, Sensor, Verdict};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Start,
    /// cddc published a change of what the display shows.
    Cddc,
    /// The dock's USB devices arrived or left.
    Dock,
    /// The compositor's outputs changed (a reload re-applies every output block).
    Output,
    SensorRestart,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::Start => "start",
            Cause::Cddc => "cddc",
            Cause::Dock => "dock",
            Cause::Output => "output",
            Cause::SensorRestart => "sensor-restart",
        }
    }
}

pub enum Msg {
    Event(Cause),
    /// The human's pin (`on`) or its removal (`auto`) for one display.
    Pin {
        display: String,
        on: bool,
    },
    Shutdown,
}

/// Where effects go (the journal and D-Bus in the daemon, a vector in tests).
pub trait Publisher {
    fn log(&mut self, display: &str, msg: &str);
    fn verdict(&mut self, display: &str, state: Verdict, cause: &str);
    /// The evidence behind an unchanged verdict changed: for `Explain` only, no signal.
    fn evidence(&mut self, display: &str, cause: &str);
    fn pinned(&mut self, display: &str, on: bool);
}

/// Every effect to every publisher, in order (the bus and the desk socket).
pub struct Fanout(pub Vec<Box<dyn Publisher>>);

impl Publisher for Fanout {
    fn log(&mut self, display: &str, msg: &str) {
        self.0.iter_mut().for_each(|p| p.log(display, msg));
    }
    fn verdict(&mut self, display: &str, state: Verdict, cause: &str) {
        self.0
            .iter_mut()
            .for_each(|p| p.verdict(display, state, cause));
    }
    fn evidence(&mut self, display: &str, cause: &str) {
        self.0.iter_mut().for_each(|p| p.evidence(display, cause));
    }
    fn pinned(&mut self, display: &str, on: bool) {
        self.0.iter_mut().for_each(|p| p.pinned(display, on));
    }
}

pub struct Driver {
    pub id: String,
    pub engine: Displays,
    pub sensor: Box<dyn Sensor>,
    /// None: the actuator is `none`.
    pub comp: Option<Box<dyn Compositor>>,
    pub dock: Box<dyn Dock>,
    pub marker: Box<dyn Marker>,
}

/// The marker is a file in a tmpfs directory: it survives a restart of the daemon, not of the session.
pub struct FileMarker(pub PathBuf);

impl Marker for FileMarker {
    fn is_set(&self) -> bool {
        self.0.exists()
    }
    fn set(&self, on: bool) {
        if on {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&self.0, b"");
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub debounce: Duration,
    pub settle: Duration,
}

fn deliver(id: &str, fx: Vec<Effect>, publisher: &mut dyn Publisher) {
    for e in fx {
        match e {
            Effect::Log(m) => publisher.log(id, &m),
            Effect::Verdict { state, cause } => publisher.verdict(id, state, &cause),
            Effect::Evidence(cause) => publisher.evidence(id, &cause),
        }
    }
}

fn check(d: &mut Driver, now: Instant, publisher: &mut dyn Publisher) {
    let Driver {
        id,
        engine,
        sensor,
        comp,
        dock,
        marker,
    } = d;
    let env = Env {
        now,
        sensor: &**sensor,
        comp: comp.as_deref(),
        dock: &**dock,
        marker: &**marker,
    };
    let fx = engine.check(&env);
    deliver(id, fx, publisher);
}

fn deadline(d: &mut Driver, now: Instant, publisher: &mut dyn Publisher) {
    let Driver {
        id,
        engine,
        sensor,
        comp,
        dock,
        marker,
    } = d;
    let env = Env {
        now,
        sensor: &**sensor,
        comp: comp.as_deref(),
        dock: &**dock,
        marker: &**marker,
    };
    let fx = engine.on_deadline(&env);
    deliver(id, fx, publisher);
}

pub fn run(
    rx: Receiver<Msg>,
    drivers: &mut [Driver],
    publisher: &mut dyn Publisher,
    settings: Settings,
) {
    for d in drivers.iter_mut() {
        check(d, Instant::now(), publisher);
    }
    let mut burst: Option<(Instant, Instant)> = None; // (first event, evaluate at)
    loop {
        let wake = [
            burst.map(|b| b.1),
            drivers
                .iter()
                .filter_map(|d| d.engine.next_deadline())
                .min(),
        ]
        .into_iter()
        .flatten()
        .min();
        let msg = match wake {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            },
        };
        let now = Instant::now();
        match msg {
            Some(Msg::Shutdown) => return,
            Some(Msg::Event(_)) => {
                let first = burst.map_or(now, |b| b.0);
                burst = Some((
                    first,
                    (now + settings.debounce).min(first + settings.settle),
                ));
            }
            Some(Msg::Pin { display, on }) => {
                if let Some(d) = drivers.iter_mut().find(|d| d.id == display) {
                    d.engine.set_pin(on);
                    publisher.pinned(&display, on);
                    check(d, now, publisher);
                }
            }
            None => {}
        }
        let now = Instant::now();
        if burst.is_some_and(|(_, at)| now >= at) {
            burst = None;
            for d in drivers.iter_mut() {
                check(d, now, publisher);
            }
        }
        for d in drivers.iter_mut() {
            if d.engine.next_deadline().is_some_and(|t| t <= now) {
                deadline(d, now, publisher);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fakes::{Comp, Sens, D, M};
    use crate::engine::{Reading, Rules, Target};
    use std::cell::Cell;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[derive(Default, Clone)]
    struct Log(Arc<Mutex<Vec<String>>>);
    impl Publisher for Log {
        fn log(&mut self, _d: &str, m: &str) {
            self.0.lock().unwrap().push(format!("log: {m}"));
        }
        fn verdict(&mut self, _d: &str, s: Verdict, c: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("verdict {}: {c}", s.as_str()));
        }
        fn evidence(&mut self, _d: &str, c: &str) {
            self.0.lock().unwrap().push(format!("evidence: {c}"));
        }
        fn pinned(&mut self, _d: &str, on: bool) {
            self.0.lock().unwrap().push(format!("pinned {on}"));
        }
    }

    fn rules() -> Rules {
        Rules {
            foreign: vec![0x12],
            confirm: Duration::from_millis(80),
            giveup: Duration::from_millis(300),
            hold: Duration::from_secs(60),
            dry_run: false,
        }
    }

    const FAST: Settings = Settings {
        debounce: Duration::from_millis(30),
        settle: Duration::from_millis(300),
    };

    type Started = (
        mpsc::Sender<Msg>,
        Log,
        Arc<Mutex<Vec<bool>>>,
        thread::JoinHandle<()>,
    );

    /// The whole thing runs in a thread because the fakes are not Send; `cmds` comes back through an Arc.
    fn start(readings: &'static [Reading]) -> Started {
        let (tx, rx) = mpsc::channel();
        let log = Log::default();
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let (l2, c2) = (log.clone(), cmds.clone());
        let h = thread::spawn(move || {
            let comp = Comp::new(Target::Active, 1);
            let sens = Sens::new(readings);
            struct Mirror<'a>(&'a Comp, Arc<Mutex<Vec<bool>>>);
            impl Compositor for Mirror<'_> {
                fn outputs(&self) -> Result<crate::engine::OutputsView, crate::engine::CompError> {
                    self.0.outputs()
                }
                fn set_enabled(&self, on: bool) -> Result<(), crate::engine::CompError> {
                    self.0.set_enabled(on)?;
                    self.1.lock().unwrap().push(on);
                    Ok(())
                }
            }
            let comp = Box::leak(Box::new(comp));
            let mut drivers = vec![Driver {
                id: "dell".into(),
                engine: Displays::new(rules()),
                sensor: Box::new(sens),
                comp: Some(Box::new(Mirror(comp, c2))),
                dock: Box::new(D(Cell::new(false))),
                marker: Box::new(M(Cell::new(false))),
            }];
            let mut l = l2;
            run(rx, &mut drivers, &mut l, FAST);
        });
        (tx, log, cmds, h)
    }

    fn pause(ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }

    #[test]
    fn a_foreign_reading_is_confirmed_by_a_deadline_and_then_acted_on() {
        static R: [Reading; 2] = [Reading::Input(0x12), Reading::Input(0x12)];
        let (tx, log, cmds, h) = start(&R);
        pause(400);
        tx.send(Msg::Shutdown).unwrap();
        h.join().unwrap();
        assert_eq!(*cmds.lock().unwrap(), vec![false]);
        let l = log.0.lock().unwrap();
        assert!(l.iter().any(|m| m.starts_with("verdict elsewhere")));
    }

    #[test]
    fn a_burst_of_events_is_one_evaluation_and_nothing_wakes_the_loop_without_an_event() {
        static R: [Reading; 1] = [Reading::Input(0x1b)];
        let (tx, log, _cmds, h) = start(&R);
        pause(200);
        for _ in 0..40 {
            tx.send(Msg::Event(Cause::Dock)).unwrap();
        }
        pause(300);
        tx.send(Msg::Shutdown).unwrap();
        h.join().unwrap();
        // start: here. The burst re-reads the same value: no second verdict, no log, no change.
        let l = log.0.lock().unwrap();
        assert_eq!(l.iter().filter(|m| m.starts_with("verdict")).count(), 1);
    }

    #[test]
    fn a_burst_of_events_costs_one_reading() {
        use crate::engine::Reading as R;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counting(Arc<AtomicUsize>);
        impl Sensor for Counting {
            fn read(&self) -> R {
                self.0.fetch_add(1, Ordering::SeqCst);
                R::Input(0x1b)
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let r2 = reads.clone();
        let h = thread::spawn(move || {
            let mut drivers = vec![Driver {
                id: "dell".into(),
                engine: Displays::new(rules()),
                sensor: Box::new(Counting(r2)),
                comp: None,
                dock: Box::new(D(Cell::new(false))),
                marker: Box::new(M(Cell::new(false))),
            }];
            let mut l = Log::default();
            run(rx, &mut drivers, &mut l, FAST);
        });
        pause(150);
        assert_eq!(reads.load(Ordering::SeqCst), 1, "the start read");
        for _ in 0..40 {
            tx.send(Msg::Event(Cause::Dock)).unwrap();
        }
        pause(350);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "forty events, one more reading"
        );
        pause(300);
        assert_eq!(reads.load(Ordering::SeqCst), 2, "no event, no reading");
        tx.send(Msg::Shutdown).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn a_pin_switches_the_output_back_on_and_is_reported() {
        static R: [Reading; 2] = [Reading::Input(0x12), Reading::Input(0x12)];
        let (tx, log, cmds, h) = start(&R);
        pause(400);
        tx.send(Msg::Pin {
            display: "dell".into(),
            on: true,
        })
        .unwrap();
        pause(100);
        tx.send(Msg::Shutdown).unwrap();
        h.join().unwrap();
        assert_eq!(*cmds.lock().unwrap(), vec![false, true]);
        assert!(log.0.lock().unwrap().iter().any(|m| m == "pinned true"));
    }

    #[test]
    fn the_file_marker_round_trips() {
        let dir = std::env::temp_dir().join(format!("ckvm-test-{}-marker", std::process::id()));
        let m = FileMarker(dir.join("sub/dell.owned"));
        assert!(!m.is_set());
        m.set(true);
        assert!(m.is_set());
        m.set(false);
        assert!(!m.is_set());
        let _ = std::fs::remove_dir(dir.join("sub"));
        let _ = std::fs::remove_dir(&dir);
    }
}

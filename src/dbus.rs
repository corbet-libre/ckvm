//! The session-bus face of ckvm: `ch.corbet.Ckvm1` at `/ch/corbet/Ckvm1`.
//!
//! * `Verdicts() -> a(sss)`: category, device, state (`here`, `elsewhere`, `unknown`), about THIS machine only;
//! * `Explain(s device) -> s`: the last cause, whether the human pinned it;
//! * `Pin(s device, s mode)`: `on` keeps the device's output on whatever the evidence says, `auto` removes the pin
//!   (the human can always override);
//! * signal `VerdictChanged(category, device, state, cause)`.

use crate::engine::Verdict;
use crate::service::{Msg, Publisher};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use zbus::fdo;
use zbus::object_server::SignalEmitter;

pub const NAME: &str = "ch.corbet.Ckvm1";
pub const PATH: &str = "/ch/corbet/Ckvm1";
pub const CATEGORY: &str = "displays";

#[derive(Debug, Clone)]
struct Item {
    id: String,
    verdict: Option<Verdict>,
    cause: String,
    pinned: bool,
}

type Shared = Arc<Mutex<Vec<Item>>>;

pub struct Iface {
    shared: Shared,
    tx: Sender<Msg>,
}

#[zbus::interface(name = "ch.corbet.Ckvm1")]
impl Iface {
    fn verdicts(&self) -> Vec<(String, String, String)> {
        self.shared
            .lock()
            .map(|s| {
                s.iter()
                    .map(|i| {
                        (
                            CATEGORY.to_string(),
                            i.id.clone(),
                            i.verdict.map_or("unknown", Verdict::as_str).to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn explain(&self, device: String) -> fdo::Result<String> {
        let s = self
            .shared
            .lock()
            .map_err(|_| fdo::Error::Failed("poisoned".into()))?;
        let i = s
            .iter()
            .find(|i| i.id == device)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown device {device:?}")))?;
        Ok(format!(
            "{}: {} ({}){}",
            i.id,
            i.verdict.map_or("unknown", Verdict::as_str),
            if i.cause.is_empty() {
                "no evidence yet"
            } else {
                &i.cause
            },
            if i.pinned {
                "; the output is PINNED ON by the human"
            } else {
                ""
            }
        ))
    }

    fn pin(&self, device: String, mode: String) -> fdo::Result<()> {
        let on = match mode.as_str() {
            "on" => true,
            "auto" => false,
            other => {
                return Err(fdo::Error::InvalidArgs(format!(
                    "mode must be \"on\" or \"auto\", not {other:?}"
                )))
            }
        };
        if !self
            .shared
            .lock()
            .map_err(|_| fdo::Error::Failed("poisoned".into()))?
            .iter()
            .any(|i| i.id == device)
        {
            return Err(fdo::Error::InvalidArgs(format!(
                "unknown device {device:?}"
            )));
        }
        self.tx
            .send(Msg::Pin {
                display: device,
                on,
            })
            .map_err(|_| fdo::Error::Failed("the daemon loop has ended".into()))
    }

    #[zbus(signal)]
    async fn verdict_changed(
        emitter: &SignalEmitter<'_>,
        category: &str,
        device: &str,
        state: &str,
        cause: &str,
    ) -> zbus::Result<()>;
}

/// Serves the interface and publishes effects onto it (and into the journal).
pub struct DbusPublisher {
    conn: zbus::blocking::Connection,
    shared: Shared,
}

impl DbusPublisher {
    pub fn serve(tx: Sender<Msg>, devices: &[String]) -> zbus::Result<DbusPublisher> {
        let shared: Shared = Arc::new(Mutex::new(
            devices
                .iter()
                .map(|id| Item {
                    id: id.clone(),
                    verdict: None,
                    cause: String::new(),
                    pinned: false,
                })
                .collect(),
        ));
        let conn = zbus::blocking::connection::Builder::session()?
            .name(NAME)?
            .serve_at(
                PATH,
                Iface {
                    shared: shared.clone(),
                    tx,
                },
            )?
            .build()?;
        Ok(DbusPublisher { conn, shared })
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Item)) {
        if let Ok(mut s) = self.shared.lock() {
            if let Some(i) = s.iter_mut().find(|i| i.id == id) {
                f(i);
            }
        }
    }
}

impl Publisher for DbusPublisher {
    fn log(&mut self, display: &str, msg: &str) {
        eprintln!("ckvm: {display}: {msg}");
    }

    fn verdict(&mut self, display: &str, state: Verdict, cause: &str) {
        eprintln!(
            "ckvm: {display}: the display is {} this machine ({cause})",
            match state {
                Verdict::Here => "showing",
                Verdict::Elsewhere => "NOT showing",
                Verdict::Unknown => "of unknown relation to",
            }
        );
        self.update(display, |i| {
            i.verdict = Some(state);
            i.cause = cause.to_string();
        });
        let emit = || -> zbus::Result<()> {
            let iface = self.conn.object_server().interface::<_, Iface>(PATH)?;
            zbus::block_on(Iface::verdict_changed(
                iface.signal_emitter(),
                CATEGORY,
                display,
                state.as_str(),
                cause,
            ))
        };
        if let Err(e) = emit() {
            eprintln!("ckvm: could not emit VerdictChanged: {e}");
        }
    }

    fn evidence(&mut self, display: &str, cause: &str) {
        self.update(display, |i| i.cause = cause.to_string());
    }

    fn pinned(&mut self, display: &str, on: bool) {
        eprintln!(
            "ckvm: {display}: the output is {} by the human",
            if on { "pinned on" } else { "back to automatic" }
        );
        self.update(display, |i| i.pinned = on);
    }
}

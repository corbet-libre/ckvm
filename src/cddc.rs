//! cddc's bus face as a client: a fresh reading of a display (`Read`) and its `InputChanged` signals,
//! which are what makes ckvm look. If cddc is not running a read is simply `Unreadable` (the fail-safe),
//! and when cddc starts it announces its first reading, which makes ckvm look again.

use crate::engine::{Reading, Sensor};
use crate::service::{Cause, Msg};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};

pub const NAME: &str = "ch.corbet.Cddc1";
pub const PATH: &str = "/ch/corbet/Cddc1";

pub struct CddcClient {
    proxy: Proxy<'static>,
    display: String,
}

impl CddcClient {
    pub fn connect(display: &str) -> zbus::Result<CddcClient> {
        let conn = Connection::session()?;
        let proxy = Proxy::new(&conn, NAME, PATH, NAME)?;
        Ok(CddcClient {
            proxy,
            display: display.to_string(),
        })
    }
}

impl Sensor for CddcClient {
    fn read(&self) -> Reading {
        match self
            .proxy
            .call::<_, _, (bool, u32)>("Read", &(self.display.as_str(),))
        {
            Ok((true, n)) if n <= 255 => Reading::Input(n as u8),
            _ => Reading::Unreadable,
        }
    }
}

/// Every `InputChanged` of `display` is an event; a re-subscription after the bus connection was lost
/// is one more (what happened while it was gone is caught by that one re-read).
pub fn spawn_signals(display: String, tx: Sender<Msg>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut delay = Duration::from_secs(1);
        let mut first = true;
        loop {
            let mut run = || -> zbus::Result<bool> {
                let conn = Connection::session()?;
                let proxy = Proxy::new(&conn, NAME, PATH, NAME)?;
                let signals = proxy.receive_signal("InputChanged")?;
                if !first && tx.send(Msg::Event(Cause::SensorRestart)).is_err() {
                    return Ok(false);
                }
                first = false;
                for m in signals {
                    let Ok((id, _input, _readable, _cause)) =
                        m.body().deserialize::<(String, u32, bool, String)>()
                    else {
                        continue;
                    };
                    if id == display && tx.send(Msg::Event(Cause::Cddc)).is_err() {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            match run() {
                Ok(false) => return,
                Ok(true) => delay = Duration::from_secs(1),
                Err(e) => eprintln!("ckvm: no cddc signals ({e}); retrying in {delay:?}"),
            }
            thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    })
}

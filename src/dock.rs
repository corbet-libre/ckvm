//! The dock: the USB hub (and the DisplayLink adapter behind it) that follows the shared monitor's KVM.
//! Whether it is on THIS machine is read from sysfs at the moment a decision is made; udev events
//! (arriving/leaving) are what make a decision happen.

use crate::engine::Dock;
use crate::service::{Cause, Msg};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

/// `vvvv:pppp` into numbers.
pub fn parse_usb_id(id: &str) -> Option<(u16, u16)> {
    let (v, p) = id.split_once(':')?;
    if v.len() != 4 || p.len() != 4 {
        return None;
    }
    Some((
        u16::from_str_radix(v, 16).ok()?,
        u16::from_str_radix(p, 16).ok()?,
    ))
}

pub struct SysfsDock {
    pub root: PathBuf,
    pub ids: Vec<(u16, u16)>,
}

fn read_hex(path: PathBuf) -> Option<u16> {
    u16::from_str_radix(std::fs::read_to_string(path).ok()?.trim(), 16).ok()
}

impl Dock for SysfsDock {
    fn present(&self) -> bool {
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return false;
        };
        rd.flatten().any(|e| {
            let p = e.path();
            match (read_hex(p.join("idVendor")), read_hex(p.join("idProduct"))) {
                (Some(v), Some(d)) => self.ids.contains(&(v, d)),
                _ => false,
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subsystem {
    Usb,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdevEvent {
    pub subsystem: Subsystem,
    pub product: Option<(u16, u16)>,
}

/// Incremental parser for `udevadm monitor --property`: a header line (`UDEV  [t] add  /path (usb)`),
/// `KEY=VALUE` lines, a blank line.
#[derive(Default)]
pub struct BlockParser {
    open: bool,
    subsystem: Option<String>,
    product: Option<String>,
}

fn is_header(line: &str) -> bool {
    let mut words = line.split_whitespace();
    matches!(words.next(), Some("UDEV" | "KERNEL"))
        && words.next().is_some_and(|w| w.starts_with('['))
}

impl BlockParser {
    pub fn push(&mut self, line: &str) -> Option<UdevEvent> {
        if is_header(line) {
            let done = self.finish();
            self.open = true;
            return done;
        }
        if line.trim().is_empty() {
            return self.finish();
        }
        if self.open {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "SUBSYSTEM" => self.subsystem = Some(v.to_string()),
                    "PRODUCT" => self.product = Some(v.to_string()),
                    _ => {}
                }
            }
        }
        None
    }

    fn finish(&mut self) -> Option<UdevEvent> {
        if !self.open {
            return None;
        }
        self.open = false;
        let subsystem = if self.subsystem.take().as_deref() == Some("usb") {
            Subsystem::Usb
        } else {
            Subsystem::Other
        };
        let product = self.product.take().and_then(|p| {
            let mut it = p.split('/');
            Some((
                u16::from_str_radix(it.next()?, 16).ok()?,
                u16::from_str_radix(it.next()?, 16).ok()?,
            ))
        });
        Some(UdevEvent { subsystem, product })
    }
}

/// A usb event of a declared dock device (any usb event when none is declared).
pub fn is_trigger(ev: &UdevEvent, ids: &[(u16, u16)]) -> bool {
    ev.subsystem == Subsystem::Usb
        && (ids.is_empty() || ev.product.is_some_and(|p| ids.contains(&p)))
}

pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    pub healthy_after: Duration,
}

impl Default for Backoff {
    fn default() -> Backoff {
        Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            healthy_after: Duration::from_secs(30),
        }
    }
}

/// Run `udevadm monitor` (usb only) for ever: a [`Cause::Dock`] event per triggering block, and a
/// [`Cause::SensorRestart`] event after every restart (what happened while it was gone is caught by that one re-read).
pub fn spawn_udev(
    bin: String,
    ids: Vec<(u16, u16)>,
    tx: Sender<Msg>,
    backoff: Backoff,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut delay = backoff.initial;
        let mut started_before = false;
        loop {
            let began = Instant::now();
            match crate::start(|| {
                Command::new(&bin)
                    .args(["monitor", "--udev", "--property", "--subsystem-match=usb"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
            }) {
                Ok(mut child) => {
                    if started_before && tx.send(Msg::Event(Cause::SensorRestart)).is_err() {
                        return;
                    }
                    started_before = true;
                    if let Some(out) = child.stdout.take() {
                        let mut parser = BlockParser::default();
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            if let Some(ev) = parser.push(&line) {
                                if is_trigger(&ev, &ids)
                                    && tx.send(Msg::Event(Cause::Dock)).is_err()
                                {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    return;
                                }
                            }
                        }
                    }
                    let _ = child.wait();
                    if began.elapsed() >= backoff.healthy_after {
                        delay = backoff.initial;
                    }
                }
                Err(e) => eprintln!("ckvm: cannot run {bin}: {e}"),
            }
            eprintln!("ckvm: the udev monitor ended; restarting in {delay:?}");
            thread::sleep(delay);
            delay = (delay * 2).min(backoff.max);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const SAMPLE: &str = "monitor will print the received events for:\nUDEV - the event which udev sends out after rule processing\n\n\
UDEV  [100.1] add      /devices/usb2/2-1 (usb)\nACTION=add\nSUBSYSTEM=usb\nPRODUCT=17e9/6000/1\n\n\
UDEV  [100.3] remove   /devices/usb2/2-3 (usb)\nACTION=remove\nSUBSYSTEM=usb\nPRODUCT=46d/c52b/2403\n\n";

    #[test]
    fn only_the_declared_dock_triggers() {
        let mut p = BlockParser::default();
        let evs: Vec<UdevEvent> = SAMPLE.lines().filter_map(|l| p.push(l)).collect();
        assert_eq!(evs.len(), 2, "the banner is not an event");
        let dock = [(0x17e9, 0x6000)];
        assert_eq!(
            evs.iter().map(|e| is_trigger(e, &dock)).collect::<Vec<_>>(),
            vec![true, false]
        );
        assert!(is_trigger(&evs[1], &[]), "none declared: every usb event");
        assert_eq!(evs[1].product, Some((0x046d, 0xc52b)), "unpadded hex");
    }

    #[test]
    fn usb_ids_parse() {
        assert_eq!(parse_usb_id("17e9:6000"), Some((0x17e9, 0x6000)));
        for bad in ["17e9", "17e:6000", "17e9:60", "zzzz:6000"] {
            assert_eq!(parse_usb_id(bad), None, "{bad}");
        }
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            if let Ok(rd) = std::fs::read_dir(&self.0) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        if let Ok(inner) = std::fs::read_dir(e.path()) {
                            for f in inner.flatten() {
                                let _ = std::fs::remove_file(f.path());
                            }
                        }
                        let _ = std::fs::remove_dir(e.path());
                    } else {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn the_dock_is_present_when_a_device_with_the_declared_ids_is_in_sysfs() {
        let root = std::env::temp_dir().join(format!("ckvm-test-{}-sysfs", std::process::id()));
        let _g = Dir(root.clone());
        std::fs::create_dir_all(root.join("3-2")).unwrap();
        std::fs::create_dir_all(root.join("usb1")).unwrap(); // a root hub without ids is fine
        std::fs::write(root.join("3-2/idVendor"), "17e9\n").unwrap();
        std::fs::write(root.join("3-2/idProduct"), "6000\n").unwrap();
        let d = SysfsDock {
            root: root.clone(),
            ids: vec![(0x17e9, 0x6000)],
        };
        assert!(d.present());
        assert!(!SysfsDock {
            root: root.clone(),
            ids: vec![(0x17e9, 0x6001)]
        }
        .present());
        assert!(!SysfsDock {
            root: root.join("missing"),
            ids: vec![(0x17e9, 0x6000)]
        }
        .present());
    }

    #[cfg(unix)]
    #[test]
    fn the_monitor_restarts_and_forces_one_reevaluation_per_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ckvm-test-{}-udev", std::process::id()));
        let _g = Dir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("udevadm");
        let alone = crate::fork_lock::alone();
        std::fs::write(
            &bin,
            format!("#!/bin/sh\nprintf '%s' '{}'\n", SAMPLE.replace('\'', "")),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(alone); // the script is closed; the monitor below may start
        let (tx, rx) = mpsc::channel();
        let _h = spawn_udev(
            bin.to_string_lossy().into_owned(),
            vec![(0x17e9, 0x6000)],
            tx,
            Backoff {
                initial: Duration::from_millis(30),
                max: Duration::from_millis(60),
                healthy_after: Duration::from_secs(60),
            },
        );
        let mut causes = Vec::new();
        while causes.len() < 3 {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Msg::Event(c)) => causes.push(c),
                _ => panic!("no event"),
            }
        }
        assert_eq!(causes, vec![Cause::Dock, Cause::SensorRestart, Cause::Dock]);
    }
}

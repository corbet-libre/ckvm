//! The compositor adapter for scroll (sway-compatible IPC), through `scrollmsg`: read the outputs,
//! switch one output on or off by IDENTITY, and watch for output events (a `reload` re-applies every
//! `output` block and would re-enable an output we hold off: the event, not a timer, repairs it).

use crate::engine::{CompError, Compositor, OutputsView, Target};
use crate::service::{Cause, Msg};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

pub struct Scroll {
    pub bin: String,
    /// "make model serial", exactly as the compositor config names the output.
    pub identity: String,
}

fn ident(o: &Value) -> String {
    let f = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    format!("{} {} {}", f("make"), f("model"), f("serial"))
}

/// The target's state and how many OTHER outputs are active, out of `get_outputs` (which lists disabled
/// outputs too, with `"active": false`).
pub fn parse_outputs(json: &str, identity: &str) -> Option<OutputsView> {
    let v: Value = serde_json::from_str(json).ok()?;
    let list = v.as_array()?;
    let active = |o: &Value| o.get("active").and_then(Value::as_bool).unwrap_or(false);
    let target = match list.iter().find(|o| ident(o) == identity) {
        None => Target::Absent,
        Some(o) if active(o) => Target::Active,
        Some(_) => Target::Inactive,
    };
    let others = list
        .iter()
        .filter(|o| active(o) && ident(o) != identity)
        .count();
    Some(OutputsView { target, others })
}

impl Compositor for Scroll {
    fn outputs(&self) -> Result<OutputsView, CompError> {
        let out = crate::start(|| {
            Command::new(&self.bin)
                .args(["-t", "get_outputs", "-r"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
        })
        .map_err(|_| CompError::Unreachable)?;
        if !out.status.success() {
            return Err(CompError::Unreachable);
        }
        parse_outputs(&String::from_utf8_lossy(&out.stdout), &self.identity)
            .ok_or(CompError::Unreachable)
    }

    /// The whole command is ONE argument: the identity holds spaces.
    fn set_enabled(&self, on: bool) -> Result<(), CompError> {
        let cmd = format!(
            "output \"{}\" {}",
            self.identity,
            if on { "enable" } else { "disable" }
        );
        let status = crate::start(|| {
            Command::new(&self.bin)
                .arg(cmd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        })
        .map_err(|_| CompError::Unreachable)?;
        if status.success() {
            Ok(())
        } else {
            Err(CompError::Refused)
        }
    }
}

/// `scrollmsg -m -r -t subscribe '["output"]'` (`-m`: without it the client exits after the FIRST event, found live on the
/// laptop 2026-11-10 as a restart after every output change), restarted with a backoff; every line is an event, every
/// restart one more (what happened while it was gone is caught by one re-read).
pub fn spawn_output_events(
    bin: String,
    tx: Sender<Msg>,
    initial: Duration,
    max: Duration,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut delay = initial;
        let mut started_before = false;
        loop {
            let began = Instant::now();
            match crate::start(|| {
                Command::new(&bin)
                    .args(["-m", "-r", "-t", "subscribe", "[\"output\"]"])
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
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            // the first line is the subscribe reply ({"success": true}), not an event
                            if line.contains("\"change\"")
                                && tx.send(Msg::Event(Cause::Output)).is_err()
                            {
                                let _ = child.kill();
                                let _ = child.wait();
                                return;
                            }
                        }
                    }
                    let _ = child.wait();
                    if began.elapsed() >= Duration::from_secs(30) {
                        delay = initial;
                    }
                }
                Err(e) => eprintln!("ckvm: cannot run {bin}: {e}"),
            }
            eprintln!("ckvm: the output event stream ended; restarting in {delay:?}");
            thread::sleep(delay);
            delay = (delay * 2).min(max);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::mpsc;

    const DELL: &str = "Dell Inc. DELL U4323QE DPMH1P3";

    fn outputs(dell: Option<bool>, edp: Option<bool>) -> String {
        let mut v = vec![];
        if let Some(a) = dell {
            v.push(format!(r#"{{"name":"DP-1","make":"Dell Inc.","model":"DELL U4323QE","serial":"DPMH1P3","active":{a}}}"#));
        }
        if let Some(a) = edp {
            v.push(format!(r#"{{"name":"eDP-1","make":"AU Optronics","model":"0x26B0","serial":"Unknown","active":{a}}}"#));
        }
        format!("[{}]", v.join(","))
    }

    #[test]
    fn the_target_and_the_other_active_outputs() {
        let p = |d, e| parse_outputs(&outputs(d, e), DELL).unwrap();
        assert_eq!(
            p(Some(true), Some(true)),
            OutputsView {
                target: Target::Active,
                others: 1
            }
        );
        assert_eq!(
            p(Some(false), Some(true)),
            OutputsView {
                target: Target::Inactive,
                others: 1
            }
        );
        assert_eq!(
            p(None, Some(true)),
            OutputsView {
                target: Target::Absent,
                others: 1
            }
        );
        assert_eq!(
            p(Some(true), Some(false)),
            OutputsView {
                target: Target::Active,
                others: 0
            },
            "a disabled internal panel is not an alternative"
        );
        assert_eq!(parse_outputs("not json", DELL), None);
        assert_eq!(parse_outputs("{}", DELL), None);
    }

    #[test]
    fn outputs_without_make_model_or_serial_do_not_break_the_parse() {
        let v = parse_outputs(r#"[{"name":"HEADLESS-1","active":true}]"#, DELL).unwrap();
        assert_eq!(
            v,
            OutputsView {
                target: Target::Absent,
                others: 1
            }
        );
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            if let Ok(rd) = std::fs::read_dir(&self.0) {
                for e in rd.flatten() {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    fn script(name: &str, body: &str) -> (Dir, String, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ckvm-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scrollmsg");
        let _alone = crate::fork_lock::alone();
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.join("cmds");
        (Dir(dir), path.to_string_lossy().into_owned(), log)
    }

    #[test]
    fn the_command_is_one_argument_naming_the_output_by_identity() {
        let (_d, bin, log) = script(
            "cmd",
            &format!(
                "[ \"$#\" -eq 1 ] || exit 9\nprintf '%s\\n' \"$1\" >> {}",
                "\"$(dirname \"$0\")/cmds\""
            ),
        );
        let s = Scroll {
            bin,
            identity: DELL.into(),
        };
        assert_eq!(s.set_enabled(false), Ok(()));
        assert_eq!(s.set_enabled(true), Ok(()));
        let got = std::fs::read_to_string(log).unwrap();
        assert_eq!(
            got,
            format!("output \"{DELL}\" disable\noutput \"{DELL}\" enable\n")
        );
    }

    #[test]
    fn a_refusing_or_missing_compositor_is_an_error_not_a_guess() {
        let (_d, bin, _l) = script("refuse", "exit 2");
        assert_eq!(
            Scroll {
                bin,
                identity: DELL.into()
            }
            .set_enabled(false),
            Err(CompError::Refused)
        );
        let (_d, bin, _l) = script("down", "exit 1");
        assert_eq!(
            Scroll {
                bin,
                identity: DELL.into()
            }
            .outputs(),
            Err(CompError::Unreachable)
        );
        assert_eq!(
            Scroll {
                bin: "/nonexistent/scrollmsg".into(),
                identity: DELL.into()
            }
            .outputs(),
            Err(CompError::Unreachable)
        );
    }

    #[test]
    fn get_outputs_runs_with_t_get_outputs_r() {
        let json = outputs(Some(false), Some(true)).replace('"', "\\\"");
        let (_d, bin, _l) = script(
            "get",
            &format!("[ \"$*\" = \"-t get_outputs -r\" ] || exit 9\necho \"{json}\""),
        );
        let v = Scroll {
            bin,
            identity: DELL.into(),
        }
        .outputs()
        .unwrap();
        assert_eq!(
            v,
            OutputsView {
                target: Target::Inactive,
                others: 1
            }
        );
    }

    #[test]
    fn output_events_become_events_and_a_restart_one_more() {
        let (_d, bin, _l) = script("sub", "[ \"$*\" = '-m -r -t subscribe [\"output\"]' ] || exit 9\necho '[{\"success\": true}]'\necho '{\"change\":\"unspecified\",\"current\":{}}'\necho '{\"change\":\"unspecified\"}'");
        let (tx, rx) = mpsc::channel();
        let _h = spawn_output_events(
            bin,
            tx,
            Duration::from_millis(30),
            Duration::from_millis(60),
        );
        let mut causes = Vec::new();
        while causes.len() < 5 {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Msg::Event(c)) => causes.push(c),
                _ => panic!("no event"),
            }
        }
        assert_eq!(
            causes,
            vec![
                Cause::Output,
                Cause::Output,
                Cause::SensorRestart,
                Cause::Output,
                Cause::Output
            ]
        );
    }
}

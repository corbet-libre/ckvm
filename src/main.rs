//! `ckvm daemon | verdicts | explain <device> | pin <device> on|auto | locate ...`, configured by `--config PATH` or
//! `$CKVM_CONFIG` (default `$XDG_CONFIG_HOME/ckvm/config.json`, then `/etc/ckvm/config.json`).
//! `--dry-run` (daemon): read everything, log what would change, change nothing.
#![forbid(unsafe_code)]

use ckvm::cddc::{spawn_signals, CddcClient};
use ckvm::config::Config;
use ckvm::dbus::{DbusPublisher, CATEGORY, NAME, PATH};
use ckvm::desk::{default_socket, follow, DeskSocket, Event, Msg as DeskMsg};
use ckvm::dock::{parse_usb_id, spawn_udev, Backoff, SysfsDock};
use ckvm::engine::{Compositor, Displays, Rules};
use ckvm::scroll::{spawn_output_events, Scroll};
use ckvm::service::{run, Driver, Fanout, FileMarker, Msg, Publisher, Settings};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

fn usage() -> ExitCode {
    eprintln!("usage: ckvm [--config PATH] [--dry-run] daemon | verdicts | explain <device> | pin <device> on|auto");
    eprintln!("       ckvm [--config PATH] locate [--usb ID|none]... [--display IDENTITY|none]... [--ssid NAME|none [--gateway-mac MAC]]");
    eprintln!("            (what-if: is a machine with THESE facts at a declared location? a class you do not name is unknown)");
    eprintln!("       ckvm desk [--socket PATH] [--once]   (follow the desk socket another daemon serves)");
    eprintln!("       ckvm --version");
    ExitCode::from(2)
}

fn config_path(explicit: Option<String>) -> PathBuf {
    if let Some(p) = explicit.or_else(|| std::env::var("CKVM_CONFIG").ok()) {
        return PathBuf::from(p);
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    {
        let p = dir.join("ckvm/config.json");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("/etc/ckvm/config.json")
}

fn client() -> zbus::Result<zbus::blocking::Proxy<'static>> {
    let conn = zbus::blocking::Connection::session()?;
    zbus::blocking::Proxy::new(&conn, NAME, PATH, NAME)
}

/// `ckvm desk [--socket PATH] [--once]`: print the stream of the desk socket as JSON lines (the wire format; a loss is
/// `{"t":"lost"}`), reconnecting with a bounded backoff. `--once`: the first snapshot, then exit.
fn desk_command(args: &[String]) -> ExitCode {
    let mut socket = None;
    let mut once = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--socket" => match it.next() {
                Some(p) => socket = Some(PathBuf::from(p)),
                None => return usage(),
            },
            "--once" => once = true,
            _ => return usage(),
        }
    }
    let Some(path) = socket.or_else(default_socket) else {
        eprintln!("ckvm: no socket path (set --socket, XDG_STATE_HOME or HOME)");
        return ExitCode::from(2);
    };
    if once {
        return match ckvm::desk::snapshot_once(&path, Duration::from_secs(5)) {
            Ok(Some(verdicts)) => {
                println!(
                    "{}",
                    serde_json::to_string(&DeskMsg::Snapshot { verdicts }).unwrap_or_default()
                );
                ExitCode::SUCCESS
            }
            Ok(None) => {
                eprintln!("ckvm: {}: no snapshot arrived", path.display());
                ExitCode::from(1)
            }
            Err(e) => {
                eprintln!("ckvm: {}: {e}", path.display());
                ExitCode::from(1)
            }
        };
    }
    follow(&path, &ckvm::dock::Backoff::default(), |ev| {
        let out = match ev {
            Event::Snapshot(verdicts) => serde_json::to_string(&DeskMsg::Snapshot { verdicts }),
            Event::Verdict(e) => serde_json::to_string(&DeskMsg::Verdict(e)),
            Event::Lost => Ok(r#"{"t":"lost"}"#.to_string()),
        };
        println!("{}", out.unwrap_or_default());
        true
    });
    ExitCode::SUCCESS
}

/// `ckvm locate ...`: evaluate the declared locations against facts given on the command line (a what-if for the data, no sensor
/// and no daemon). A class not named is UNKNOWN; `none` names it empty. `--ssid` is what makes the network known, `--gateway-mac`
/// alone says nothing and an omitted gateway is "not resolved yet".
fn locate_command(cfg_path: PathBuf, args: &[String]) -> ExitCode {
    use ckvm::location::{evaluate, Facts, Net};
    let cfg = match Config::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ckvm: {}: {e}", cfg_path.display());
            return ExitCode::from(2);
        }
    };
    let (mut usb, mut displays): (Option<Vec<String>>, Option<Vec<String>>) = (None, None);
    let (mut ssid, mut mac): (Option<Option<String>>, Option<String>) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(v) = it.next() else { return usage() };
        match a.as_str() {
            "--usb" => usb
                .get_or_insert_with(Vec::new)
                .extend((v != "none").then(|| v.clone())),
            "--display" => displays
                .get_or_insert_with(Vec::new)
                .extend((v != "none").then(|| v.clone())),
            "--ssid" => ssid = Some((v != "none").then(|| v.clone())),
            "--gateway-mac" => mac = Some(v.clone()),
            _ => return usage(),
        }
    }
    if mac.is_some() && ssid.is_none() {
        eprintln!("ckvm: --gateway-mac needs --ssid (name the network, or say --ssid none)");
        return ExitCode::from(2);
    }
    let facts = Facts {
        usb: usb.map(|v| {
            v.iter()
                .filter_map(|i| parse_usb_id(i).map(|(a, b)| format!("{a:04x}:{b:04x}")))
                .collect()
        }),
        displays: displays.map(|v| v.into_iter().collect()),
        network: ssid.map(|s| Net {
            ssid: s,
            gateway_mac: mac,
        }),
    };
    if cfg.locations.is_empty() {
        eprintln!("ckvm: {}: no location is declared", cfg_path.display());
        return ExitCode::from(1);
    }
    for l in &cfg.locations {
        let out = evaluate(l, &facts);
        let pick = |want: ckvm::location::Tri| -> Vec<&str> {
            out.evidence
                .iter()
                .filter(|e| e.state == want)
                .map(|e| e.name.as_str())
                .collect()
        };
        let line = serde_json::json!({
            "location": l.id,
            "state": out.state.as_str(),
            "need": l.need,
            "yes": pick(ckvm::location::Tri::Yes),
            "no": pick(ckvm::location::Tri::No),
            "unknown": pick(ckvm::location::Tri::Unknown),
            "evidence": out.evidence.iter().map(|e| serde_json::json!({"name": e.name, "state": e.state.as_str(), "why": e.why})).collect::<Vec<_>>(),
        });
        println!("{line}");
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("ckvm {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let mut explicit = None;
    let mut dry_run = false;
    loop {
        match args.first().map(String::as_str) {
            Some("--config") if args.len() >= 2 => {
                explicit = Some(args[1].clone());
                args.drain(..2);
            }
            Some("--dry-run") => {
                dry_run = true;
                args.remove(0);
            }
            _ => break,
        }
    }
    let Some(cmd) = args.first().cloned() else {
        return usage();
    };
    match cmd.as_str() {
        "verdicts" | "explain" | "pin" => {
            let proxy = match client() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("ckvm: no session bus: {e}");
                    return ExitCode::from(1);
                }
            };
            let result = match (cmd.as_str(), args.get(1), args.get(2)) {
                ("verdicts", None, _) => proxy
                    .call::<_, _, Vec<(String, String, String)>>("Verdicts", &())
                    .map(|v| {
                        for (cat, dev, state) in v {
                            println!(
                                r#"{{"category":{cat:?},"device":{dev:?},"state":{state:?}}}"#
                            );
                        }
                    }),
                ("explain", Some(dev), None) => proxy
                    .call::<_, _, String>("Explain", &(dev.as_str(),))
                    .map(|s| println!("{s}")),
                ("pin", Some(dev), Some(mode)) => {
                    proxy.call::<_, _, ()>("Pin", &(dev.as_str(), mode.as_str()))
                }
                _ => return usage(),
            };
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("ckvm: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "desk" => desk_command(&args[1..]),
        "locate" => locate_command(config_path(explicit), &args[1..]),
        "daemon" => {
            let path = config_path(explicit);
            let cfg = match Config::load(&path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("ckvm: {}: {e}", path.display());
                    return ExitCode::from(2);
                }
            };
            let state_dir = match cfg.resolved_state_dir() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("ckvm: {}: {e}", path.display());
                    return ExitCode::from(2);
                }
            };
            let (tx, rx) = mpsc::channel::<Msg>();
            let mut drivers = Vec::new();
            for d in &cfg.displays {
                let sensor = match CddcClient::connect(&d.cddc_display) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("ckvm: cannot reach the session bus: {e}");
                        return ExitCode::from(1);
                    }
                };
                let ids: Vec<(u16, u16)> =
                    d.dock_usb.iter().filter_map(|i| parse_usb_id(i)).collect();
                drivers.push(Driver {
                    id: d.id.clone(),
                    engine: Displays::new(Rules {
                        foreign: d.foreign(),
                        confirm: d.confirm(),
                        giveup: d.giveup(),
                        hold: d.hold(),
                        dry_run,
                    }),
                    sensor: Box::new(sensor),
                    comp: d.output.clone().map(|identity| {
                        Box::new(Scroll {
                            bin: cfg.scrollmsg.clone(),
                            identity,
                        }) as Box<dyn Compositor>
                    }),
                    dock: Box::new(SysfsDock {
                        root: PathBuf::from("/sys/bus/usb/devices"),
                        ids,
                    }),
                    marker: Box::new(FileMarker(
                        PathBuf::from(&state_dir).join(format!("{}.owned", d.id)),
                    )),
                });
            }
            let names: Vec<String> = cfg.displays.iter().map(|d| d.id.clone()).collect();
            let dbus = match DbusPublisher::serve(tx.clone(), &names) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("ckvm: cannot serve {NAME} on the session bus: {e}");
                    return ExitCode::from(1);
                }
            };
            let mut sinks: Vec<Box<dyn Publisher>> = vec![Box::new(dbus)];
            // The desk socket is best effort: without it a reader sees the connection drop = unknown = present, the
            // suite's fail-safe, so a path that cannot be served must not take the verdicts on the bus down.
            if let Some(path) = &cfg.desk_socket {
                match DeskSocket::serve(std::path::Path::new(path), CATEGORY, &names) {
                    Ok(d) => {
                        eprintln!("ckvm: serving the desk socket {path}");
                        sinks.push(Box::new(d));
                    }
                    Err(e) => eprintln!("ckvm: cannot serve the desk socket {path}: {e}"),
                }
            }
            let mut publisher = Fanout(sinks);
            let dock_ids: Vec<(u16, u16)> = cfg
                .displays
                .iter()
                .flat_map(|d| d.dock_usb.iter().filter_map(|i| parse_usb_id(i)))
                .collect();
            if !dock_ids.is_empty() {
                let _ = spawn_udev(
                    cfg.udevadm.clone(),
                    dock_ids,
                    tx.clone(),
                    Backoff::default(),
                );
            }
            for d in &cfg.displays {
                let _ = spawn_signals(d.cddc_display.clone(), tx.clone());
            }
            if cfg.displays.iter().any(|d| d.output.is_some()) {
                let _ = spawn_output_events(
                    cfg.scrollmsg.clone(),
                    tx.clone(),
                    Duration::from_secs(1),
                    Duration::from_secs(30),
                );
            }
            eprintln!(
                "ckvm: {} display(s){}, on events only",
                cfg.displays.len(),
                if dry_run {
                    " (dry run: nothing is changed)"
                } else {
                    ""
                }
            );
            let settings = Settings {
                debounce: Duration::from_millis(cfg.debounce_ms),
                settle: Duration::from_millis(cfg.settle_ms),
            };
            run(rx, &mut drivers, &mut publisher, settings);
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}

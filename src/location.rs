//! cdsk's first form: WHERE this machine is, as declared data and one pure rule. A location is recognised by a recipe:
//! several named pieces of evidence, each a conjunction of facts this machine can sense, and a quorum (`need` of them). No
//! sensor lives here (a driver feeds `Facts` later); this is the data, its validation and the decision.
//!
//! * **Data, not code**: a second desk, a second human or a new place is a change of the declared recipe.
//! * **Never an IP.** The home network's address changes daily. A network is recognised by its SSID and its gateway's
//!   hardware (MAC) address, and the schema has no field in which an IP address could be written (unknown keys are refused).
//! * **Fail-safe.** A fact nobody could read is `unknown`, never `no`: `elsewhere` needs the quorum to be unreachable
//!   even if every unknown turned out to match, so a missing sensor can never move a machine out of its location by itself.
//!   A single matching sensor is a hint, never a move.

use crate::engine::Verdict;
use serde::Deserialize;
use std::collections::BTreeSet;

/// One location and how it is recognised.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocationCfg {
    /// Name on the bus and in the journal ("home-desk").
    pub id: String,
    /// How many of `evidence` must match (a quorum: 2 of 3 for the home desk).
    pub need: usize,
    pub evidence: Vec<EvidenceCfg>,
}

/// One named piece of evidence: a conjunction, every declared fact must hold.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EvidenceCfg {
    pub name: String,
    /// `vvvv:pppp` USB ids that must ALL be on this machine's buses (the dock's hub follows the monitor's KVM).
    #[serde(default)]
    pub usb: Vec<String>,
    /// A display, by the identity of its EDID ("make model serial"), that must be connected.
    #[serde(default)]
    pub display: Option<String>,
    /// The Wi-Fi network's name the machine must be associated with.
    #[serde(default)]
    pub ssid: Option<String>,
    /// The hardware address of the default gateway (`aa:bb:cc:dd:ee:ff`). With the SSID: the SSID alone is a name anyone can
    /// broadcast, the pair is the home network.
    #[serde(default)]
    pub gateway_mac: Option<String>,
}

/// What this machine's sensors report. `None` is "no sensor / could not read": unknown, never "no".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// `vvvv:pppp` ids (lowercase) present on this machine's USB buses.
    pub usb: Option<BTreeSet<String>>,
    /// EDID identities of the connected displays.
    pub displays: Option<BTreeSet<String>>,
    pub network: Option<Net>,
}

/// The network sensor works. `ssid: None` is a reading: not associated with any Wi-Fi network. `gateway_mac: None` is
/// "no gateway neighbour resolved (yet)": unknown, a transient state of every new connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Net {
    pub ssid: Option<String>,
    pub gateway_mac: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tri {
    Yes,
    No,
    Unknown,
}

impl Tri {
    pub fn as_str(self) -> &'static str {
        match self {
            Tri::Yes => "yes",
            Tri::No => "no",
            Tri::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceResult {
    pub name: String,
    pub state: Tri,
    /// The facts behind it, for `ckvm locate` and `explain`.
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub state: Verdict,
    pub evidence: Vec<EvidenceResult>,
}

/// A hardware address is exactly six hex octets separated by `:` or `-` (`aa:bb:cc:dd:ee:ff`, `AA-BB-CC-DD-EE-FF`); anything else
/// (an IP address, a run of 12 digits, a short form) is refused. The result is lowercase with colons.
pub fn normalize_mac(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let sep = if raw.contains(':') { ':' } else { '-' };
    let octets: Vec<&str> = raw.split(sep).collect();
    if octets.len() != 6
        || octets
            .iter()
            .any(|o| o.len() != 2 || !o.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(octets.join(":").to_ascii_lowercase())
}

/// Identities compare without case and with runs of blanks collapsed (EDID strings are padded and capitalised by vendors).
pub fn normalize_identity(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn normalize_usb(raw: &str) -> Option<String> {
    crate::dock::parse_usb_id(raw.trim()).map(|(v, p)| format!("{v:04x}:{p:04x}"))
}

impl EvidenceCfg {
    fn declared(&self) -> usize {
        self.usb.len()
            + usize::from(self.display.is_some())
            + usize::from(self.ssid.is_some())
            + usize::from(self.gateway_mac.is_some())
    }
}

/// Everything the recipe could silently do the wrong thing with is refused when the configuration is read.
pub fn validate(locations: &[LocationCfg]) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    for l in locations {
        if l.id.trim().is_empty() {
            return Err("a location lacks an id".into());
        }
        if !ids.insert(l.id.as_str()) {
            return Err(format!("location id {:?} appears twice", l.id));
        }
        if l.evidence.is_empty() {
            return Err(format!("location {:?}: no evidence declared", l.id));
        }
        if l.need == 0 || l.need > l.evidence.len() {
            return Err(format!(
                "location {:?}: need must be between 1 and the {} pieces of evidence (a quorum of 0 would match anywhere)",
                l.id,
                l.evidence.len()
            ));
        }
        let mut names = BTreeSet::new();
        for e in &l.evidence {
            if e.name.trim().is_empty() || !names.insert(e.name.as_str()) {
                return Err(format!(
                    "location {:?}: evidence names must be non-empty and unique ({:?})",
                    l.id, e.name
                ));
            }
            if e.declared() == 0 {
                return Err(format!(
                    "location {:?}: evidence {:?} declares no fact (it would always match)",
                    l.id, e.name
                ));
            }
            for u in &e.usb {
                if normalize_usb(u).is_none() {
                    return Err(format!("{u:?} is not a vvvv:pppp usb id"));
                }
            }
            if let Some(d) = &e.display {
                if d.trim().is_empty() || d.contains('"') {
                    return Err(format!(
                        "location {:?}: display must be a non-empty identity without quotes",
                        l.id
                    ));
                }
            }
            if let Some(s) = &e.ssid {
                if s.is_empty() || s.len() > 32 {
                    return Err(format!(
                        "location {:?}: an SSID has 1 to 32 bytes ({s:?})",
                        l.id
                    ));
                }
            }
            if let Some(m) = &e.gateway_mac {
                if normalize_mac(m).is_none() {
                    return Err(format!(
                        "location {:?}: gateway_mac {m:?} is not a hardware address (aa:bb:cc:dd:ee:ff); an IP address is never a recipe",
                        l.id
                    ));
                }
            }
        }
    }
    Ok(())
}

fn combine(parts: &[(Tri, String)]) -> (Tri, String) {
    let state = if parts.iter().any(|p| p.0 == Tri::No) {
        Tri::No
    } else if parts.iter().any(|p| p.0 == Tri::Unknown) {
        Tri::Unknown
    } else {
        Tri::Yes
    };
    let why = parts
        .iter()
        .map(|p| format!("{} ({})", p.1, p.0.as_str()))
        .collect::<Vec<_>>()
        .join("; ");
    (state, why)
}

fn check_item(e: &EvidenceCfg, facts: &Facts) -> EvidenceResult {
    let mut parts: Vec<(Tri, String)> = Vec::new();
    for raw in &e.usb {
        let id = normalize_usb(raw).unwrap_or_else(|| raw.clone());
        parts.push(match &facts.usb {
            None => (Tri::Unknown, format!("usb {id}: no usb sensor")),
            Some(set) if set.contains(&id) => (Tri::Yes, format!("usb {id} is on the buses")),
            Some(_) => (Tri::No, format!("usb {id} is not on the buses")),
        });
    }
    if let Some(d) = &e.display {
        let want = normalize_identity(d);
        parts.push(match &facts.displays {
            None => (Tri::Unknown, format!("display {d}: no display sensor")),
            Some(set) if set.iter().any(|s| normalize_identity(s) == want) => {
                (Tri::Yes, format!("display {d} is connected"))
            }
            Some(_) => (Tri::No, format!("display {d} is not connected")),
        });
    }
    if let Some(s) = &e.ssid {
        parts.push(match &facts.network {
            None => (Tri::Unknown, format!("ssid {s:?}: no network sensor")),
            Some(n) => match &n.ssid {
                Some(have) if have == s => (Tri::Yes, format!("associated with {s:?}")),
                Some(have) => (Tri::No, format!("associated with {have:?}, not {s:?}")),
                None => (Tri::No, format!("not on Wi-Fi, not {s:?}")),
            },
        });
    }
    if let Some(m) = &e.gateway_mac {
        let want = normalize_mac(m).unwrap_or_else(|| m.clone());
        parts.push(match &facts.network {
            None => (Tri::Unknown, format!("gateway {want}: no network sensor")),
            Some(n) => match n.gateway_mac.as_deref().and_then(normalize_mac) {
                Some(have) if have == want => (Tri::Yes, format!("gateway is {want}")),
                Some(have) => (Tri::No, format!("gateway is {have}, not {want}")),
                None => (Tri::Unknown, format!("gateway {want}: none resolved yet")),
            },
        });
    }
    let (state, why) = combine(&parts);
    EvidenceResult {
        name: e.name.clone(),
        state,
        why,
    }
}

/// Is this machine at `loc`? `here` when `need` pieces of evidence match; `elsewhere` only when `need` is out of reach even
/// if every unknown matched; otherwise `unknown`.
pub fn evaluate(loc: &LocationCfg, facts: &Facts) -> Outcome {
    let evidence: Vec<EvidenceResult> = loc.evidence.iter().map(|e| check_item(e, facts)).collect();
    let yes = evidence.iter().filter(|e| e.state == Tri::Yes).count();
    let unknown = evidence.iter().filter(|e| e.state == Tri::Unknown).count();
    let state = if yes >= loc.need {
        Verdict::Here
    } else if yes + unknown < loc.need {
        Verdict::Elsewhere
    } else {
        Verdict::Unknown
    };
    Outcome { state, evidence }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = r#"{"id":"home-desk","need":2,"evidence":[
        {"name":"dock","usb":["17e9:6000"]},
        {"name":"screen","display":"Dell Inc. DELL U4323QE DPMH1P3"},
        {"name":"network","ssid":"CORBET","gateway_mac":"1c:ed:6f:82:14:65"}]}"#;

    fn home() -> LocationCfg {
        serde_json::from_str(HOME).unwrap()
    }

    fn set(items: &[&str]) -> Option<BTreeSet<String>> {
        Some(items.iter().map(|s| s.to_string()).collect())
    }

    fn net(ssid: Option<&str>, mac: Option<&str>) -> Option<Net> {
        Some(Net {
            ssid: ssid.map(String::from),
            gateway_mac: mac.map(String::from),
        })
    }

    /// Facts where each class is yes / no / unknown.
    fn facts(dock: Tri, screen: Tri, network: Tri) -> Facts {
        Facts {
            usb: match dock {
                Tri::Yes => set(&["17e9:6000"]),
                Tri::No => set(&["1d6b:0002"]),
                Tri::Unknown => None,
            },
            displays: match screen {
                Tri::Yes => set(&["Dell Inc. DELL U4323QE DPMH1P3"]),
                Tri::No => set(&["Microstep MSI MP161 E2 PB7H214300466"]),
                Tri::Unknown => None,
            },
            network: match network {
                Tri::Yes => net(Some("CORBET"), Some("1C:ED:6F:82:14:65")),
                Tri::No => net(Some("hotel"), Some("aa:aa:aa:aa:aa:aa")),
                Tri::Unknown => None,
            },
        }
    }

    #[test]
    fn two_of_three_is_the_home_desk_for_every_combination_of_known_facts() {
        let all = [Tri::Yes, Tri::No];
        for d in all {
            for s in all {
                for n in all {
                    let yes = [d, s, n].iter().filter(|t| **t == Tri::Yes).count();
                    let want = if yes >= 2 {
                        Verdict::Here
                    } else {
                        Verdict::Elsewhere
                    };
                    assert_eq!(
                        evaluate(&home(), &facts(d, s, n)).state,
                        want,
                        "dock {d:?} screen {s:?} network {n:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_unknown_never_moves_a_machine_out_of_its_location_and_one_hint_is_not_a_move() {
        use Tri::{No, Unknown, Yes};
        let cases = [
            // (dock, screen, network) -> verdict
            ((Yes, Yes, Unknown), Verdict::Here),
            ((Yes, Unknown, Yes), Verdict::Here),
            ((Unknown, Yes, Yes), Verdict::Here),
            ((Yes, No, Unknown), Verdict::Unknown),
            ((Yes, Unknown, Unknown), Verdict::Unknown),
            ((Unknown, Unknown, Unknown), Verdict::Unknown),
            ((No, Unknown, Unknown), Verdict::Unknown),
            ((Unknown, No, Yes), Verdict::Unknown),
            // only a positive reading that makes the quorum unreachable says elsewhere
            ((No, No, Unknown), Verdict::Elsewhere),
            ((No, Unknown, No), Verdict::Elsewhere),
            ((No, No, Yes), Verdict::Elsewhere),
        ];
        for ((d, s, n), want) in cases {
            assert_eq!(
                evaluate(&home(), &facts(d, s, n)).state,
                want,
                "dock {d:?} screen {s:?} network {n:?}"
            );
        }
    }

    #[test]
    fn the_network_is_the_ssid_and_the_gateway_together() {
        // an access point that broadcasts the home name with another router behind it is not the home network
        let twin = Facts {
            usb: set(&[]),
            displays: set(&[]),
            network: net(Some("CORBET"), Some("de:ad:be:ef:00:01")),
        };
        let out = evaluate(&home(), &twin);
        assert_eq!(out.evidence[2].state, Tri::No);
        assert!(out.evidence[2].why.contains("gateway is de:ad:be:ef:00:01"));
        // right gateway, other name: no
        let renamed = Facts {
            network: net(Some("guest"), Some("1c:ed:6f:82:14:65")),
            ..twin.clone()
        };
        assert_eq!(evaluate(&home(), &renamed).evidence[2].state, Tri::No);
        // associated, the gateway not resolved yet: unknown (every new connection starts like this), not a mismatch
        let fresh = Facts {
            network: net(Some("CORBET"), None),
            ..twin
        };
        assert_eq!(evaluate(&home(), &fresh).evidence[2].state, Tri::Unknown);
        // wired, no Wi-Fi at all: a reading, and it is a no
        let wired = Facts {
            network: net(None, None),
            ..fresh
        };
        assert_eq!(evaluate(&home(), &wired).evidence[2].state, Tri::No);
    }

    #[test]
    fn hardware_addresses_and_identities_compare_by_value_not_by_spelling() {
        assert_eq!(
            normalize_mac("1C-ED-6F-82-14-65").as_deref(),
            Some("1c:ed:6f:82:14:65")
        );
        assert_eq!(
            normalize_mac(" 1c:ED:6f:82:14:65 ").as_deref(),
            Some("1c:ed:6f:82:14:65")
        );
        for bad in [
            "192.168.42.127",
            "1c:ed:6f:82:14",
            "1c:ed:6f:82:14:65:00",
            "1ced6f821465",
            "1c:ed:6f:82:14:zz",
            "1c:ed:6f:82:14:6",
            "::1",
            "",
        ] {
            assert_eq!(normalize_mac(bad), None, "{bad}");
        }
        let f = Facts {
            displays: set(&["dell inc.  DELL   U4323QE dpmh1p3"]),
            ..Default::default()
        };
        assert_eq!(evaluate(&home(), &f).evidence[1].state, Tri::Yes);
        let f = Facts {
            usb: set(&["17e9:6000"]),
            ..Default::default()
        };
        // a usb id written with capitals in the data still matches the lowercase the sensor reports
        let mut loc = home();
        loc.evidence[0].usb = vec!["17E9:6000".into()];
        assert_eq!(evaluate(&loc, &f).evidence[0].state, Tri::Yes);
    }

    #[test]
    fn an_evidence_item_is_a_conjunction() {
        let loc: LocationCfg = serde_json::from_str(
            r#"{"id":"x","need":1,"evidence":[{"name":"dock","usb":["17e9:6000","1d6b:0002"]}]}"#,
        )
        .unwrap();
        let one = Facts {
            usb: set(&["17e9:6000"]),
            ..Default::default()
        };
        let both = Facts {
            usb: set(&["17e9:6000", "1d6b:0002"]),
            ..Default::default()
        };
        assert_eq!(evaluate(&loc, &one).state, Verdict::Elsewhere);
        assert_eq!(evaluate(&loc, &both).state, Verdict::Here);
    }

    #[test]
    fn the_recipe_that_could_do_the_wrong_thing_silently_is_refused() {
        let ok = home();
        assert!(validate(std::slice::from_ref(&ok)).is_ok());
        let mutate = |f: &dyn Fn(&mut LocationCfg)| {
            let mut l = home();
            f(&mut l);
            validate(&[l]).is_err()
        };
        assert!(mutate(&|l| l.need = 0), "a quorum of 0 matches anywhere");
        assert!(mutate(&|l| l.need = 4), "more than the evidence there is");
        assert!(mutate(&|l| l.evidence.clear()));
        assert!(mutate(&|l| l.id = " ".into()));
        assert!(
            mutate(&|l| l.evidence[0] = EvidenceCfg {
                name: "dock".into(),
                ..Default::default()
            }),
            "an item with no fact always matches"
        );
        assert!(
            mutate(&|l| l.evidence[1].name = "dock".into()),
            "duplicate names"
        );
        assert!(mutate(&|l| l.evidence[0].usb = vec!["17e9".into()]));
        assert!(mutate(
            &|l| l.evidence[1].display = Some("has \"quotes\"".into())
        ));
        assert!(mutate(&|l| l.evidence[2].ssid = Some(String::new())));
        assert!(mutate(&|l| l.evidence[2].ssid = Some("x".repeat(33))));
        assert!(
            mutate(&|l| l.evidence[2].gateway_mac = Some("192.168.42.127".into())),
            "an IP address is never a recipe"
        );
        assert!(
            validate(&[home(), home()]).is_err(),
            "duplicate location ids"
        );
    }

    #[test]
    fn there_is_no_field_in_which_an_ip_address_could_be_written() {
        for key in ["gateway_ip", "gateway", "ip", "address", "dns"] {
            let text = format!(
                r#"{{"id":"x","need":1,"evidence":[{{"name":"n","ssid":"s","{key}":"192.168.42.127"}}]}}"#
            );
            assert!(
                serde_json::from_str::<LocationCfg>(&text).is_err(),
                "{key} must be an unknown key"
            );
        }
        // and the code of this module names no address type at all
        let code = include_str!("location.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for word in ["IpAddr", "Ipv4Addr", "Ipv6Addr", "SocketAddr"] {
            assert!(!code.contains(word), "{word}");
        }
    }

    #[test]
    fn the_explanation_names_every_fact_behind_the_verdict() {
        let out = evaluate(&home(), &facts(Tri::Yes, Tri::No, Tri::Unknown));
        assert_eq!(out.state, Verdict::Unknown);
        let text: Vec<String> = out
            .evidence
            .iter()
            .map(|e| format!("{}={}: {}", e.name, e.state.as_str(), e.why))
            .collect();
        assert!(text[0].starts_with("dock=yes: usb 17e9:6000 is on the buses"));
        assert!(text[1].contains("is not connected"));
        assert!(text[2].contains("no network sensor"));
    }
}

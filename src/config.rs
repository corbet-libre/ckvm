//! Configuration (JSON, from the estate's data). Nothing here names a machine or a desk.

use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

fn d_scrollmsg() -> String {
    "scrollmsg".into()
}
fn d_udevadm() -> String {
    "udevadm".into()
}
fn d_confirm() -> u64 {
    1500
}
fn d_giveup() -> u64 {
    12_000
}
fn d_hold() -> u64 {
    1800
}
fn d_debounce() -> u64 {
    700
}
fn d_settle() -> u64 {
    3000
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum InputCode {
    Number(u8),
    Text(String),
}

impl InputCode {
    /// `0x12`, `0X012`, `18` are one value.
    pub fn value(&self) -> Option<u8> {
        match self {
            InputCode::Number(n) => Some(*n),
            InputCode::Text(t) => {
                let t = t.trim();
                match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                    Some(h) => u8::from_str_radix(h, 16).ok(),
                    None => t.parse().ok(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DisplayCfg {
    /// Name on the bus and in the journal ("dell-u4323qe").
    pub id: String,
    /// cddc's id for the same display.
    pub cddc_display: String,
    /// The compositor output, by IDENTITY "make model serial" (never the connector). Absent: this machine
    /// never acts on the display (it only publishes the verdict): the actuator is `none`.
    #[serde(default)]
    pub output: Option<String>,
    /// Inputs that mean "the display is showing another machine".
    pub foreign_inputs: Vec<InputCode>,
    /// `vvvv:pppp` USB ids of the dock whose hub follows the monitor's KVM.
    #[serde(default)]
    pub dock_usb: Vec<String>,
    #[serde(default = "d_confirm")]
    pub confirm_ms: u64,
    #[serde(default = "d_giveup")]
    pub giveup_ms: u64,
    #[serde(default = "d_hold")]
    pub hold_s: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default = "d_scrollmsg")]
    pub scrollmsg: String,
    #[serde(default = "d_udevadm")]
    pub udevadm: String,
    /// Where the "owned" markers live (a tmpfs: they must not outlive the session).
    pub state_dir: String,
    #[serde(default = "d_debounce")]
    pub debounce_ms: u64,
    #[serde(default = "d_settle")]
    pub settle_ms: u64,
    /// Serve the desk socket here (an absolute path in a directory shared with the container that reads it): the one crossing
    /// of the suite, inside one physical machine (`desk` module). Absent: no socket.
    #[serde(default)]
    pub desk_socket: Option<String>,
    pub displays: Vec<DisplayCfg>,
    /// The places this machine can be at and how each is recognised (cdsk's data, `location` module). Declared data only
    /// today: `ckvm locate` evaluates it; no daemon reads it yet.
    #[serde(default)]
    pub locations: Vec<crate::location::LocationCfg>,
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(serde_json::Error),
    Invalid(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "cannot read the configuration: {e}"),
            ConfigError::Parse(e) => write!(f, "cannot parse the configuration: {e}"),
            ConfigError::Invalid(m) => write!(f, "invalid configuration: {m}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl DisplayCfg {
    pub fn foreign(&self) -> Vec<u8> {
        self.foreign_inputs
            .iter()
            .filter_map(InputCode::value)
            .collect()
    }
    pub fn confirm(&self) -> Duration {
        Duration::from_millis(self.confirm_ms)
    }
    pub fn giveup(&self) -> Duration {
        Duration::from_millis(self.giveup_ms)
    }
    pub fn hold(&self) -> Duration {
        Duration::from_secs(self.hold_s)
    }
}

/// `state_dir` may start with `$XDG_RUNTIME_DIR` (a unit's runtime directory is not known when the
/// configuration is generated).
pub fn expand_state_dir(raw: &str, runtime_dir: Option<&str>) -> Result<String, ConfigError> {
    match raw.strip_prefix("$XDG_RUNTIME_DIR") {
        None => Ok(raw.to_string()),
        Some(rest) => match runtime_dir {
            Some(rt) if !rt.is_empty() => Ok(format!("{rt}{rest}")),
            _ => Err(ConfigError::Invalid(
                "state_dir uses $XDG_RUNTIME_DIR, which is not set".into(),
            )),
        },
    }
}

impl Config {
    /// The marker directory with `$XDG_RUNTIME_DIR` resolved from the environment.
    pub fn resolved_state_dir(&self) -> Result<String, ConfigError> {
        expand_state_dir(
            &self.state_dir,
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        )
    }

    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let cfg: Config = serde_json::from_str(text).map_err(ConfigError::Parse)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        Config::parse(&std::fs::read_to_string(path).map_err(ConfigError::Io)?)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.displays.is_empty() {
            return Err(ConfigError::Invalid("no display is configured".into()));
        }
        let mut seen = std::collections::HashSet::new();
        for d in &self.displays {
            if d.id.is_empty() || d.cddc_display.is_empty() {
                return Err(ConfigError::Invalid(
                    "a display lacks an id or a cddc_display".into(),
                ));
            }
            if !seen.insert(d.id.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "display id {:?} appears twice",
                    d.id
                )));
            }
            if d.foreign_inputs.is_empty() || d.foreign().len() != d.foreign_inputs.len() {
                return Err(ConfigError::Invalid(format!(
                    "display {:?}: foreign_inputs must be a non-empty list of valid input codes",
                    d.id
                )));
            }
            if let Some(o) = &d.output {
                if o.trim().is_empty() || o.contains('"') {
                    return Err(ConfigError::Invalid(format!(
                        "display {:?}: output must be a non-empty identity without quotes",
                        d.id
                    )));
                }
            }
            for id in &d.dock_usb {
                if crate::dock::parse_usb_id(id).is_none() {
                    return Err(ConfigError::Invalid(format!(
                        "{id:?} is not a vvvv:pppp usb id"
                    )));
                }
            }
        }
        crate::location::validate(&self.locations).map_err(ConfigError::Invalid)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"state_dir":"/run/user/1000/ckvm","displays":[{"id":"dell","cddc_display":"dell-u4323qe","output":"Dell Inc. DELL U4323QE DPMH1P3","foreign_inputs":["0x11","0x12"],"dock_usb":["17e9:6000"]}]}"#;

    #[test]
    fn defaults_and_the_foreign_list_is_normalised() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(c.displays[0].foreign(), vec![0x11, 0x12]);
        assert_eq!(
            (
                c.displays[0].confirm_ms,
                c.displays[0].giveup_ms,
                c.displays[0].hold_s
            ),
            (1500, 12_000, 1800)
        );
        // 0x012, 18 and 0X12 are one code (0x12 is 18)
        for code in ["0x012", "18", "0X12"] {
            assert_eq!(InputCode::Text(code.into()).value(), Some(18), "{code}");
        }
        assert_eq!(InputCode::Number(18).value(), Some(18));
        assert_eq!(InputCode::Text("0x1B".into()).value(), Some(0x1b));
        assert_eq!(InputCode::Text("banana".into()).value(), None);
    }

    #[test]
    fn rejects_what_would_silently_do_nothing_or_the_wrong_thing() {
        for bad in [
            r#"{"state_dir":"/x","displays":[]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"","cddc_display":"c","foreign_inputs":["0x12"]}]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":[]}]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":["banana"]}]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":["0x12"],"output":"has \"quotes\""}]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":["0x12"],"dock_usb":["17e9"]}]}"#,
            r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":["0x12"]},{"id":"a","cddc_display":"c","foreign_inputs":["0x12"]}]}"#,
            "not json",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_state_dir_may_name_the_runtime_directory() {
        assert_eq!(
            expand_state_dir("$XDG_RUNTIME_DIR/ckvm", Some("/run/user/1000")).unwrap(),
            "/run/user/1000/ckvm"
        );
        assert_eq!(expand_state_dir("/var/lib/x", None).unwrap(), "/var/lib/x");
        assert!(
            expand_state_dir("$XDG_RUNTIME_DIR/ckvm", None).is_err(),
            "unset: an error, never a path under /"
        );
        assert!(expand_state_dir("$XDG_RUNTIME_DIR/ckvm", Some("")).is_err());
    }

    #[test]
    fn locations_are_optional_validated_data() {
        let c = Config::parse(GOOD).unwrap();
        assert!(c.locations.is_empty());
        let with = GOOD.replace(
            r#""displays""#,
            r#""locations":[{"id":"home","need":1,"evidence":[{"name":"dock","usb":["17e9:6000"]}]}],"displays""#,
        );
        assert_eq!(Config::parse(&with).unwrap().locations.len(), 1);
        for bad in [
            r#""locations":[{"id":"home","need":0,"evidence":[{"name":"dock","usb":["17e9:6000"]}]}],"displays""#,
            r#""locations":[{"id":"home","need":1,"evidence":[{"name":"net","gateway_mac":"192.168.42.127"}]}],"displays""#,
            r#""locations":[{"id":"home","need":1,"evidence":[{"name":"net","ssid":"s","gateway_ip":"192.168.42.127"}]}],"displays""#,
        ] {
            assert!(
                Config::parse(&GOOD.replace(r#""displays""#, bad)).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_absent_output_means_the_actuator_is_none() {
        let c = Config::parse(r#"{"state_dir":"/x","displays":[{"id":"a","cddc_display":"c","foreign_inputs":[27]}]}"#).unwrap();
        assert_eq!(c.displays[0].output, None);
        assert_eq!(c.displays[0].foreign(), vec![27]);
    }
}

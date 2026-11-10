//! The displays driver: when the shared monitor shows ANOTHER machine, take this machine's compositor
//! output for it away, so workspaces and the keyboard focus do not sit on a screen nobody looks at; when
//! the monitor shows this machine again (or the machine's own evidence says the KVM came back), put it
//! back. These are the rules of the script this replaces (`ddcwatch.sh`), as an event-driven state machine
//! whose every edge (the monitor's reading, the compositor, the dock, the marker) is injected, so each
//! rule is tested without processes or sleeping.
//!
//! Fail-safe is the old behaviour (output on): an unreadable monitor changes nothing, the output is only
//! ever disabled on a POSITIVE foreign reading confirmed a second time after a delay, never when it is the
//! only active output, and a human pin keeps it on whatever the evidence says.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    Input(u8),
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Active,
    Inactive,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputsView {
    pub target: Target,
    /// How many OTHER outputs are active.
    pub others: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompError {
    Unreachable,
    Refused,
}

/// A fresh reading of the display (cddc's `Read`).
pub trait Sensor {
    fn read(&self) -> Reading;
}

pub trait Compositor {
    fn outputs(&self) -> Result<OutputsView, CompError>;
    fn set_enabled(&self, on: bool) -> Result<(), CompError>;
}

/// Is the dock (whose USB hub follows the monitor's KVM) on THIS machine?
pub trait Dock {
    fn present(&self) -> bool;
}

/// "This daemon holds the output off": survives a restart of the daemon, not of the session.
pub trait Marker {
    fn is_set(&self) -> bool;
    fn set(&self, on: bool);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The display is showing this machine.
    Here,
    /// The display is showing another one (confirmed).
    Elsewhere,
    Unknown,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Here => "here",
            Verdict::Elsewhere => "elsewhere",
            Verdict::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Log(String),
    Verdict {
        state: Verdict,
        cause: String,
    },
    /// The verdict is unchanged but the evidence behind it is not (a fresh reading replaced a startup guess): `Explain` follows
    /// it, no signal is sent.
    Evidence(String),
}

pub struct Env<'a> {
    pub now: Instant,
    pub sensor: &'a dyn Sensor,
    /// None: the actuator is `none` (this machine never acts on the display; it only publishes verdicts).
    pub comp: Option<&'a dyn Compositor>,
    pub dock: &'a dyn Dock,
    pub marker: &'a dyn Marker,
}

#[derive(Debug, Clone)]
pub struct Rules {
    pub foreign: Vec<u8>,
    /// The second reading that confirms a foreign one comes this long after the first.
    pub confirm: Duration,
    /// An unreadable monitor while this daemon holds the output off: after this long the output comes back anyway...
    pub giveup: Duration,
    /// ...and is not disabled again for this long (bounded flapping, never a stuck dark screen).
    pub hold: Duration,
    pub dry_run: bool,
}

pub struct Displays {
    rules: Rules,
    hold_until: Option<Instant>,
    confirm_at: Option<Instant>,
    blind_at: Option<Instant>,
    dry_owned: bool,
    pinned_on: bool,
    last_verdict: Option<Verdict>,
    last_cause: String,
    last_note: Option<String>,
    fx: Vec<Effect>,
}

impl Displays {
    pub fn new(rules: Rules) -> Displays {
        Displays {
            rules,
            hold_until: None,
            confirm_at: None,
            blind_at: None,
            dry_owned: false,
            pinned_on: false,
            last_verdict: None,
            last_cause: String::new(),
            last_note: None,
            fx: Vec::new(),
        }
    }

    /// The human's pin: keep the output on, whatever the display shows (they can always override).
    pub fn set_pin(&mut self, on: bool) {
        self.pinned_on = on;
        self.confirm_at = None;
    }

    pub fn pinned(&self) -> bool {
        self.pinned_on
    }

    #[cfg(test)]
    pub(crate) fn owns_in_memory(&self) -> bool {
        self.dry_owned
    }

    pub fn verdict(&self) -> Option<Verdict> {
        self.last_verdict
    }

    /// The next one-shot deadline (the confirmation read, the give-up), if any. Nothing else wakes the driver.
    pub fn next_deadline(&self) -> Option<Instant> {
        [self.confirm_at, self.blind_at].into_iter().flatten().min()
    }

    fn owns(&self, env: &Env) -> bool {
        env.marker.is_set() || self.dry_owned
    }
    fn own(&mut self, env: &Env) {
        if self.rules.dry_run {
            self.dry_owned = true;
        } else {
            env.marker.set(true);
        }
    }
    fn disown(&mut self, env: &Env) {
        if self.rules.dry_run {
            self.dry_owned = false;
        } else {
            env.marker.set(false);
        }
    }
    /// A standing condition is logged once.
    fn note(&mut self, msg: &str) {
        if self.last_note.as_deref() != Some(msg) {
            self.last_note = Some(msg.to_string());
            self.fx.push(Effect::Log(msg.to_string()));
        }
    }
    /// An action is always logged and re-arms the notes.
    fn say(&mut self, msg: String) {
        self.fx.push(Effect::Log(msg));
        self.last_note = None;
    }
    fn conclude(&mut self, v: Verdict, cause: String) {
        if self.last_verdict != Some(v) {
            self.last_verdict = Some(v);
            self.last_cause.clone_from(&cause);
            self.fx.push(Effect::Verdict { state: v, cause });
        } else if self.last_cause != cause {
            self.last_cause.clone_from(&cause);
            self.fx.push(Effect::Evidence(cause));
        }
    }

    /// One evaluation with a FRESH reading. Called on every event (a change from cddc, a dock event, a
    /// compositor output event, start, a pin).
    pub fn check(&mut self, env: &Env) -> Vec<Effect> {
        match env.sensor.read() {
            Reading::Unreadable => self.blind(env),
            Reading::Input(n) => {
                self.blind_at = None;
                if self.rules.foreign.contains(&n) {
                    self.want_off(env, n);
                } else {
                    self.want_on(env, n);
                }
            }
        }
        std::mem::take(&mut self.fx)
    }

    /// A one-shot deadline came due.
    pub fn on_deadline(&mut self, env: &Env) -> Vec<Effect> {
        if let Some(t) = self.confirm_at {
            if env.now >= t {
                self.confirm_at = None;
                if let Reading::Input(n) = env.sensor.read() {
                    if self.rules.foreign.contains(&n) {
                        self.proceed_off(env, n);
                    }
                }
            }
        }
        if let Some(t) = self.blind_at {
            if env.now >= t {
                self.blind_at = None;
                self.hold_until = Some(env.now + self.rules.hold);
                let why = format!(
                    "the display was unreadable for {:?}; back to the safe state, no new disable for {:?}",
                    self.rules.giveup, self.rules.hold
                );
                self.restore(env, &why);
                self.conclude(Verdict::Unknown, "the display stayed unreadable".into());
            }
        }
        std::mem::take(&mut self.fx)
    }

    /// The display shows another machine.
    fn want_off(&mut self, env: &Env, n: u8) {
        if self.pinned_on {
            self.confirm_at = None;
            self.conclude(
                Verdict::Elsewhere,
                format!("the display shows input {n:#04x}"),
            );
            self.restore(env, "the output is pinned on by the human");
            return;
        }
        if !self.owns(env) {
            // First sighting: confirm before disabling anything (the KVM can answer with the new input
            // a moment before the old signal is gone).
            if self.confirm_at.is_none() {
                self.confirm_at = Some(env.now + self.rules.confirm);
            }
            return;
        }
        self.proceed_off(env, n);
    }

    fn proceed_off(&mut self, env: &Env, n: u8) {
        self.conclude(
            Verdict::Elsewhere,
            format!("the display shows input {n:#04x}"),
        );
        if self.hold_until.is_some_and(|h| env.now < h) {
            self.note("the display shows another machine, but the output stays on until the give-up hold ends");
            return;
        }
        let Some(comp) = env.comp else { return };
        match comp.outputs() {
            Err(_) => self
                .note("cannot read the compositor's outputs; leaving the display output as it is"),
            Ok(view) => {
                match view.target {
                    Target::Active => {
                        if view.others < 1 {
                            self.note("the display shows another machine, but it is the only active output; leaving it on");
                        } else if self.rules.dry_run {
                            self.say(format!("dry run: would disable the output (the display shows input {n:#04x})"));
                            self.own(env);
                        } else if comp.set_enabled(false).is_ok() {
                            self.say(format!(
                                "disabled the output (the display shows input {n:#04x})"
                            ));
                            self.own(env);
                        } else {
                            self.note("the compositor refused: disable");
                        }
                    }
                    // Already off (ours, a hand command, a session that started so): adopt it, so it is
                    // switched on again when the display shows this machine.
                    Target::Inactive => self.own(env),
                    Target::Absent => {}
                }
            }
        }
    }

    /// The display shows this machine.
    fn want_on(&mut self, env: &Env, n: u8) {
        self.confirm_at = None;
        self.conclude(Verdict::Here, format!("the display shows input {n:#04x}"));
        self.restore(
            env,
            &format!("the display shows input {n:#04x}: this machine"),
        );
    }

    /// Switch the output on if it is off, and drop the marker.
    fn restore(&mut self, env: &Env, why: &str) {
        let Some(comp) = env.comp else {
            self.disown(env);
            return;
        };
        let view = match comp.outputs() {
            Ok(v) => v,
            Err(_) => {
                self.note("cannot read the compositor's outputs; will retry to switch the display output back on");
                return;
            }
        };
        self.blind_at = None;
        // While the marker is held `enable` is also sent when the output is absent: the compositor keeps the
        // stored `disabled` for that identity, and an unplug in between would otherwise leave it off after
        // the next plug. Without the marker only an output that is really off is switched on.
        if view.target == Target::Inactive || (view.target == Target::Absent && self.owns(env)) {
            if self.rules.dry_run {
                self.say(format!("dry run: would enable the output ({why})"));
                self.disown(env);
            } else if comp.set_enabled(true).is_ok() {
                self.say(format!("enabled the output ({why})"));
                self.disown(env);
            } else {
                self.note("the compositor refused: enable");
            }
        } else if self.owns(env) {
            self.disown(env); // a stale marker (a compositor restart enabled the output again)
        }
        self.last_note = None;
    }

    /// The display could not be read.
    fn blind(&mut self, env: &Env) {
        let dock = env.dock.present();
        if env.comp.is_none() {
            // Actuator none: nothing of ours to undo, and the dock's hub is the only positive evidence. Measured on srv
            // 2026-11-10: the Dell does not answer DDC/CI (0x37, EIO) over the HDMI input it is NOT displaying, so a
            // machine that sees the monitor only on its own port is blind exactly while the KVM is elsewhere; the hub
            // follows the KVM, so its absence from this machine's buses says "elsewhere" (a hub that left is an event,
            // not a guess, and a readable monitor always outranks it: this branch is reached only while unreadable).
            // A machine WITH an actuator keeps the cautious rule below: it acts on a positive reading only.
            self.note("the display cannot be read over DDC; the dock decides");
            if dock {
                self.conclude(
                    Verdict::Here,
                    "the display is unreadable but the dock is on this machine".into(),
                );
            } else {
                self.conclude(
                    Verdict::Elsewhere,
                    "the display is unreadable and the dock's hub is not on this machine".into(),
                );
            }
            return;
        }
        if !self.owns(env) {
            // Nothing of ours to undo: change nothing. Said once, because a machine whose reading never works
            // would otherwise be silent for ever.
            self.note("the display cannot be read over DDC; changing nothing");
            self.conclude(
                if dock {
                    Verdict::Here
                } else {
                    Verdict::Unknown
                },
                if dock {
                    "the display is unreadable but the dock is on this machine".into()
                } else {
                    "the display is unreadable".into()
                },
            );
            return;
        }
        if dock {
            // The KVM moves the dock's USB hub together with the video input: it is back on this machine.
            self.blind_at = None;
            self.restore(
                env,
                "the display is unreadable, but the dock's USB devices are on this machine again",
            );
            self.conclude(Verdict::Here, "the dock is back on this machine".into());
            return;
        }
        if self.blind_at.is_none() {
            self.blind_at = Some(env.now + self.rules.giveup);
        }
    }
}

#[cfg(test)]
pub(crate) mod fakes {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    pub struct Sens {
        pub q: RefCell<VecDeque<Reading>>,
        pub last: Cell<Reading>,
        pub reads: Cell<usize>,
    }
    impl Sens {
        pub fn new(r: &[Reading]) -> Sens {
            Sens {
                q: RefCell::new(r.iter().copied().collect()),
                last: Cell::new(Reading::Unreadable),
                reads: Cell::new(0),
            }
        }
        pub fn push(&self, r: &[Reading]) {
            self.q.borrow_mut().extend(r.iter().copied());
        }
    }
    impl Sensor for Sens {
        fn read(&self) -> Reading {
            self.reads.set(self.reads.get() + 1);
            if let Some(r) = self.q.borrow_mut().pop_front() {
                self.last.set(r);
            }
            self.last.get()
        }
    }

    pub struct Comp {
        pub target: Cell<Target>,
        pub others: Cell<usize>,
        pub refuse: Cell<bool>,
        pub down: Cell<bool>,
        pub cmds: RefCell<Vec<bool>>,
    }
    impl Comp {
        pub fn new(target: Target, others: usize) -> Comp {
            Comp {
                target: Cell::new(target),
                others: Cell::new(others),
                refuse: Cell::new(false),
                down: Cell::new(false),
                cmds: RefCell::new(vec![]),
            }
        }
    }
    impl Compositor for Comp {
        fn outputs(&self) -> Result<OutputsView, CompError> {
            if self.down.get() {
                return Err(CompError::Unreachable);
            }
            Ok(OutputsView {
                target: self.target.get(),
                others: self.others.get(),
            })
        }
        fn set_enabled(&self, on: bool) -> Result<(), CompError> {
            if self.down.get() {
                return Err(CompError::Unreachable);
            }
            if self.refuse.get() {
                return Err(CompError::Refused);
            }
            self.cmds.borrow_mut().push(on);
            self.target
                .set(if on { Target::Active } else { Target::Inactive });
            Ok(())
        }
    }

    pub struct D(pub Cell<bool>);
    impl Dock for D {
        fn present(&self) -> bool {
            self.0.get()
        }
    }
    pub struct M(pub Cell<bool>);
    impl Marker for M {
        fn is_set(&self) -> bool {
            self.0.get()
        }
        fn set(&self, on: bool) {
            self.0.set(on)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::*;
    use super::Reading::{Input, Unreadable};
    use super::*;
    use std::cell::Cell;

    const OWN: u8 = 0x1b; // the laptop's USB-C
    const HDMI1: u8 = 0x11;
    const HDMI2: u8 = 0x12;

    fn rules() -> Rules {
        Rules {
            foreign: vec![HDMI1, HDMI2],
            confirm: Duration::from_millis(1500),
            giveup: Duration::from_secs(12),
            hold: Duration::from_secs(1800),
            dry_run: false,
        }
    }

    struct Rig {
        s: Sens,
        c: Comp,
        dock: D,
        m: M,
        t0: Instant,
        d: Displays,
    }

    impl Rig {
        fn new(readings: &[Reading]) -> Rig {
            Rig {
                s: Sens::new(readings),
                c: Comp::new(Target::Active, 1),
                dock: D(Cell::new(false)),
                m: M(Cell::new(false)),
                t0: Instant::now(),
                d: Displays::new(rules()),
            }
        }
        fn check(&mut self, ms: u64) -> Vec<Effect> {
            let env = Env {
                now: self.t0 + Duration::from_millis(ms),
                sensor: &self.s,
                comp: Some(&self.c),
                dock: &self.dock,
                marker: &self.m,
            };
            self.d.check(&env)
        }
        fn deadline(&mut self, ms: u64) -> Vec<Effect> {
            let env = Env {
                now: self.t0 + Duration::from_millis(ms),
                sensor: &self.s,
                comp: Some(&self.c),
                dock: &self.dock,
                marker: &self.m,
            };
            self.d.on_deadline(&env)
        }
        fn cmds(&self) -> Vec<bool> {
            self.c.cmds.borrow().clone()
        }
        fn logs(fx: &[Effect]) -> Vec<&str> {
            fx.iter()
                .filter_map(|e| {
                    if let Effect::Log(m) = e {
                        Some(m.as_str())
                    } else {
                        None
                    }
                })
                .collect()
        }
        fn verdicts(fx: &[Effect]) -> Vec<Verdict> {
            fx.iter()
                .filter_map(|e| {
                    if let Effect::Verdict { state, .. } = e {
                        Some(*state)
                    } else {
                        None
                    }
                })
                .collect()
        }
    }

    // ddcwatch 1: a foreign reading is confirmed a second time, then the output is disabled once
    #[test]
    fn a_confirmed_foreign_reading_disables_the_output_once() {
        let mut r = Rig::new(&[Input(HDMI2), Input(HDMI2), Input(HDMI2)]);
        assert!(r.check(0).is_empty());
        assert!(r.cmds().is_empty(), "no command before the confirmation");
        assert_eq!(
            r.d.next_deadline(),
            Some(r.t0 + Duration::from_millis(1500))
        );
        assert!(
            r.deadline(1000).is_empty(),
            "the confirmation is not due yet"
        );
        let fx = r.deadline(1500);
        assert_eq!(r.cmds(), vec![false]);
        assert!(r.m.0.get(), "the output is marked as ours");
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Elsewhere]);
        assert_eq!(r.d.next_deadline(), None);
        // a further foreign reading changes nothing: the output is already off and ours
        r.check(2000);
        assert_eq!(r.cmds(), vec![false]);
    }

    // ddcwatch 2: HDMI-1 counts as foreign, the own input brings it back
    #[test]
    fn hdmi1_is_foreign_too_and_the_own_input_brings_the_output_back() {
        let mut r = Rig::new(&[Input(HDMI1), Input(HDMI1), Input(OWN)]);
        r.check(0);
        r.deadline(1500);
        assert_eq!(r.cmds(), vec![false]);
        let fx = r.check(3000);
        assert_eq!(r.cmds(), vec![false, true]);
        assert!(!r.m.0.get());
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Here]);
    }

    // ddcwatch 3: a reading that does not hold for the confirmation changes nothing
    #[test]
    fn a_reading_that_does_not_hold_changes_nothing() {
        let mut r = Rig::new(&[Input(HDMI2), Input(OWN)]);
        r.check(0);
        r.deadline(1500);
        assert!(r.cmds().is_empty());
        assert!(!r.m.0.get());
    }

    // ddcwatch 4 + 10: an unreadable display changes nothing, and says so once
    #[test]
    fn an_unreadable_display_changes_nothing_and_says_so_once() {
        let mut r = Rig::new(&[Unreadable]);
        let a = r.check(0);
        let b = r.check(1000);
        assert!(r.cmds().is_empty());
        assert_eq!(Rig::logs(&a).len(), 1);
        assert!(
            Rig::logs(&b).is_empty(),
            "a standing condition is logged once"
        );
        assert_eq!(
            r.d.next_deadline(),
            None,
            "nothing of ours: no give-up deadline"
        );
        assert_eq!(Rig::verdicts(&a), vec![Verdict::Unknown]);
    }

    // ddcwatch 5a: found off while the display shows this machine: switched on
    #[test]
    fn an_output_found_off_while_the_display_shows_this_machine_is_switched_on() {
        let mut r = Rig::new(&[Input(OWN)]);
        r.c.target.set(Target::Inactive);
        r.check(0);
        assert_eq!(r.cmds(), vec![true]);
    }

    // ddcwatch 5b: found off while the display shows another machine: adopted, no command, switched on later
    #[test]
    fn an_output_found_off_while_the_display_shows_another_machine_is_adopted() {
        let mut r = Rig::new(&[Input(HDMI2), Input(HDMI2), Input(OWN)]);
        r.c.target.set(Target::Inactive);
        r.check(0);
        r.deadline(1500);
        assert!(r.cmds().is_empty(), "adopted, not touched");
        assert!(r.m.0.get());
        r.check(3000);
        assert_eq!(r.cmds(), vec![true]);
        assert!(!r.m.0.get());
    }

    // ddcwatch 5c: the adopted marker is what lets the dock bring the output back without DDC
    #[test]
    fn an_adopted_output_is_brought_back_by_the_dock_when_the_display_is_unreadable() {
        let mut r = Rig::new(&[Input(HDMI2), Input(HDMI2), Unreadable]);
        r.c.target.set(Target::Inactive);
        r.check(0);
        r.deadline(1500);
        r.dock.0.set(true);
        r.check(3000);
        assert_eq!(r.cmds(), vec![true]);
    }

    // ddcwatch 6: never the only active output
    #[test]
    fn never_the_only_active_output() {
        let mut r = Rig::new(&[Input(HDMI2)]);
        r.c.others.set(0);
        r.check(0);
        let fx = r.deadline(1500);
        assert!(r.cmds().is_empty());
        assert!(Rig::logs(&fx)
            .iter()
            .any(|l| l.contains("only active output")));
        assert_eq!(
            Rig::verdicts(&fx),
            vec![Verdict::Elsewhere],
            "the verdict is about the display, not about whether we could act"
        );
    }

    // the compositor keeps the stored `disabled` for an absent output: while the marker is held, enable is sent for it too
    #[test]
    fn an_absent_output_is_enabled_only_while_the_marker_is_held() {
        let mut r = Rig::new(&[Input(OWN)]);
        r.c.target.set(Target::Absent);
        r.check(0);
        assert!(r.cmds().is_empty(), "absent and not ours: nothing to do");
        let mut r = Rig::new(&[Input(OWN)]);
        r.c.target.set(Target::Absent);
        r.m.0.set(true);
        r.check(0);
        assert_eq!(
            r.cmds(),
            vec![true],
            "absent but ours: the stored disable must not survive the next plug"
        );
        assert!(!r.m.0.get());
    }

    // ddcwatch 7: a reload re-enabled the output: repaired at once, no second confirmation
    #[test]
    fn a_reload_that_re_enabled_the_output_is_repaired_without_a_second_confirmation() {
        let mut r = Rig::new(&[Input(HDMI2)]);
        r.m.0.set(true); // ours from before
        r.check(0);
        assert_eq!(r.cmds(), vec![false]);
        assert_eq!(r.d.next_deadline(), None);
    }

    // ddcwatch 8: unreadable while ours, the dock is back: enabled at once
    #[test]
    fn unreadable_while_the_output_is_ours_and_the_dock_is_back_enables_it() {
        let mut r = Rig::new(&[Unreadable]);
        r.c.target.set(Target::Inactive);
        r.m.0.set(true);
        r.dock.0.set(true);
        let fx = r.check(0);
        assert_eq!(r.cmds(), vec![true]);
        assert!(!r.m.0.get());
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Here]);
    }

    // ddcwatch 9: unreadable, no dock: one give-up deadline, then enabled, then no flapping for the hold
    #[test]
    fn a_stuck_blind_spot_gives_up_once_and_does_not_flap() {
        let mut r = Rig::new(&[
            Unreadable,
            Unreadable,
            Unreadable,
            Input(HDMI2),
            Input(HDMI2),
            Input(HDMI2),
        ]);
        r.c.target.set(Target::Inactive);
        r.m.0.set(true);
        r.check(0);
        r.check(2000);
        r.check(4000);
        assert!(r.cmds().is_empty(), "no command before the give-up");
        assert_eq!(
            r.d.next_deadline(),
            Some(r.t0 + Duration::from_secs(12)),
            "one deadline, set by the first blind check"
        );
        let fx = r.deadline(12_000);
        assert_eq!(r.cmds(), vec![true]);
        assert!(Rig::logs(&fx).iter().any(|l| l.contains("no new disable")));
        // the display now reads foreign again: confirmed, but the hold keeps the output on
        r.check(13_000);
        let fx = r.deadline(14_500);
        assert_eq!(
            r.cmds(),
            vec![true],
            "still only the enable: the hold stops the next disable"
        );
        assert!(Rig::logs(&fx).iter().any(|l| l.contains("give-up hold")));
        // after the hold it may disable again
        r.s.push(&[Input(HDMI2), Input(HDMI2)]);
        r.check(12_000 + 1_800_000 + 1);
        r.deadline(12_000 + 1_800_000 + 2000);
        assert_eq!(r.cmds(), vec![true, false]);
    }

    // ddcwatch 11: the compositor refuses: no marker, tried again on the next event
    #[test]
    fn a_refused_disable_leaves_no_marker_and_is_retried() {
        let mut r = Rig::new(&[Input(HDMI2)]);
        r.c.refuse.set(true);
        r.check(0);
        r.deadline(1500);
        assert!(!r.m.0.get());
        assert!(r.cmds().is_empty());
        r.c.refuse.set(false);
        r.check(3000);
        r.deadline(4500);
        assert_eq!(r.cmds(), vec![false]);
    }

    // ddcwatch 12: the compositor is unreachable: no command, no marker
    #[test]
    fn an_unreachable_compositor_means_no_command_and_no_marker() {
        let mut r = Rig::new(&[Input(HDMI2)]);
        r.c.down.set(true);
        r.check(0);
        let fx = r.deadline(1500);
        assert!(!r.m.0.get());
        assert!(!Rig::logs(&fx).is_empty());
    }

    // ddcwatch 13: dry run
    #[test]
    fn a_dry_run_logs_and_changes_nothing() {
        let mut r = Rig::new(&[Input(HDMI2), Input(HDMI2), Input(OWN)]);
        r.d = Displays::new(Rules {
            dry_run: true,
            ..rules()
        });
        r.check(0);
        let fx = r.deadline(1500);
        assert!(r.cmds().is_empty());
        assert!(!r.m.0.get(), "a dry run leaves no marker");
        assert!(Rig::logs(&fx)
            .iter()
            .any(|l| l.contains("dry run: would disable")));
        r.check(3000);
        assert!(
            r.cmds().is_empty(),
            "still nothing sent when the own input comes back"
        );
        assert!(!r.m.0.get());
        assert!(
            !r.d.owns_in_memory(),
            "the in-memory ownership of a dry run is dropped like the real marker"
        );
    }

    // ddcwatch 18: a stale marker with the output on and the own input shown: dropped, no command
    #[test]
    fn a_stale_marker_is_dropped_without_a_command() {
        let mut r = Rig::new(&[Input(OWN)]);
        r.m.0.set(true);
        r.check(0);
        assert!(r.cmds().is_empty());
        assert!(!r.m.0.get());
    }

    // ddcwatch 19: the whole cold-start story with no hand step
    #[test]
    fn the_cold_start_story() {
        let mut r = Rig::new(&[
            Input(HDMI2),
            Input(HDMI2),
            Input(HDMI2),
            Unreadable,
            Input(OWN),
        ]);
        r.check(0);
        r.deadline(1500); // off
        r.check(2000); // stays
        r.check(3000); // unreadable, not blind-able: the dock is absent, below the give-up
        r.check(4000); // the laptop shows: on
        assert_eq!(r.cmds(), vec![false, true]);
        // a reload re-applied every output block: the next check repairs it (the display shows another machine again)
        r.c.target.set(Target::Active);
        r.m.0.set(true);
        r.s.push(&[Input(HDMI2)]);
        r.check(10_000);
        assert_eq!(r.cmds(), vec![false, true, false]);
    }

    // the human's pin: whatever the display shows, the output stays on
    #[test]
    fn a_pin_keeps_the_output_on_and_brings_it_back() {
        let mut r = Rig::new(&[Input(HDMI2), Input(HDMI2)]);
        r.check(0);
        r.deadline(1500);
        assert_eq!(r.cmds(), vec![false]);
        r.d.set_pin(true);
        r.check(3000);
        assert_eq!(
            r.cmds(),
            vec![false, true],
            "pinned: the output is switched back on at once"
        );
        r.s.push(&[Input(HDMI2)]);
        r.check(4000);
        assert_eq!(
            r.d.next_deadline(),
            None,
            "pinned: no confirmation is even started"
        );
        assert_eq!(r.cmds(), vec![false, true]);
        r.d.set_pin(false);
        r.s.push(&[Input(HDMI2), Input(HDMI2)]);
        r.check(5000);
        r.deadline(6500);
        assert_eq!(
            r.cmds(),
            vec![false, true, false],
            "unpinned: the rules apply again"
        );
    }

    // actuator none: only verdicts, never a command
    #[test]
    fn without_an_actuator_only_verdicts_are_published() {
        let s = Sens::new(&[Input(HDMI2), Input(HDMI2), Input(OWN)]);
        let dock = D(Cell::new(false));
        let m = M(Cell::new(false));
        let t0 = Instant::now();
        let mut d = Displays::new(rules());
        let env = |ms| Env {
            now: t0 + Duration::from_millis(ms),
            sensor: &s,
            comp: None,
            dock: &dock,
            marker: &m,
        };
        d.check(&env(0));
        let fx = d.on_deadline(&env(1500));
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Elsewhere]);
        let fx = d.check(&env(3000));
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Here]);
        assert!(!m.0.get());
    }

    // actuator none, display unreadable: the dock's hub decides (the monitor does not answer DDC/CI on a port it is not showing)
    #[test]
    fn without_an_actuator_an_unreadable_display_is_decided_by_the_dock() {
        let s = Sens::new(&[Unreadable]);
        let dock = D(Cell::new(false));
        let m = M(Cell::new(false));
        let t0 = Instant::now();
        let mut d = Displays::new(rules());
        let env = |ms| Env {
            now: t0 + Duration::from_millis(ms),
            sensor: &s,
            comp: None,
            dock: &dock,
            marker: &m,
        };
        let fx = d.check(&env(0));
        assert_eq!(
            Rig::verdicts(&fx),
            vec![Verdict::Elsewhere],
            "no hub, no reading: the KVM is elsewhere"
        );
        assert!(
            fx.iter().any(|e| matches!(e, Effect::Verdict { cause, .. } if cause.contains("hub is not on this machine"))),
            "{fx:?}"
        );
        dock.0.set(true);
        let fx = d.check(&env(1000));
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Here], "the hub arrived");
        dock.0.set(false);
        let fx = d.check(&env(2000));
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Elsewhere], "the hub left");
        assert!(
            d.next_deadline().is_none(),
            "no give-up timer: nothing is held off"
        );
        assert!(!m.0.get(), "no marker: nothing of ours");
    }

    // a readable monitor outranks the hub, also without an actuator
    #[test]
    fn without_an_actuator_a_reading_outranks_the_dock() {
        let s = Sens::new(&[Input(OWN), Unreadable]);
        let dock = D(Cell::new(false));
        let m = M(Cell::new(false));
        let t0 = Instant::now();
        let mut d = Displays::new(rules());
        let env = |ms| Env {
            now: t0 + Duration::from_millis(ms),
            sensor: &s,
            comp: None,
            dock: &dock,
            marker: &m,
        };
        let fx = d.check(&env(0));
        assert_eq!(Rig::verdicts(&fx), vec![Verdict::Here], "own input, no hub");
        let fx = d.check(&env(1000));
        assert_eq!(
            Rig::verdicts(&fx),
            vec![Verdict::Elsewhere],
            "unreadable and no hub"
        );
    }

    // a machine WITH an actuator keeps the cautious rule: unreadable and no hub is unknown, never "elsewhere"
    #[test]
    fn with_an_actuator_an_unreadable_display_without_a_dock_stays_unknown() {
        let mut r = Rig::new(&[Unreadable]);
        let a = r.check(0);
        assert_eq!(Rig::verdicts(&a), vec![Verdict::Unknown]);
        assert!(r.cmds().is_empty());
    }

    // the evidence behind an unchanged verdict follows the latest reading, silently
    #[test]
    fn the_cause_follows_the_latest_evidence_without_a_new_verdict() {
        let mut r = Rig::new(&[Unreadable, Input(OWN), Input(OWN)]);
        r.dock.0.set(true);
        let a = r.check(0);
        assert_eq!(Rig::verdicts(&a), vec![Verdict::Here]);
        let b = r.check(1000);
        assert!(Rig::verdicts(&b).is_empty(), "same verdict: no signal");
        assert!(
            b.iter()
                .any(|e| matches!(e, Effect::Evidence(c) if c.contains("shows input 0x1b"))),
            "{b:?}"
        );
        let c = r.check(2000);
        assert!(
            c.iter().all(|e| !matches!(e, Effect::Evidence(_))),
            "the same evidence twice: nothing"
        );
    }

    // verdicts are published on change only
    #[test]
    fn a_verdict_is_published_on_change_only() {
        let mut r = Rig::new(&[Input(OWN)]);
        let a = r.check(0);
        let b = r.check(1000);
        assert_eq!(Rig::verdicts(&a), vec![Verdict::Here]);
        assert!(Rig::verdicts(&b).is_empty());
    }

    // a reading in the middle of a confirmation that turns to the own input cancels it
    #[test]
    fn the_own_input_cancels_a_pending_confirmation() {
        let mut r = Rig::new(&[Input(HDMI2), Input(OWN)]);
        r.check(0);
        assert!(r.d.next_deadline().is_some());
        r.check(500);
        assert_eq!(r.d.next_deadline(), None);
    }
}

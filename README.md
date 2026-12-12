# ckvm

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

Which physical machine has a device, decided from **this machine's own sensors only**, and the actions that follow.
Layer 2 of a small desk suite (cddc senses, ckvm decides who has what, cwhr decides where the human is, cdsk knows the
location). Nothing here talks to another machine.

The **displays** category is first: when a shared monitor (one with its own KVM) shows another machine, ckvm takes this
machine's compositor output for it away, so workspaces and the keyboard focus do not sit on a screen nobody looks at; when
the monitor shows this machine again, it puts the output back. It replaces the polling script this was before.

```console
$ cargo build && cargo test
$ ckvm --config config.json daemon        # D-Bus: ch.corbet.Ckvm1 on the session bus
$ ckvm verdicts
{"category":"displays","device":"dell-u4323qe","state":"here"}
$ ckvm explain dell-u4323qe
$ ckvm pin dell-u4323qe on                # the human always wins: keep the output on, whatever the evidence says
$ ckvm pin dell-u4323qe auto
```

## Rules (the displays driver)

* The output is disabled only on a **positive foreign reading**, confirmed by a second reading after a delay (a KVM can
  answer with the new input a moment before the old signal is gone), with **another output active**, and never when it
  is the only one.
* The monitor shows this machine (any input that is not foreign) and the output is off: it is switched on, whoever
  switched it off. A marker (a file in a tmpfs directory) says the output is held off by this daemon.
* An **unreadable** monitor changes nothing. While the output is held off and the monitor cannot be read, the dock's USB
  devices reappearing on this machine (the KVM moves the hub together with the video input) switch it on; otherwise a
  one-shot give-up deadline does, and the output is not disabled again for a hold period (bounded flapping, never a
  stuck dark screen).
* A **pin** keeps the output on and wins over every rule.
* With no `output` configured (the actuator is `none`) the driver only publishes verdicts and never sends a command.
* With the actuator `none` and the monitor **unreadable**, the dock's hub decides: on this machine's buses it says `here`,
  gone it says `elsewhere` (a readable monitor always outranks it). Measured 2026-11-10: a monitor does not answer DDC/CI
  over a port it is not displaying, so a machine that sees it only on its own port is blind exactly while the KVM is
  elsewhere, and the hub (which the KVM moves with the video input) is the only positive evidence left. A machine with an
  actuator keeps the cautious rule above: unreadable and no hub is `unknown`.
* The output is addressed by **identity** (`make model serial`), as ONE argument: `scrollmsg 'output "Dell Inc. DELL U4323QE DPMH1P3" disable'`.

## Events, never an interval

An evaluation happens on: a change published by cddc (`InputChanged`), a usb add/remove of the declared dock (udev), a
compositor output event (a `reload` re-applies every output block and would re-enable an output we hold off: the event
repairs it), and start. A burst of events is one evaluation (debounce 700 ms, never later than 3 s after its first). The
only timers are the two one-shot deadlines (the confirmation, the give-up). If cddc is not running a reading is simply
"unreadable", and when cddc starts its first announcement makes ckvm look again.

## Locations (cdsk, first form: declared data and one rule)

A **location** is where this machine is, recognised by a recipe in the configuration (`locations`): several named pieces of
evidence, each a conjunction of facts the machine can sense, and a quorum `need`. The home desk is 2 of 3 of {the dock's USB
hub, the Dell's EDID, the home network = SSID **and** the gateway's hardware address}.

```json
{"id":"home-desk","need":2,"evidence":[
  {"name":"dock","usb":["17e9:6000"]},
  {"name":"screen","display":"Dell Inc. DELL U4323QE DPMH1P3"},
  {"name":"network","ssid":"CORBET","gateway_mac":"1c:ed:6f:82:14:65"}]}
```

* `here` when `need` pieces match; `elsewhere` only when `need` is out of reach even if every unknown matched; else `unknown`. A
  fact nobody could read is unknown, never "no": a missing sensor cannot move a machine out of its location, and one matching
  sensor is a hint, never a move.
* **Never an IP.** The recipe has no field for an address (unknown keys are refused, a `gateway_mac` that is not a hardware
  address is refused at load): the home IP changes daily. An access point that broadcasts the home name behind another router is
  not the home network (the SSID alone is a name anyone can broadcast).
* A gateway not resolved yet is unknown (every new connection starts that way); not being on Wi-Fi is a reading, and it is a no.
* Today this is **data and the rule only**: `ckvm locate` evaluates the declared locations against facts given on the command line
  (a class you do not name is unknown, `none` names it empty), no sensor, no daemon, no bus category yet.

```console
$ ckvm locate --usb 17e9:6000 --display "Dell Inc. DELL U4323QE DPMH1P3" --ssid CORBET --gateway-mac 1C:ED:6F:82:14:65
{"location":"home-desk","state":"here","need":2,"yes":["dock","screen","network"],"no":[],"unknown":[],"evidence":[...]}
```

## Configuration

```json
{
  "scrollmsg": "scrollmsg",
  "udevadm": "udevadm",
  "state_dir": "$XDG_RUNTIME_DIR/ckvm",
  "displays": [
    {
      "id": "dell-u4323qe",
      "cddc_display": "dell-u4323qe",
      "output": "Dell Inc. DELL U4323QE DPMH1P3",
      "foreign_inputs": ["0x11", "0x12"],
      "dock_usb": ["17e9:6000"]
    }
  ]
}
```

`state_dir` (where the "output is held off by this daemon" markers live; a tmpfs) may start with `$XDG_RUNTIME_DIR`.
`desk_socket` (optional, an absolute path) serves the desk socket, see below.
`foreign_inputs` are the monitor inputs that mean "another machine" (`0x12` and `18` are one code). Omit `output` for a
machine that must never act on the display.

## Bus interface (`ch.corbet.Ckvm1`, `/ch/corbet/Ckvm1`)

| member | |
|---|---|
| `Verdicts() -> a(sss)` | category, device, state: `here`, `elsewhere` or `unknown` (about this machine only) |
| `Explain(s device) -> s` | the last cause, and whether the human pinned it |
| `Pin(s device, s mode)` | `on` or `auto` |
| signal `VerdictChanged(s category, s device, s state, s cause)` | |

## The desk socket (`desk_socket`, `ckvm desk`)

The one crossing of the suite, inside ONE physical machine: a container gets no kernel uevents and no i2c nodes, so it
cannot sense the monitor's KVM itself, but the machine it lives on can. That machine's ckvm serves a Unix socket in a
directory both share (directory 0700, socket 0600, created by the daemon); a reader in the container follows it. No
network, no TLS. The wire is one JSON object per line, server to client only (the server never reads, so nothing a
client sends changes anything):

```
{"t":"snapshot","verdicts":[{"category":"displays","device":"dell-u4323qe","state":"here","cause":"..."}]}   on connect
{"t":"verdict","category":"displays","device":"dell-u4323qe","state":"elsewhere","cause":"..."}             every change
```

A connection that drops means "the sensor is gone": a reader must treat every device as `unknown` = present.
`ckvm::desk::follow` does that for library users (a `Lost` event per loss, a bounded reconnect backoff, a reconnect re-reads
the snapshot); the CLI `ckvm desk [--socket PATH] [--once]` prints the stream (`{"t":"lost"}` on a loss) and defaults
to `$XDG_STATE_HOME/ckvm/desk.sock`, else `~/.local/state/ckvm/desk.sock`. At most 8 readers; a path that cannot be
served is logged and the bus keeps working; a live socket of another daemon is never taken over.

## Safety

`#![forbid(unsafe_code)]`; no network; the only commands it ever sends are `output "<identity>" enable|disable` to the
compositor, and only under the rules above. `--dry-run` reads everything, logs what it would change and changes nothing.

## Releases

Each release is one static Linux binary, `ckvm-v<version>-x86_64-unknown-linux-musl`, with a `SHA256SUMS` file, on the
forge's release page. It needs no libraries at run time: download it, compare the checksum, and run it (`ckvm --version`
names the release). A release is built from the tagged commit by `.ci/release-build.sh`, only when one is dispatched.

License: LGPL-3.0-only WITH LGPL-3.0-linking-exception, see `LICENSE.md`.

//! ckvm: which physical machine has a device, decided from this machine's own sensors only, and the
//! actions that follow. Layer 2 of the desk suite (cddc, ckvm, cwhr, cdsk). The displays category
//! is first: it keeps the compositor's output for the shared monitor in step with what the monitor
//! displays. Nothing here talks to another machine.
#![forbid(unsafe_code)]

pub mod cddc;
pub mod config;
pub mod dbus;
pub mod desk;
pub mod dock;
pub mod engine;
pub mod location;
pub mod scroll;
pub mod service;

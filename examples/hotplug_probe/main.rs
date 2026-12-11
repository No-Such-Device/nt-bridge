//! How CoreMIDI shows devices coming and going (spec §12, hotplug).
//! - `watch SECS`: print the sources when they change, with no run loop
//!   (they never do: a process needs a run loop to see changes).
//! - `runloop SECS`: the same with a client on a run-loop thread, printing
//!   its notifications.
//! - `virtual SECS`: create a virtual source for that long.
//! - `reboot`: reboot the NT on SysEx ID 0 (its USB goes for ~250 ms).
//! - `send F0 .. F7`: send raw bytes, given in hex, to the NT.
//!
//! CoreMIDI only: elsewhere it says so and exits.

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("hotplug_probe probes CoreMIDI and runs on macOS only");
    std::process::exit(1);
}

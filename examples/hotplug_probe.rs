//! How CoreMIDI shows devices coming and going (spec §12, hotplug).
//! - `watch SECS`: print the sources when they change, with no run loop
//!   (they never do: a process needs a run loop to see changes).
//! - `runloop SECS`: the same with a client on a run-loop thread, printing
//!   its notifications.
//! - `virtual SECS`: create a virtual source for that long.
//! - `reboot`: reboot the NT on SysEx ID 0 (its USB goes for ~250 ms).
//! - `send F0 .. F7`: send raw bytes, given in hex, to the NT.
#![allow(non_upper_case_globals)]

use midir::{MidiInput, MidiOutput};
use std::time::{Duration, Instant};

fn names() -> Vec<String> {
    let mi = MidiInput::new("probe").unwrap();
    let mut v: Vec<String> = mi
        .ports()
        .iter()
        .filter_map(|p| mi.port_name(p).ok())
        .collect();
    // The sources by CoreMIDI: offline flags of endpoint and device.
    // SAFETY: plain CoreMIDI enumeration.
    unsafe {
        use coremidi_sys::*;
        for i in 0..MIDIGetNumberOfSources() {
            let src = MIDIGetSource(i);
            let mut off = -1;
            MIDIObjectGetIntegerProperty(src, kMIDIPropertyOffline, &mut off);
            let mut entity = 0;
            MIDIEndpointGetEntity(src, &mut entity);
            let mut doff = -1;
            if entity != 0 {
                let mut device = 0;
                MIDIEntityGetDevice(entity, &mut device);
                MIDIObjectGetIntegerProperty(device, kMIDIPropertyOffline, &mut doff);
            }
            v.push(format!("src{i}:off={off},devoff={doff}"));
        }
    }
    v
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10);
    match args.get(1).map(String::as_str) {
        Some("reboot") => {
            // A plain reboot of the NT on SysEx ID 0: its USB goes and returns.
            let mo = MidiOutput::new("probe-r").unwrap();
            let port = mo
                .ports()
                .into_iter()
                .find(|p| mo.port_name(p).is_ok_and(|n| n.starts_with("disting NT")))
                .expect("an NT");
            let mut c = mo.connect(&port, "probe-r").unwrap();
            c.send(&[0xF0, 0x00, 0x21, 0x27, 0x6D, 0x00, 0x7F, 0xF7])
                .unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
        Some("send") => {
            // Raw bytes to the NT, given as hex: hotplug_probe send F0...F7
            let bytes: Vec<u8> = args[2..]
                .iter()
                .map(|h| u8::from_str_radix(h, 16).expect("hex bytes"))
                .collect();
            let mo = MidiOutput::new("probe-s").unwrap();
            let port = mo
                .ports()
                .into_iter()
                .find(|p| mo.port_name(p).is_ok_and(|n| n.starts_with("disting NT")))
                .expect("an NT");
            let mut c = mo.connect(&port, "probe-s").unwrap();
            c.send(&bytes).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
        Some("virtual") => {
            #[cfg(unix)]
            {
                use midir::os::unix::VirtualOutput;
                let _port = MidiOutput::new("probe-v")
                    .unwrap()
                    .create_virtual("hotplug probe")
                    .unwrap();
                std::thread::sleep(Duration::from_secs(secs));
            }
        }
        Some(mode) => {
            if mode == "runloop" {
                std::thread::spawn(|| unsafe {
                    use core_foundation_sys::runloop::CFRunLoopRun;
                    use coremidi_sys::*;
                    unsafe extern "C" fn notify(
                        m: *const MIDINotification,
                        _: *mut std::ffi::c_void,
                    ) {
                        let t = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis()
                            % 100_000;
                        let id = unsafe { (*m).messageID } as u32;
                        match id {
                            kMIDIMsgObjectAdded | kMIDIMsgObjectRemoved => {
                                let n = unsafe { &*(m as *const MIDIObjectAddRemoveNotification) };
                                let mut uid = 0;
                                let st = unsafe {
                                    MIDIObjectGetIntegerProperty(
                                        n.child,
                                        kMIDIPropertyUniqueID,
                                        &mut uid,
                                    )
                                };
                                println!(
                                    "  {t} {} parent type {} child type {} uid {uid} (status {st}) sources now {}",
                                    if id == kMIDIMsgObjectAdded {
                                        "added"
                                    } else {
                                        "removed"
                                    },
                                    n.parentType,
                                    n.childType,
                                    unsafe { MIDIGetNumberOfSources() }
                                );
                            }
                            kMIDIMsgPropertyChanged => {
                                let n =
                                    unsafe { &*(m as *const MIDIObjectPropertyChangeNotification) };
                                let mut buf = [0i8; 256];
                                unsafe {
                                    core_foundation_sys::string::CFStringGetCString(
                                        n.propertyName,
                                        buf.as_mut_ptr(),
                                        256,
                                        core_foundation_sys::string::kCFStringEncodingUTF8,
                                    )
                                };
                                let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
                                let mut v = -1;
                                unsafe {
                                    MIDIObjectGetIntegerProperty(
                                        n.object,
                                        kMIDIPropertyOffline,
                                        &mut v,
                                    )
                                };
                                println!(
                                    "  {t} property {:?} of type {} now {v}",
                                    name, n.objectType
                                );
                            }
                            _ => println!("  {t} notification {id}"),
                        }
                    }
                    let mut client = 0;
                    let name = core_foundation_sys::string::CFStringCreateWithCString(
                        std::ptr::null(),
                        c"probe-watch".as_ptr(),
                        core_foundation_sys::string::kCFStringEncodingUTF8,
                    );
                    MIDIClientCreate(name, Some(notify), std::ptr::null_mut(), &mut client);
                    CFRunLoopRun();
                });
                std::thread::sleep(Duration::from_millis(200));
            }
            let start = Instant::now();
            let mut last = Vec::new();
            while start.elapsed() < Duration::from_secs(secs) {
                let n = names();
                if n != last {
                    println!("{:>5} ms {:?}", start.elapsed().as_millis(), n);
                    last = n;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        None => {}
    }
}

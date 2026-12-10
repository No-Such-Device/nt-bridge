//! macOS: NT identity and MIDI setup notifications from CoreMIDI.
//! USB serial numbers live in the CoreMIDI device property `SerialNumber`.

use super::{SetupEvent, UsbNt};
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::string::{
    CFStringCreateWithCString, CFStringGetCString, CFStringRef, kCFStringEncodingUTF8,
};
use coremidi_sys::*;
use std::ffi::CString;
use tokio::sync::mpsc;

/// Endpoint names that mark a disting NT.
const NT_PORT: &str = "disting NT";

fn cf_to_string(s: CFStringRef) -> Option<String> {
    let mut buf = vec![0 as std::ffi::c_char; 4096];
    // SAFETY: `s` is a valid CFString and `buf` is writable for its length.
    let ok =
        unsafe { CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as _, kCFStringEncodingUTF8) };
    if ok == 0 {
        return None;
    }
    // SAFETY: on success CFStringGetCString wrote a NUL-terminated string into `buf`.
    let c = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(c.to_string_lossy().into_owned())
}

fn string_prop(o: MIDIObjectRef, key: CFStringRef) -> Option<String> {
    let mut s: CFStringRef = std::ptr::null();
    // SAFETY: `o` is a CoreMIDI object ref; `s` receives a +1 CFString or stays null.
    let status = unsafe { MIDIObjectGetStringProperty(o, key, &mut s) };
    if status != 0 || s.is_null() {
        return None;
    }
    let r = cf_to_string(s);
    // SAFETY: we own the +1 reference returned above.
    unsafe { CFRelease(s as CFTypeRef) };
    r
}

fn named_prop(o: MIDIObjectRef, name: &str) -> Option<String> {
    let c = CString::new(name).ok()?;
    // SAFETY: `c` is a valid NUL-terminated UTF-8 string.
    let key =
        unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), kCFStringEncodingUTF8) };
    if key.is_null() {
        return None;
    }
    let r = string_prop(o, key);
    // SAFETY: we created `key`.
    unsafe { CFRelease(key as CFTypeRef) };
    r
}

fn unique_id(o: MIDIObjectRef) -> Option<u32> {
    let mut v = 0i32;
    // SAFETY: `o` is a CoreMIDI object ref and `v` is writable.
    (unsafe { MIDIObjectGetIntegerProperty(o, kMIDIPropertyUniqueID, &mut v) } == 0)
        .then_some(v as u32)
}

/// Every NT source endpoint, paired with the destination on the same entity.
pub fn list() -> Vec<UsbNt> {
    let mut nts = Vec::new();
    // SAFETY: plain CoreMIDI enumeration calls on refs CoreMIDI returned.
    unsafe {
        for i in 0..MIDIGetNumberOfSources() {
            let src = MIDIGetSource(i);
            let Some(name) = string_prop(src, kMIDIPropertyName) else {
                continue;
            };
            if !name.starts_with(NT_PORT) {
                continue;
            }
            let mut entity: MIDIEntityRef = 0;
            if MIDIEndpointGetEntity(src, &mut entity) != 0 || entity == 0 {
                continue;
            }
            let mut device: MIDIDeviceRef = 0;
            MIDIEntityGetDevice(entity, &mut device);
            if MIDIEntityGetNumberOfDestinations(entity) == 0 {
                continue;
            }
            let dst = MIDIEntityGetDestination(entity, 0);
            let (Some(src_id), Some(dst_id)) = (unique_id(src), unique_id(dst)) else {
                continue;
            };
            let serial = if device != 0 {
                named_prop(device, "SerialNumber").filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let device_unique_id =
                if device != 0 { unique_id(device) } else { None }.unwrap_or(src_id);
            nts.push(UsbNt {
                port_name: name,
                serial,
                device_unique_id,
                input_id: src_id.to_string(),
                output_id: dst_id.to_string(),
            });
        }
    }
    nts
}

unsafe extern "C" fn notified(m: *const MIDINotification, tx: *mut std::ffi::c_void) {
    // SAFETY: CoreMIDI passes a valid notification, and `tx` is the sender
    // leaked in `watch`, which lives as long as the process.
    let (id, tx) = unsafe {
        (
            (*m).messageID as u32,
            &*(tx as *const mpsc::UnboundedSender<SetupEvent>),
        )
    };
    let event = if id == kMIDIMsgSetupChanged {
        SetupEvent::Changed
    } else if id == kMIDIMsgObjectAdded || id == kMIDIMsgObjectRemoved {
        // SAFETY: these messages are add/remove notifications.
        let n = unsafe { &*(m as *const MIDIObjectAddRemoveNotification) };
        // The removed source's ID can still be read here, while its `Offline`
        // flag cannot be trusted yet inside the notification.
        if n.childType != kMIDIObjectType_Source {
            return;
        }
        let Some(uid) = unique_id(n.child) else {
            return;
        };
        if id == kMIDIMsgObjectAdded {
            SetupEvent::SourceAdded(uid.to_string())
        } else {
            SetupEvent::SourceRemoved(uid.to_string())
        }
    } else {
        return;
    };
    if tx.send(event).is_err() {
        // Receiver dropped: stop this thread's run loop so the client and sender clean up.
        // SAFETY: called on the run-loop thread created by `watch`.
        unsafe {
            core_foundation_sys::runloop::CFRunLoopStop(
                core_foundation_sys::runloop::CFRunLoopGetCurrent(),
            );
        }
    }
}

/// A thread with a CoreMIDI client and a run loop serving it, for the
/// life of the process.
pub fn watch() -> Option<mpsc::UnboundedReceiver<SetupEvent>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("midi-setup".into())
        .spawn(move || {
            let tx = Box::into_raw(Box::new(tx));
            let name = CString::new("nt-bridge-watch").expect("no NUL");
            let mut client: MIDIClientRef = 0;
            // SAFETY: `name` is a valid C string; `cf` is checked before use
            // and released after; `tx` stays valid while the client lives.
            let status = unsafe {
                let cf = CFStringCreateWithCString(
                    std::ptr::null(),
                    name.as_ptr(),
                    kCFStringEncodingUTF8,
                );
                if cf.is_null() {
                    -1
                } else {
                    let s = MIDIClientCreate(cf, Some(notified), tx.cast(), &mut client);
                    CFRelease(cf as CFTypeRef);
                    s
                }
            };
            let _ = ready_tx.send(status == 0);
            if status == 0 {
                // SAFETY: runs this thread's run loop, which serves the client.
                unsafe { core_foundation_sys::runloop::CFRunLoopRun() };
                // SAFETY: the client was created above.
                unsafe { MIDIClientDispose(client) };
            }
            // SAFETY: from Box::into_raw above; the client that used it is gone.
            drop(unsafe { Box::from_raw(tx) });
        })
        .ok()?;
    ready.recv().ok()?.then_some(rx)
}

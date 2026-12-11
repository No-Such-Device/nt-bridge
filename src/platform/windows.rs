//! Windows: NT identity from the Configuration Manager, and MIDI setup
//! notifications from device-interface arrivals and removals.
//!
//! midir's WinMM ports carry their device interface path as ID. An NT port
//! is one whose name contains "disting NT", as on macOS. Its serial number
//! is in the instance ID of the USB device `USB\VID_3773&PID_0001\<serial>`;
//! the port's device node and that USB device share a container ID, the
//! one Windows gives every device node of one physical device.
//!
//! Checked on the NT from Windows 11 25H2 (2026-12-10): midir's port ID is
//! the USB interface's KS path, in lower case, the same for input and
//! output, and the interface shares the USB device's container.

use super::{SetupEvent, UsbNt};
use midir::{MidiInput, MidiOutput};
use tokio::sync::mpsc;
use tracing::warn;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_Get_Device_Interface_PropertyW,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CM_NOTIFY_ACTION,
    CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
    CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CONFIGRET, CR_BUFFER_SMALL,
    CR_SUCCESS, HCMNOTIFICATION,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROPTYPE,
};
use windows::Win32::Foundation::DEVPROPKEY;
use windows::core::{GUID, PCWSTR};

/// Port names that mark a disting NT.
const NT_PORT: &str = "disting NT";

/// The instance-ID prefix of an NT's USB device (Expert Sleepers' vendor ID,
/// the disting NT's product ID). Instance IDs are compared without case.
const NT_USB_PREFIX: &str = "USB\\VID_3773&PID_0001\\";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The strings of a `REG_MULTI_SZ`-style buffer: NUL-separated, ending with
/// an empty one.
fn multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// For an NT's USB instance ID, its serial number, if the device has one.
/// Without one, Windows makes the last part up, with `&` in it.
fn nt_serial(instance_id: &str) -> Option<Option<String>> {
    let head = instance_id.get(..NT_USB_PREFIX.len())?;
    if !head.eq_ignore_ascii_case(NT_USB_PREFIX) {
        return None;
    }
    let rest = &instance_id[NT_USB_PREFIX.len()..];
    Some((!rest.is_empty() && !rest.contains('&')).then(|| rest.to_string()))
}

/// A device property, by the usual two calls: the size, then the value.
fn property(
    get: impl Fn(Option<*mut u8>, *mut u32, *mut DEVPROPTYPE) -> CONFIGRET,
) -> Option<Vec<u8>> {
    let mut ty = DEVPROPTYPE(0);
    let mut size = 0u32;
    if get(None, &mut size, &mut ty) != CR_BUFFER_SMALL {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    (get(Some(buf.as_mut_ptr()), &mut size, &mut ty) == CR_SUCCESS).then_some(buf)
}

fn devnode_property(devinst: u32, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    // SAFETY: the buffer and size pointers come from `property`, which sizes
    // the buffer from the first call.
    property(|buf, size, ty| unsafe { CM_Get_DevNode_PropertyW(devinst, key, ty, buf, size, 0) })
}

fn guid(bytes: &[u8]) -> Option<GUID> {
    // SAFETY: GUID is plain data of 16 bytes; read_unaligned copes with any
    // alignment of the buffer.
    (bytes.len() == 16).then(|| unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<GUID>()) })
}

fn utf16_string(bytes: &[u8]) -> String {
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&wide)
}

/// The device node of a device instance ID.
fn devnode(instance_id: &str) -> Option<u32> {
    let id = wide(instance_id);
    let mut devinst = 0u32;
    // SAFETY: `id` is NUL-terminated and outlives the call.
    let r =
        unsafe { CM_Locate_DevNodeW(&mut devinst, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) };
    (r == CR_SUCCESS).then_some(devinst)
}

fn container(devinst: u32) -> Option<GUID> {
    guid(&devnode_property(devinst, &DEVPKEY_Device_ContainerId)?)
}

/// The container of the device behind a device interface path.
fn interface_container(path: &str) -> Option<GUID> {
    let p = wide(path);
    // SAFETY: `p` is NUL-terminated and outlives the calls; buffers come
    // from `property`.
    let instance = property(|buf, size, ty| unsafe {
        CM_Get_Device_Interface_PropertyW(
            PCWSTR(p.as_ptr()),
            &DEVPKEY_Device_InstanceId,
            ty,
            buf,
            size,
            0,
        )
    })?;
    container(devnode(&utf16_string(&instance))?)
}

/// The NTs on USB now: container and serial number of each.
fn usb_nts() -> Vec<(Option<GUID>, Option<String>)> {
    let filter = wide("USB");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    // SAFETY: `filter` is NUL-terminated; `len` receives the list's length.
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(filter.as_ptr()), flags) }
        != CR_SUCCESS
    {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` is as long as the size call said.
    if unsafe { CM_Get_Device_ID_ListW(PCWSTR(filter.as_ptr()), &mut buf, flags) } != CR_SUCCESS {
        return Vec::new();
    }
    multi_sz(&buf)
        .into_iter()
        .filter_map(|id| {
            let serial = nt_serial(&id)?;
            Some((devnode(&id).and_then(container), serial))
        })
        .collect()
}

/// Every NT input port, paired with the output port of the same name.
pub fn list() -> Vec<UsbNt> {
    let (Ok(mi), Ok(mo)) = (MidiInput::new("nt-bridge"), MidiOutput::new("nt-bridge")) else {
        return Vec::new();
    };
    let usb = usb_nts();
    let mut outs: Vec<(String, String)> = mo
        .ports()
        .iter()
        .filter_map(|p| Some((mo.port_name(p).ok()?, p.id())))
        .filter(|(name, _)| name.contains(NT_PORT))
        .collect();
    let mut nts = Vec::new();
    for p in mi.ports() {
        let Ok(name) = mi.port_name(&p) else {
            continue;
        };
        if !name.contains(NT_PORT) {
            continue;
        }
        let Some(idx) = outs.iter().position(|(n, _)| *n == name) else {
            continue;
        };
        let (_, output_id) = outs.remove(idx);
        let input_id = p.id();
        let by_container =
            interface_container(&input_id).and_then(|c| usb.iter().find(|(uc, _)| *uc == Some(c)));
        // Without a container to go by, a lone NT on USB is this one.
        let serial = match (by_container, usb.as_slice()) {
            (Some((_, serial)), _) => serial.clone(),
            (None, [(_, serial)]) => serial.clone(),
            (None, _) => None,
        };
        nts.push(UsbNt {
            port_name: name,
            serial,
            device_unique_id: 0,
            input_id,
            output_id,
        });
    }
    nts
}

/// Device interfaces that may be MIDI ports: an NT's own (USB vendor and
/// product in the path), and Windows MIDI Services' (`midi` in the path).
fn may_be_midi(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("vid_3773&pid_0001") || p.contains("midi")
}

unsafe extern "system" fn notified(
    _handle: HCMNOTIFICATION,
    context: *const std::ffi::c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // SAFETY: `context` is the sender leaked in `watch`, alive for the life
    // of the process; `data` is a device-interface event, whose symbolic
    // link is a NUL-terminated string that runs past the struct.
    let (tx, path) = unsafe {
        let tx = &*(context as *const mpsc::UnboundedSender<SetupEvent>);
        let mut p = (*data).u.DeviceInterface.SymbolicLink.as_ptr();
        let mut link = Vec::new();
        while *p != 0 {
            link.push(*p);
            p = p.add(1);
        }
        (tx, String::from_utf16_lossy(&link))
    };
    // Windows writes these paths in upper case (`\\?\USB#VID_3773...\GLOBAL`),
    // midir's port IDs in lower case; the paths themselves ignore case. So
    // lower it, or a removed port would never match the source that went.
    let path = path.to_ascii_lowercase();
    if !may_be_midi(&path) {
        return 0;
    }
    let event = if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL {
        SetupEvent::SourceAdded(path)
    } else if action == CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL {
        SetupEvent::SourceRemoved(path)
    } else {
        return 0;
    };
    let _ = tx.send(event);
    let _ = tx.send(SetupEvent::Changed);
    0
}

/// Device-interface notifications for the life of the process. Windows
/// calls `notified` on threads of its own.
pub fn watch() -> Option<mpsc::UnboundedReceiver<SetupEvent>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let tx = Box::into_raw(Box::new(tx));
    let filter = CM_NOTIFY_FILTER {
        cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        ..Default::default()
    };
    let mut handle = HCMNOTIFICATION(std::ptr::null_mut());
    // SAFETY: `filter` is a valid filter; `tx` stays valid for the life of
    // the process, as the registration does.
    let r =
        unsafe { CM_Register_Notification(&filter, Some(tx.cast()), Some(notified), &mut handle) };
    if r != CR_SUCCESS {
        warn!(code = r.0, "cannot watch for NTs coming and going");
        // SAFETY: from Box::into_raw above; nothing else holds it.
        drop(unsafe { Box::from_raw(tx) });
        return None;
    }
    Some(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nt_instance_id_gives_its_serial() {
        assert_eq!(
            nt_serial("USB\\VID_3773&PID_0001\\11112-0077"),
            Some(Some("11112-0077".into()))
        );
        assert_eq!(
            nt_serial("usb\\vid_3773&pid_0001\\11112-0077"),
            Some(Some("11112-0077".into())),
            "case does not matter"
        );
        assert_eq!(
            nt_serial("USB\\VID_3773&PID_0001\\5&2B3C9E1&0&3"),
            Some(None),
            "a made-up instance part is no serial"
        );
        assert_eq!(nt_serial("USB\\VID_1235&PID_0001\\X"), None);
        assert_eq!(
            nt_serial("USB\\VID_3773&PID_0001&MI_00\\7&1&0"),
            None,
            "an interface"
        );
    }

    #[test]
    fn multi_sz_lists_until_the_empty_string() {
        let buf: Vec<u16> = "a\0bc\0\0junk".encode_utf16().collect();
        assert_eq!(multi_sz(&buf), vec!["a", "bc"]);
    }

    #[test]
    fn only_nt_and_midi_interfaces_count() {
        assert!(may_be_midi(
            r"\\?\USB#VID_3773&PID_0001&MI_01#7&1&0&0001#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global"
        ));
        assert!(may_be_midi(
            r"\\?\SWD#MIDISRV#MIDIU_KS_BIDI_1#{e7cce071-3c03-423f-88d3-f1045d02552b}"
        ));
        assert!(!may_be_midi(
            r"\\?\HID#VID_046D&PID_C52B#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        ));
    }
}

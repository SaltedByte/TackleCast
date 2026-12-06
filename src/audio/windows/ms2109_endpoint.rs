//! Identifies the WASAPI endpoint of a MacroSilicon MS2109 capture card.
//!
//! CPAL 0.15 exposes neither the endpoint's `IMMDevice` nor its ID, only the
//! friendly name it reads from the endpoint's `PKEY_Device_FriendlyName`. The
//! selected input is therefore located among all active endpoints by that
//! exact property. The unique match must be a capture endpoint whose PnP
//! parent is the MS2109 USB audio interface, revision 2100.

use cpal::traits::DeviceTrait;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Registry_PropertyW, CM_Get_Parent, CM_Locate_DevNodeW, CM_DRP_HARDWAREID,
    CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eAll, eCapture, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;

/// Hardware ID that the USB bus driver reports for the MS2109 interface,
/// optionally followed by the interface number (`&MI_xx`).
const HARDWARE_ID: &str = r"USB\VID_534D&PID_2109&REV_2100";

/// True only when the input's name identifies exactly one active capture
/// endpoint and that endpoint belongs to the MS2109. Ambiguity and every
/// failure return false.
pub fn is_ms2109_input(device: &cpal::Device) -> bool {
    let Ok(name) = device.name() else {
        return false;
    };
    unsafe {
        // COM may already be initialized on this thread, in either apartment.
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let matched = unique_capture_endpoint(&name).is_some_and(|endpoint| is_ms2109(&endpoint));
        if initialized {
            CoUninitialize();
        }
        matched
    }
}

unsafe fn unique_capture_endpoint(name: &str) -> Option<IMMDevice> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let endpoints = enumerator
        .EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)
        .ok()?;
    let count = endpoints.GetCount().ok()?;
    let endpoint = unique_by_name(
        name,
        (0..count).map(|index| {
            let endpoint = endpoints.Item(index).map_err(drop)?;
            let name = friendly_name(&endpoint)?;
            Ok((endpoint, name))
        }),
    )?;
    (endpoint.cast::<IMMEndpoint>().ok()?.GetDataFlow().ok()? == eCapture).then_some(endpoint)
}

/// The endpoint name as CPAL reads it; `None` when the property is not a string.
unsafe fn friendly_name(endpoint: &IMMDevice) -> Result<Option<String>, ()> {
    let store = endpoint.OpenPropertyStore(STGM_READ).map_err(drop)?;
    let mut value = store.GetValue(&PKEY_Device_FriendlyName).map_err(drop)?;
    let fields = &value.Anonymous.Anonymous;
    let name = if fields.vt == VT_LPWSTR {
        let text = fields.Anonymous.pwszVal;
        (!text.is_null()).then(|| String::from_utf16_lossy(text.as_wide()))
    } else {
        None
    };
    let _ = PropVariantClear(&mut value);
    Ok(name)
}

/// An endpoint's device instance is `SWD\MMDEVAPI\<endpoint ID>`; its parent
/// is the audio function that the driver exposes the endpoint for.
unsafe fn is_ms2109(endpoint: &IMMDevice) -> bool {
    let Ok(id) = endpoint.GetId() else {
        return false;
    };
    let instance: Vec<u16> = r"SWD\MMDEVAPI\"
        .encode_utf16()
        .chain(id.as_wide().iter().copied())
        .chain([0])
        .collect();
    CoTaskMemFree(Some(id.0.cast()));
    let (mut node, mut parent) = (0u32, 0u32);
    if CM_Locate_DevNodeW(
        &mut node,
        PCWSTR(instance.as_ptr()),
        CM_LOCATE_DEVNODE_NORMAL,
    ) != CR_SUCCESS
        || CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS
    {
        return false;
    }
    let mut ids = [0u16; 2048];
    let mut bytes = std::mem::size_of_val(&ids) as u32;
    if CM_Get_DevNode_Registry_PropertyW(
        parent,
        CM_DRP_HARDWAREID,
        None,
        Some(ids.as_mut_ptr().cast()),
        &mut bytes,
        0,
    ) != CR_SUCCESS
    {
        return false;
    }
    let len = (bytes as usize / 2).min(ids.len());
    String::from_utf16_lossy(&ids[..len])
        .split('\0')
        .any(is_ms2109_hardware_id)
}

/// The only candidate named exactly `name`. No match, several matches, or a
/// candidate that could not be read (`Err`) give `None`.
fn unique_by_name<T>(
    name: &str,
    candidates: impl IntoIterator<Item = Result<(T, Option<String>), ()>>,
) -> Option<T> {
    let mut found = None;
    for candidate in candidates {
        let (item, candidate_name) = candidate.ok()?;
        if candidate_name.as_deref() == Some(name) && found.replace(item).is_some() {
            return None;
        }
    }
    found
}

fn is_ms2109_hardware_id(id: &str) -> bool {
    let id = id.as_bytes();
    if id.len() < HARDWARE_ID.len() {
        return false;
    }
    let (device, rest) = id.split_at(HARDWARE_ID.len());
    device.eq_ignore_ascii_case(HARDWARE_ID.as_bytes())
        && (rest.is_empty()
            || (rest.len() == 6
                && rest[..4].eq_ignore_ascii_case(b"&MI_")
                && rest[4..].iter().all(u8::is_ascii_hexdigit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "Digital Audio Interface (USB3. 0 capture)";

    fn named(item: u8, name: &str) -> Result<(u8, Option<String>), ()> {
        Ok((item, Some(name.to_string())))
    }

    #[test]
    fn only_a_unique_exact_name_selects_an_endpoint() {
        let microphone = named(1, "Microphone (USB Condenser Microphone)");
        assert_eq!(
            unique_by_name(NAME, [microphone.clone(), named(2, NAME), Ok((3, None))]),
            Some(2)
        );
        // A second card of the same model makes the selection ambiguous.
        assert_eq!(unique_by_name(NAME, [named(2, NAME), named(4, NAME)]), None);
        // Partial and case-folded names are different endpoints.
        let similar = [named(2, "USB3. 0 capture"), named(4, &NAME.to_uppercase())];
        assert_eq!(unique_by_name(NAME, similar), None);
        assert_eq!(unique_by_name(NAME, [microphone]), None);
        // An unreadable endpoint could be the selected one.
        assert_eq!(unique_by_name(NAME, [named(2, NAME), Err(())]), None);
    }

    #[test]
    fn only_the_ms2109_revision_2100_hardware_id_matches() {
        for id in [
            r"USB\VID_534D&PID_2109&REV_2100&MI_02",
            r"usb\vid_534d&pid_2109&rev_2100&mi_02",
            r"USB\VID_534D&PID_2109&REV_2100",
        ] {
            assert!(is_ms2109_hardware_id(id), "{id}");
        }
        for id in [
            r"USB\VID_534D&PID_2109&MI_02",
            r"USB\VID_534D&PID_2109&REV_2101&MI_02",
            r"USB\VID_534D&PID_2109&REV_21000&MI_02",
            r"USB\VID_534D&PID_21090&REV_2100&MI_02",
            r"USB\VID_534E&PID_2109&REV_2100&MI_02",
            r"USB\VID_534D&PID_2109&REV_2100&MI_02&COL01",
            r"HID\VID_534D&PID_2109&REV_2100&MI_04",
            "",
        ] {
            assert!(!is_ms2109_hardware_id(id), "{id}");
        }
    }
}

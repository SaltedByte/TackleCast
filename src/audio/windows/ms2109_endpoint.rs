//! Identifies the WASAPI endpoint of a MacroSilicon MS2109 capture card.
//!
//! CPAL 0.15 exposes neither the endpoint's `IMMDevice` nor its ID, only the
//! friendly name it reads from the endpoint's `PKEY_Device_FriendlyName`. The
//! selected input is therefore located among the active capture endpoints by
//! that exact property. The endpoint's PnP identity then follows documented
//! Core Audio and Configuration Manager calls; an endpoint ID string is
//! opaque, so no device instance ID is derived from it:
//!
//! 1. The endpoint's `IDeviceTopology` is a single connector connected to the
//!    adapter device that streams for it. `IConnector::GetDeviceIdConnectedTo`
//!    returns that adapter's device ID, which `IMMDeviceEnumerator::GetDevice`
//!    accepts.
//! 2. The adapter's property store holds `PKEY_Device_InstanceId`, the device
//!    instance ID of the devnode its driver serves. For the MS2109 that is the
//!    USB audio interface, `USB\VID_534D&PID_2109&MI_02\...`.
//! 3. That devnode's hardware IDs must include the MS2109 revision 2100.
//!
//! The endpoint's own `PKEY_Device_InstanceId` is not used: it was observed
//! empty (`VT_EMPTY`) on Windows 11 build 26100.

use cpal::traits::DeviceTrait;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Registry_PropertyW, CM_Locate_DevNodeW, CM_DRP_HARDWAREID,
    CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_FriendlyName, PKEY_Device_InstanceId,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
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
    matches_stable_name(|| device.name().ok(), is_ms2109_endpoint_named)
}

// Another device could become the only match if the selected device was
// renamed during enumeration. Recheck the selected device, not the match.
fn matches_stable_name(
    mut selected_name: impl FnMut() -> Option<String>,
    probe: impl FnOnce(&str) -> bool,
) -> bool {
    // CPAL 0.15's WASAPI name() expects OpenPropertyStore to succeed.
    // Catch only that lookup, not the hardware probe. After an unwind we
    // return false without calling the name reader again.
    let mut try_name = || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut selected_name))
            .ok()
            .flatten()
    };
    let Some(name) = try_name() else {
        return false;
    };
    probe(&name) && try_name().as_deref() == Some(name.as_str())
}

fn is_ms2109_endpoint_named(name: &str) -> bool {
    unsafe {
        // COM may already be initialized on this thread, in either apartment.
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        // Every COM reference is released at the end of this statement,
        // before COM is uninitialized.
        let matched =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .ok()
                .and_then(|enumerator| {
                    let endpoint = capture_endpoint_named(&enumerator, name)?;
                    adapter_instance_id(&enumerator, &endpoint)
                })
                .is_some_and(|instance| devnode_is_ms2109(&instance));
        if initialized {
            CoUninitialize();
        }
        matched
    }
}

/// The only active capture endpoint named `name`. Render endpoints are not
/// enumerated, so an output sharing the name does not make it ambiguous.
unsafe fn capture_endpoint_named(
    enumerator: &IMMDeviceEnumerator,
    name: &str,
) -> Option<IMMDevice> {
    let endpoints = enumerator
        .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
        .ok()?;
    let count = endpoints.GetCount().ok()?;
    unique_by_name(
        name,
        (0..count).map(|index| {
            let endpoint = endpoints.Item(index).map_err(drop)?;
            // Decoded as CPAL decodes it, unpaired surrogates included.
            let name = string_property(
                &endpoint,
                &PKEY_Device_FriendlyName,
                String::from_utf16_lossy,
            )?;
            Ok((endpoint, name))
        }),
    )
}

/// The NUL-terminated device instance ID of the adapter device that the
/// endpoint's single connector is connected to.
unsafe fn adapter_instance_id(
    enumerator: &IMMDeviceEnumerator,
    endpoint: &IMMDevice,
) -> Option<Vec<u16>> {
    let topology: IDeviceTopology = endpoint.Activate(CLSCTX_ALL, None).ok()?;
    let adapter_id = CoTaskString(
        topology
            .GetConnector(0)
            .ok()?
            .GetDeviceIdConnectedTo()
            .ok()?,
    );
    let adapter = enumerator.GetDevice(PCWSTR(adapter_id.0 .0)).ok()?;
    string_property(&adapter, &PKEY_Device_InstanceId, |id| {
        id.iter().copied().chain([0]).collect()
    })
    .ok()?
}

/// Reads a string property, decoding its UTF-16 text with `decode`. A value
/// that is not a non-null `VT_LPWSTR` gives `Ok(None)`.
unsafe fn string_property<T>(
    device: &IMMDevice,
    key: &PROPERTYKEY,
    decode: impl FnOnce(&[u16]) -> T,
) -> Result<Option<T>, ()> {
    let store = device.OpenPropertyStore(STGM_READ).map_err(drop)?;
    let value = store.GetValue(key).map_err(drop)?;
    let fields = &value.Anonymous.Anonymous;
    if fields.vt != VT_LPWSTR {
        return Ok(None);
    }
    // `vt` selects `pwszVal`: a NUL-terminated string owned by the
    // PROPVARIANT, valid until `PropVariantClear`. `as_wide` stops at the NUL.
    let text = fields.Anonymous.pwszVal;
    Ok((!text.is_null()).then(|| decode(text.as_wide())))
}

/// `instance` is a NUL-terminated device instance ID.
unsafe fn devnode_is_ms2109(instance: &[u16]) -> bool {
    let mut node = 0u32;
    if CM_Locate_DevNodeW(
        &mut node,
        PCWSTR(instance.as_ptr()),
        CM_LOCATE_DEVNODE_NORMAL,
    ) != CR_SUCCESS
    {
        return false;
    }
    // Without a buffer the call reports the list's size in bytes.
    let mut bytes = 0u32;
    if CM_Get_DevNode_Registry_PropertyW(node, CM_DRP_HARDWAREID, None, None, &mut bytes, 0)
        != CR_BUFFER_SMALL
        || !bytes.is_multiple_of(2)
    {
        return false;
    }
    let mut ids = vec![0u16; bytes as usize / 2];
    CM_Get_DevNode_Registry_PropertyW(
        node,
        CM_DRP_HARDWAREID,
        None,
        Some(ids.as_mut_ptr().cast()),
        &mut bytes,
        0,
    ) == CR_SUCCESS
        && ids
            .get(..bytes as usize / 2)
            .is_some_and(lists_ms2109_hardware_id)
}

/// Owns a string that a COM method allocated for its caller.
struct CoTaskString(PWSTR);

impl Drop for CoTaskString {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 .0.cast())) }
    }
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

/// `ids` is a `REG_MULTI_SZ` hardware ID list: NUL-separated UTF-16 strings.
/// An entry that is not valid UTF-16 matches nothing.
fn lists_ms2109_hardware_id(ids: &[u16]) -> bool {
    ids.split(|&unit| unit == 0)
        .any(|id| String::from_utf16(id).is_ok_and(|id| is_ms2109_hardware_id(&id)))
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
    use cpal::traits::HostTrait;

    const NAME: &str = "Digital Audio Interface (USB3. 0 capture)";

    fn named(item: u8, name: &str) -> Result<(u8, Option<String>), ()> {
        Ok((item, Some(name.to_string())))
    }

    fn multi_sz(ids: &[&str]) -> Vec<u16> {
        ids.iter()
            .flat_map(|id| id.encode_utf16().chain([0]))
            .chain([0])
            .collect()
    }

    #[test]
    fn selected_input_must_keep_its_name_during_the_probe() {
        for (after, expected) in [
            (Some(NAME), true),
            (Some("Microphone"), false),
            (None, false),
        ] {
            let mut names = [Some(NAME), after].into_iter();
            assert_eq!(
                matches_stable_name(|| names.next().flatten().map(str::to_owned), |n| n == NAME),
                expected
            );
        }
    }

    #[test]
    fn property_store_panic_on_either_name_read_skips_the_workaround() {
        for failed_read in [1, 2] {
            let mut reads = 0;
            let mut probed = false;
            let matched = matches_stable_name(
                || {
                    reads += 1;
                    if reads == failed_read {
                        panic!("could not open property store");
                    }
                    Some(NAME.to_owned())
                },
                |_| {
                    probed = true;
                    true
                },
            );
            assert!(!matched);
            assert_eq!(reads, failed_read);
            assert_eq!(probed, failed_read == 2);
        }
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

    #[test]
    fn any_entry_of_the_hardware_id_list_identifies_the_ms2109() {
        // The list Windows reports for the MS2109 audio interface.
        let audio = [
            r"USB\VID_534D&PID_2109&REV_2100&MI_02",
            r"USB\VID_534D&PID_2109&MI_02",
        ];
        assert!(lists_ms2109_hardware_id(&multi_sz(&audio)));
        let mut reversed = audio;
        reversed.reverse();
        assert!(lists_ms2109_hardware_id(&multi_sz(&reversed)));
        // The size Windows reports may leave out the final terminator.
        let unterminated: Vec<u16> = audio[0].encode_utf16().collect();
        assert!(lists_ms2109_hardware_id(&unterminated));

        let other_revision = multi_sz(&[
            r"USB\VID_534D&PID_2109&REV_2101&MI_02",
            r"USB\VID_534D&PID_2109&MI_02",
        ]);
        assert!(!lists_ms2109_hardware_id(&other_revision));
        let virtual_adapter = multi_sz(&[r"ROOT\UNNAMED_DEVICE"]);
        assert!(!lists_ms2109_hardware_id(&virtual_adapter));
        assert!(!lists_ms2109_hardware_id(&[]));
        assert!(!lists_ms2109_hardware_id(&[0, 0]));
    }

    #[test]
    fn hardware_ids_are_not_decoded_lossily() {
        // An unpaired surrogate would decode to U+FFFD; the entry must not
        // match, nor hide a valid entry after it.
        let mut corrupted: Vec<u16> = HARDWARE_ID.encode_utf16().collect();
        corrupted.push(0xD800);
        assert!(!lists_ms2109_hardware_id(&corrupted));
        corrupted.push(0);
        corrupted.extend(multi_sz(&[HARDWARE_ID]));
        assert!(lists_ms2109_hardware_id(&corrupted));
    }

    #[test]
    #[ignore = "requires a connected MS2109 (REV_2100) whose WASAPI mix format is 96 kHz mono; read-only"]
    fn hardware_connected_ms2109_is_the_only_detected_input() {
        let host = super::super::preferred_audio_host();
        let detected: Vec<_> = host
            .input_devices()
            .expect("active WASAPI inputs")
            .filter(is_ms2109_input)
            .collect();
        assert_eq!(
            detected.len(),
            1,
            "exactly one input must resolve to the MS2109"
        );
        let config = detected[0]
            .default_input_config()
            .expect("shared-mode mix format");
        assert!(
            crate::audio::ms2109::is_declared_format(config.sample_rate().0, config.channels()),
            "{config:?}"
        );
        eprintln!(
            "Detected MS2109 input: {:?}, {config:?}",
            detected[0].name()
        );
    }
}

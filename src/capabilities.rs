use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::frame_rate::FrameRate;
use crate::settings::{Settings, VideoFormat};

#[cfg(target_os = "windows")]
#[path = "capabilities/windows.rs"]
mod platform;
#[cfg(target_os = "windows")]
pub use platform::handle_probe_args;
#[cfg(target_os = "linux")]
#[path = "capabilities/linux.rs"]
mod platform;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaptureMode {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub rate: FrameRate,
}

#[derive(Clone, Debug, Default)]
pub struct DeviceCapabilities {
    pub modes: Vec<CaptureMode>,
    pub message: Option<String>,
    pub usb_warning: Option<String>,
}

#[derive(Default)]
struct CapabilityCache {
    generation: u64,
    refreshing: bool,
    entries: HashMap<String, Arc<DeviceCapabilities>>,
}
impl CapabilityCache {
    fn publish(&mut self, generation: u64, device: String, caps: DeviceCapabilities) {
        if generation == self.generation {
            self.entries.insert(device, Arc::new(caps));
        }
    }
    fn invalidate(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
        self.generation
    }
}
type Cache = Mutex<CapabilityCache>;
static CACHE: OnceLock<Cache> = OnceLock::new();

#[cfg(test)]
pub(crate) fn cache_test_device(device: &str) {
    cache_test_capabilities(device, test_pattern_capabilities());
}

#[cfg(test)]
pub(crate) fn cache_test_capabilities(device: &str, caps: DeviceCapabilities) {
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entries
        .insert(device.into(), Arc::new(caps));
}

pub fn query_device_capabilities(device: &str) -> DeviceCapabilities {
    #[cfg(target_os = "windows")]
    let result = platform::query(device, current_generation());
    #[cfg(target_os = "linux")]
    let result = platform::query(device);
    #[cfg(target_os = "windows")]
    let usb_warning = crate::usb_link::warning(device);
    #[cfg(not(target_os = "windows"))]
    let usb_warning = None;
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let result: Result<Vec<CaptureMode>, String> =
        Err("Mode discovery is unavailable on this platform".into());
    match result {
        Ok(mut modes) => {
            modes.retain(|mode| {
                (1.0..=240.0).contains(&mode.rate.as_f64()) && mode.width > 0 && mode.height > 0
            });
            modes.sort_by(|a, b| {
                (a.width, a.height)
                    .cmp(&(b.width, b.height))
                    .then_with(|| a.rate.as_f64().total_cmp(&b.rate.as_f64()))
                    .then_with(|| a.format.ffmpeg_name().cmp(b.format.ffmpeg_name()))
            });
            modes.dedup();
            let message = modes.is_empty().then(|| "The device did not report supported capture modes. Selections cannot be verified.".to_string());
            DeviceCapabilities {
                modes,
                message,
                usb_warning,
            }
        }
        Err(message) => DeviceCapabilities {
            modes: Vec::new(),
            message: Some(message),
            usb_warning,
        },
    }
}

/// Prime the selected card before capture opens it. Other cards are queried on
/// background threads so a slow driver cannot stall the menu or active video.
pub fn prime_device_capabilities(device: &str) {
    let generation = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .generation;
    prime_generation(device, generation);
}

fn prime_generation(device: &str, generation: u64) {
    if !is_current_generation(generation) {
        return;
    }
    let caps = query_device_capabilities(device);
    CACHE.get_or_init(Default::default).lock().unwrap().publish(
        generation,
        device.to_string(),
        caps,
    );
}

fn current_generation() -> u64 {
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .generation
}

pub(crate) fn is_current_generation(generation: u64) -> bool {
    current_generation() == generation
}

pub fn get_device_capabilities(device: &str) -> Arc<DeviceCapabilities> {
    if device.is_empty() {
        return Arc::new(test_pattern_capabilities());
    }
    let cache = CACHE.get_or_init(Default::default);
    let mut guard = cache.lock().unwrap();
    if let Some(caps) = guard.entries.get(device) {
        return caps.clone();
    }
    let pending = Arc::new(DeviceCapabilities {
        modes: vec![],
        message: Some("Reading device capture modes…".into()),
        usb_warning: None,
    });
    if guard.refreshing {
        return pending;
    }
    let generation = guard.generation;
    guard.entries.insert(device.to_string(), pending.clone());
    let device = device.to_string();
    std::thread::spawn(move || prime_generation(&device, generation));
    pending
}

pub fn begin_device_refresh() -> u64 {
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    cache.refreshing = true;
    cache.invalidate()
}

pub fn finish_device_refresh(generation: u64, result: Option<(String, DeviceCapabilities)>) {
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    if generation != cache.generation {
        return;
    }
    cache.refreshing = false;
    if let Some((device, caps)) = result {
        cache.publish(generation, device, caps);
    }
}

pub fn resolution_dimensions(resolution: &str) -> (u32, u32) {
    match resolution {
        "720p" => (1280, 720),
        "1080p" => (1920, 1080),
        "1440p" => (2560, 1440),
        "4K" => (3840, 2160),
        other => other
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .unwrap_or((1920, 1080)),
    }
}

pub fn resolution_label(width: u32, height: u32) -> String {
    match (width, height) {
        (1280, 720) => "720p".into(),
        (1920, 1080) => "1080p".into(),
        (2560, 1440) => "1440p".into(),
        (3840, 2160) => "4K".into(),
        _ => format!("{width}x{height}"),
    }
}

pub fn supported_resolutions(caps: &DeviceCapabilities) -> Vec<String> {
    let mut values = Vec::new();
    for mode in &caps.modes {
        let value = resolution_label(mode.width, mode.height);
        if !values.contains(&value) {
            values.push(value);
        }
    }
    values
}

pub fn supported_rates(
    caps: &DeviceCapabilities,
    resolution: &str,
    format: VideoFormat,
) -> Vec<FrameRate> {
    let (w, h) = resolution_dimensions(resolution);
    let mut rates = Vec::new();
    for mode in &caps.modes {
        if mode.width == w
            && mode.height == h
            && (format == VideoFormat::Auto || mode.format == format)
            && !rates.iter().any(|r: &FrameRate| r.equivalent(mode.rate))
        {
            rates.push(mode.rate);
        }
    }
    rates.sort_by(|a, b| a.as_f64().total_cmp(&b.as_f64()));
    rates
}

pub fn supported_video_formats(
    caps: &DeviceCapabilities,
    resolution: &str,
    rate: FrameRate,
) -> Vec<VideoFormat> {
    let (w, h) = resolution_dimensions(resolution);
    let mut formats = vec![VideoFormat::Auto];
    for format in [
        VideoFormat::Nv12,
        VideoFormat::Mjpeg,
        VideoFormat::Yuy2,
        VideoFormat::Uyvy,
        VideoFormat::Yuv420p,
    ] {
        if caps.modes.iter().any(|mode| {
            mode.width == w
                && mode.height == h
                && mode.format == format
                && mode.rate.equivalent(rate)
        }) {
            formats.push(format);
        }
    }
    formats
}

/// Rank attempts for opening a stream without changing the menu or requested FPS.
/// The GPU probe can allocate a decoder, so only run it when it can change the order.
pub fn capture_format_attempts(
    caps: &DeviceCapabilities,
    width: u32,
    height: u32,
    rate: FrameRate,
    requested: VideoFormat,
    gpu_mjpeg_available: impl FnOnce() -> bool,
) -> Vec<VideoFormat> {
    if requested != VideoFormat::Auto {
        return vec![requested];
    }

    let mut formats = supported_video_formats(caps, &resolution_label(width, height), rate);
    if formats.len() == 1 {
        // Discovery unavailable or incomplete: let the driver negotiate.
        return formats;
    }
    formats.retain(|format| *format != VideoFormat::Auto);

    // NV12 uses 1.5 bytes/pixel. 300 MB/s is a preference threshold, not a
    // measured USB limit. It covers 1440p59.94 and 1080p100 but spares 1080p60.
    const HIGH_NV12_BYTES_PER_SEC: f64 = 300_000_000.0;
    let nv12_bytes_per_sec = f64::from(width) * f64::from(height) * rate.as_f64() * 1.5;
    if nv12_bytes_per_sec >= HIGH_NV12_BYTES_PER_SEC
        && formats.starts_with(&[VideoFormat::Nv12, VideoFormat::Mjpeg])
        && gpu_mjpeg_available()
    {
        tracing::info!(
            "Auto prefers GPU MJPEG over NV12 ({:.1} MB/s raw) at {width}x{height} @ {rate} FPS",
            nv12_bytes_per_sec / 1_000_000.0
        );
        formats.swap(0, 1);
    }
    formats
}

pub fn sanitize_draft_settings(draft: &mut Settings, caps: &DeviceCapabilities) {
    if caps.modes.is_empty() {
        return;
    }
    let resolutions = supported_resolutions(caps);
    if !resolutions.contains(&draft.resolution) {
        draft.resolution = resolutions.last().unwrap().clone();
    }
    // Choose from real modes. Never merge disjoint intervals into a made-up range.
    let rates = supported_rates(caps, &draft.resolution, VideoFormat::Auto);
    let wanted = draft.get_fps();
    if !rates.iter().any(|rate| rate.equivalent(wanted)) {
        if let Some(rate) = rates.iter().min_by(|a, b| {
            (a.as_f64() - wanted.as_f64())
                .abs()
                .total_cmp(&(b.as_f64() - wanted.as_f64()).abs())
        }) {
            draft.fps_mode = rate.key();
        }
    }
    if !supported_video_formats(caps, &draft.resolution, draft.get_fps())
        .contains(&draft.video_format)
    {
        draft.video_format = VideoFormat::Auto;
    }
}

fn test_pattern_capabilities() -> DeviceCapabilities {
    let mut modes = Vec::new();
    for (width, height) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
        for rate in FrameRate::common() {
            for format in [VideoFormat::Nv12, VideoFormat::Mjpeg] {
                modes.push(CaptureMode {
                    width,
                    height,
                    rate,
                    format,
                });
            }
        }
    }
    DeviceCapabilities {
        modes,
        message: None,
        usb_warning: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_pre_reconnect_probe_cannot_restore_the_old_capability_list() {
        let mut cache = CapabilityCache::default();
        let stale_generation = cache.generation;
        let old = DeviceCapabilities {
            modes: vec![mode(VideoFormat::Mjpeg, 60)],
            usb_warning: Some("USB 2".into()),
            ..Default::default()
        };
        cache.publish(stale_generation, "card".into(), old.clone());
        let fresh_generation = cache.invalidate();
        let fresh = DeviceCapabilities {
            modes: vec![CaptureMode {
                width: 3840,
                height: 2160,
                ..mode(VideoFormat::Mjpeg, 60)
            }],
            ..Default::default()
        };
        cache.publish(fresh_generation, "card".into(), fresh);
        cache.publish(stale_generation, "card".into(), old);
        assert_eq!(cache.entries["card"].modes[0].width, 3840);
        assert!(cache.entries["card"].usb_warning.is_none());
    }
    fn mode(format: VideoFormat, fps: u32) -> CaptureMode {
        CaptureMode {
            format,
            width: 1920,
            height: 1080,
            rate: fps.into(),
        }
    }

    #[test]
    fn auto_promotes_gpu_mjpeg_only_at_high_bandwidth_and_keeps_fallbacks() {
        use VideoFormat::*;
        for (width, height, rate) in [
            (2560, 1440, 60.into()),
            (2560, 1440, FrameRate::new(60_000, 1001)),
            (1920, 1080, 100.into()),
            (3840, 2160, 30.into()),
        ] {
            let caps = DeviceCapabilities {
                modes: [Yuy2, Mjpeg, Nv12]
                    .map(|format| CaptureMode {
                        format,
                        width,
                        height,
                        rate,
                    })
                    .to_vec(),
                ..Default::default()
            };
            assert_eq!(
                capture_format_attempts(&caps, width, height, rate, Auto, || true),
                [Mjpeg, Nv12, Yuy2]
            );
            assert_eq!(
                capture_format_attempts(&caps, width, height, rate, Auto, || false),
                [Nv12, Mjpeg, Yuy2]
            );
            for manual in [Nv12, Mjpeg, Yuy2] {
                assert_eq!(
                    capture_format_attempts(&caps, width, height, rate, manual, || panic!()),
                    [manual]
                );
            }
        }
    }

    #[test]
    fn auto_skips_gpu_probe_when_it_cannot_change_the_choice() {
        use VideoFormat::*;
        let caps = DeviceCapabilities {
            modes: vec![
                mode(Nv12, 60),
                mode(Mjpeg, 60),
                mode(Nv12, 120),
                CaptureMode {
                    rate: FrameRate::new(120_000, 1001),
                    ..mode(Mjpeg, 120)
                },
            ],
            ..Default::default()
        };
        let attempts = |rate| capture_format_attempts(&caps, 1920, 1080, rate, Auto, || panic!());
        assert_eq!(attempts(60.into()), [Nv12, Mjpeg]);
        assert_eq!(attempts(120.into()), [Nv12]);
        assert_eq!(attempts(FrameRate::new(120_000, 1001)), [Mjpeg]);
        assert_eq!(attempts(100.into()), [Auto]);
    }

    #[test]
    fn no_rates_are_invented_between_disjoint_modes() {
        let caps = DeviceCapabilities {
            modes: vec![mode(VideoFormat::Nv12, 30), mode(VideoFormat::Mjpeg, 120)],
            ..Default::default()
        };
        assert_eq!(
            supported_rates(&caps, "1080p", VideoFormat::Auto),
            vec![30.into(), 120.into()]
        );
        assert_eq!(
            supported_video_formats(&caps, "1080p", 60.into()),
            vec![VideoFormat::Auto]
        );
        assert_eq!(
            supported_video_formats(&caps, "1080p", 120.into()),
            vec![VideoFormat::Auto, VideoFormat::Mjpeg]
        );
    }
    #[test]
    fn lower_bound_and_fractional_modes_are_respected() {
        let mut exact = mode(VideoFormat::Nv12, 60);
        exact.rate = FrameRate::new(60_000, 1001);
        let caps = DeviceCapabilities {
            modes: vec![exact],
            ..Default::default()
        };
        assert_eq!(
            supported_video_formats(&caps, "1080p", 30.into()),
            vec![VideoFormat::Auto]
        );
        assert_eq!(
            supported_video_formats(&caps, "1080p", 60.into()),
            vec![VideoFormat::Auto]
        );
        assert_eq!(
            supported_rates(&caps, "1080p", VideoFormat::Nv12)[0].key(),
            "60000/1001"
        );
    }
    #[test]
    fn switching_resolution_selects_an_existing_mode() {
        let caps = DeviceCapabilities {
            modes: vec![CaptureMode {
                width: 3840,
                height: 2160,
                ..mode(VideoFormat::Mjpeg, 60)
            }],
            ..Default::default()
        };
        let mut draft = Settings {
            resolution: "1080p".into(),
            fps_mode: "120".into(),
            video_format: VideoFormat::Nv12,
            ..Settings::default()
        };
        sanitize_draft_settings(&mut draft, &caps);
        assert_eq!(draft.resolution, "4K");
        assert_eq!(draft.fps_mode, "60");
        assert_eq!(draft.video_format, VideoFormat::Auto);
    }
}

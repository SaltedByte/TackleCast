pub mod common;
mod ms2109;

#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
use windows as platform;

#[cfg(not(target_os = "windows"))]
pub mod linux;
#[cfg(not(target_os = "windows"))]
use linux as platform;

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use crate::devices;
pub use common::{
    convert_channels, AudioDiagnostics, AudioResampler, AudioRingBuffer, AudioStatus,
    AudioStreamInfo, DirectShowAudioSink, ResolvedInput, VolumeController,
};

const RING_BUFFER_CAPACITY: usize = 48_000 * 2 * 2; // ~2 seconds of stereo audio headroom

#[derive(Clone)]
struct AudioRoute {
    input: ResolvedInput,
    output: cpal::Device,
}

pub struct AudioPassthrough {
    input_stream: Option<Stream>,
    output_stream: Option<Stream>,
    directshow_sink: Option<DirectShowAudioSink>,
    volume_ctrl: VolumeController,
    diagnostics: Arc<AudioDiagnostics>,
    route: Option<AudioRoute>,
    recovery: crate::recovery::RecoveryBackoff,
    last_activity_log: Instant,
    recovery_exhaustion_logged: bool,
}

impl AudioPassthrough {
    pub fn new() -> Self {
        Self {
            input_stream: None,
            output_stream: None,
            directshow_sink: None,
            volume_ctrl: VolumeController::new(1.0, false),
            diagnostics: Arc::new(AudioDiagnostics::new()),
            route: None,
            recovery: crate::recovery::RecoveryBackoff::default(),
            last_activity_log: Instant::now(),
            recovery_exhaustion_logged: false,
        }
    }

    pub fn status(&self) -> AudioStatus {
        let status = self.diagnostics.status();
        if self.recovery.exhausted()
            && matches!(
                status,
                AudioStatus::Error(_) | AudioStatus::NoInput | AudioStatus::NoOutput
            )
        {
            return AudioStatus::Error(format!(
                "{status}. Automatic recovery stopped; use Reinitialize devices or reconnect the device"
            ));
        }
        status
    }

    pub fn has_route(&self) -> bool {
        self.route.is_some()
    }

    pub fn uses_directshow(&self) -> bool {
        self.route
            .as_ref()
            .is_some_and(|route| matches!(route.input, ResolvedInput::DirectShow(_)))
    }

    pub fn reset_recovery(&mut self) {
        self.recovery.reset();
        self.recovery_exhaustion_logged = false;
    }

    /// Preserve endpoint identity. Re-enumerated numeric indexes or default
    /// devices can identify a microphone/other output after USB removal.
    pub fn restart_previous(&mut self) {
        let Some(route) = self.route.clone() else {
            return;
        };
        self.stop();
        let refreshed = (|| {
            let input = match route.input {
                ResolvedInput::Device(device) => {
                    ResolvedInput::Device(platform::refresh_recovery_device(&device, true)?)
                }
                directshow => directshow,
            };
            let output = platform::refresh_recovery_device(&route.output, false)?;
            Ok::<_, String>((input, output))
        })();
        match refreshed {
            Ok((input, output)) => self.start_resolved(input, output),
            Err(message) => {
                warn!("audio recovery could not reopen the same devices: {message}");
                self.diagnostics = Arc::new(AudioDiagnostics::new());
                self.diagnostics.set_status(AudioStatus::Error(message));
            }
        }
    }

    /// Returns true when DirectShow recovery requires the capture worker to be
    /// stopped first. CPAL streams are rebuilt here on their owning UI thread.
    pub fn poll_health(&mut self) -> bool {
        let now = Instant::now();
        if self.diagnostics.status() == AudioStatus::Connected {
            if let Some(message) = self.diagnostics.callback_stall() {
                warn!("audio stalled: {message}");
                self.diagnostics.log_activity();
                self.diagnostics
                    .set_status(AudioStatus::Error(message.into()));
            } else {
                self.recovery.healthy(now);
                self.recovery_exhaustion_logged = false;
            }
        }
        let status = self.diagnostics.status();
        if status != AudioStatus::Stopped
            && now.duration_since(self.last_activity_log) >= Duration::from_secs(30)
        {
            self.diagnostics.log_activity();
            self.last_activity_log = now;
        }
        if self.has_route()
            && matches!(
                status,
                AudioStatus::Error(_) | AudioStatus::NoInput | AudioStatus::NoOutput
            )
        {
            self.recovery.failed(now);
            if self.recovery.exhausted() && !self.recovery_exhaustion_logged {
                warn!("audio automatic recovery exhausted after 3 attempts; use Reinitialize devices or reconnect the device");
                self.recovery_exhaustion_logged = true;
            }
            if self.recovery.take_ready(now) {
                info!(
                    "audio recovery attempt {}/3 using the previous devices",
                    self.recovery.attempts()
                );
                if self.uses_directshow() {
                    return true;
                }
                self.restart_previous();
            }
        }
        false
    }

    pub fn directshow_sink(&self) -> Option<DirectShowAudioSink> {
        self.directshow_sink.clone()
    }

    #[allow(dead_code)]
    pub fn diagnostics(&self) -> Arc<AudioDiagnostics> {
        self.diagnostics.clone()
    }

    pub fn start(&mut self, video_device_name: &str, settings: &crate::settings::Settings) {
        self.stop();
        self.route = None;
        self.reset_recovery();
        self.diagnostics = Arc::new(AudioDiagnostics::new());
        self.volume_ctrl.set_volume(settings.volume);
        self.volume_ctrl.set_muted(settings.audio_muted);

        let host = platform::preferred_audio_host();
        let inputs = devices::enumerate_audio_inputs();
        let outputs = devices::enumerate_audio_outputs();
        let mut route_settings = settings.clone();
        devices::validate_audio_choices(&mut route_settings, &inputs, &outputs);
        let input_index = route_settings.audio_input;
        let output_index = route_settings.audio_output;

        info!("=== Starting Audio Pipeline ===");
        info!("discovered audio inputs: {:?}", inputs);
        info!("discovered audio outputs: {:?}", outputs);

        let video_label = devices::video_device_label(video_device_name);
        let resolved_input =
            match platform::resolve_input_device(&host, input_index, &video_label, &inputs) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let msg = format!("audio input unavailable: {error}");
                    warn!("{msg}");
                    self.diagnostics.set_status(AudioStatus::Error(msg));
                    return;
                }
            };

        let output_device = match platform::resolve_output_device(&host, output_index, &outputs) {
            Ok(device) => device,
            Err(error) => {
                let msg = format!("audio output unavailable: {error}");
                warn!("{msg}");
                self.diagnostics.set_status(AudioStatus::Error(msg));
                return;
            }
        };

        self.start_resolved(resolved_input, output_device);
    }

    fn start_resolved(&mut self, resolved_input: ResolvedInput, output_device: cpal::Device) {
        // Retired DirectShow sinks/callbacks keep their own diagnostics. Late
        // callbacks from an old session cannot overwrite this session's status.
        self.diagnostics = Arc::new(AudioDiagnostics::new());
        self.last_activity_log = Instant::now();
        self.route = Some(AudioRoute {
            input: resolved_input.clone(),
            output: output_device.clone(),
        });
        let output_name = output_device
            .name()
            .unwrap_or_else(|_| "<unknown output>".to_string());

        let input_device = match resolved_input {
            ResolvedInput::Device(device) => device,
            ResolvedInput::DirectShow(dshow_label) => {
                let output_supported = match output_device.default_output_config() {
                    Ok(cfg) => cfg,
                    Err(error) => {
                        let msg = format!("failed to get default output config: {error}");
                        error!("{msg}");
                        self.diagnostics.set_status(AudioStatus::Error(msg));
                        return;
                    }
                };
                let out_config = StreamConfig {
                    channels: output_supported.channels(),
                    sample_rate: output_supported.sample_rate(),
                    buffer_size: cpal::BufferSize::Default,
                };
                let out_rate = out_config.sample_rate.0;
                let out_channels = out_config.channels;
                let out_format = output_supported.sample_format();

                let out_info = AudioStreamInfo {
                    device_name: output_name,
                    sample_rate: out_rate,
                    channels: out_channels,
                    sample_format: out_format,
                };
                info!("selected audio input:  DirectShow ({dshow_label})");
                info!("selected audio output: {out_info}");
                self.diagnostics.set_output_info(Some(out_info));

                let ring = Arc::new(AudioRingBuffer::new(
                    RING_BUFFER_CAPACITY,
                    self.diagnostics.clone(),
                ));
                let output_stream = match build_output_stream(
                    &output_device,
                    &out_config,
                    out_format,
                    ring.clone(),
                    self.volume_ctrl.clone(),
                    self.diagnostics.clone(),
                ) {
                    Ok(stream) => stream,
                    Err(error) => {
                        let msg = format!("failed to build output audio stream: {error}");
                        error!("{msg}");
                        self.diagnostics.set_status(AudioStatus::Error(msg));
                        return;
                    }
                };
                if let Err(error) = output_stream.play() {
                    let msg = format!("failed to start output audio stream: {error}");
                    error!("{msg}");
                    self.diagnostics.set_status(AudioStatus::Error(msg));
                    return;
                }
                info!("Audio output started successfully (DirectShow input sink ready)");
                self.directshow_sink = Some(DirectShowAudioSink {
                    ring,
                    target_sample_rate: out_rate,
                    target_channels: out_channels,
                    diagnostics: self.diagnostics.clone(),
                });
                self.output_stream = Some(output_stream);
                return;
            }
        };

        let input_name = input_device
            .name()
            .unwrap_or_else(|_| "<unknown input>".to_string());

        let (input_supported, output_supported, in_config, out_config) =
            match platform::resolve_stream_configs(&input_device, &output_device) {
                Ok(configs) => configs,
                Err(error) => {
                    let msg = format!("audio stream config negotiation failed: {error}");
                    error!("{msg}");
                    self.diagnostics.set_status(AudioStatus::Error(msg));
                    return;
                }
            };

        let in_rate = in_config.sample_rate.0;
        let in_channels = in_config.channels;
        let in_format = input_supported.sample_format();

        let out_rate = out_config.sample_rate.0;
        let out_channels = out_config.channels;
        let out_format = output_supported.sample_format();

        let in_info = AudioStreamInfo {
            device_name: input_name.clone(),
            sample_rate: in_rate,
            channels: in_channels,
            sample_format: in_format,
        };
        let out_info = AudioStreamInfo {
            device_name: output_name.clone(),
            sample_rate: out_rate,
            channels: out_channels,
            sample_format: out_format,
        };

        info!("selected audio input:  {}", in_info);
        info!("selected audio output: {}", out_info);

        self.diagnostics.set_input_info(Some(in_info));
        self.diagnostics.set_output_info(Some(out_info));

        let ring = Arc::new(AudioRingBuffer::new(
            RING_BUFFER_CAPACITY,
            self.diagnostics.clone(),
        ));

        let input_stream = match build_input_stream(
            &input_device,
            &in_config,
            in_format,
            out_rate,
            out_channels,
            ring.clone(),
            self.diagnostics.clone(),
        ) {
            Ok(stream) => stream,
            Err(error) => {
                let msg = format!("failed to build input audio stream: {error}");
                error!("{msg}");
                self.diagnostics.set_status(AudioStatus::Error(msg));
                return;
            }
        };

        let output_stream = match build_output_stream(
            &output_device,
            &out_config,
            out_format,
            ring,
            self.volume_ctrl.clone(),
            self.diagnostics.clone(),
        ) {
            Ok(stream) => stream,
            Err(error) => {
                let msg = format!("failed to build output audio stream: {error}");
                error!("{msg}");
                self.diagnostics.set_status(AudioStatus::Error(msg));
                return;
            }
        };

        if let Err(error) = input_stream.play() {
            let msg = format!("failed to start input audio stream: {error}");
            error!("{msg}");
            self.diagnostics.set_status(AudioStatus::Error(msg));
            return;
        }
        info!("Audio input started successfully");

        if let Err(error) = output_stream.play() {
            let msg = format!("failed to start output audio stream: {error}");
            error!("{msg}");
            self.diagnostics.set_status(AudioStatus::Error(msg));
            return;
        }
        info!("Audio output started successfully");

        self.diagnostics.mark_connected();
        self.input_stream = Some(input_stream);
        self.output_stream = Some(output_stream);
    }

    pub fn stop(&mut self) {
        self.input_stream.take();
        self.output_stream.take();
        self.directshow_sink.take();
        self.diagnostics.set_status(AudioStatus::Stopped);
        self.diagnostics.set_input_info(None);
        self.diagnostics.set_output_info(None);
    }

    pub fn wait_for_selection(&mut self, message: &str) {
        self.stop();
        self.route = None;
        self.reset_recovery();
        self.diagnostics = Arc::new(AudioDiagnostics::new());
        self.diagnostics
            .set_status(AudioStatus::Error(message.into()));
    }

    pub fn set_volume(&mut self, volume: f64) {
        self.volume_ctrl.set_volume(volume);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.volume_ctrl.set_muted(muted);
    }

    #[allow(dead_code)]
    pub fn is_muted(&self) -> bool {
        self.volume_ctrl.is_muted()
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f64 {
        self.volume_ctrl.volume() as f64
    }
}

/// The real MS2109 in its declared format carries 48 kHz stereo. Linux needs no
/// check: ALSA's USB quirk already exposes it as 48 kHz stereo.
fn ms2109_stereo_input(device: &cpal::Device, config: &StreamConfig) -> bool {
    #[cfg(target_os = "windows")]
    {
        ms2109::is_declared_format(config.sample_rate.0, config.channels)
            && self::windows::is_ms2109_input(device)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (device, config);
        false
    }
}

fn build_input_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    target_sample_rate: u32,
    target_channels: u16,
    ring: Arc<AudioRingBuffer>,
    diagnostics: Arc<AudioDiagnostics>,
) -> Result<Stream, cpal::BuildStreamError> {
    match sample_format {
        SampleFormat::F32 => build_input_stream_typed::<f32>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        SampleFormat::I16 => build_input_stream_typed::<i16>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        SampleFormat::U16 => build_input_stream_typed::<u16>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        SampleFormat::I8 => build_input_stream_typed::<i8>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        SampleFormat::U8 => build_input_stream_typed::<u8>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        SampleFormat::I32 => build_input_stream_typed::<i32>(
            device,
            config,
            target_sample_rate,
            target_channels,
            ring,
            diagnostics,
        ),
        other => {
            warn!("unsupported input sample format: {:?}", other);
            Err(cpal::BuildStreamError::StreamConfigNotSupported)
        }
    }
}

fn build_output_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    ring: Arc<AudioRingBuffer>,
    volume_ctrl: VolumeController,
    diagnostics: Arc<AudioDiagnostics>,
) -> Result<Stream, cpal::BuildStreamError> {
    match sample_format {
        SampleFormat::F32 => {
            build_output_stream_typed::<f32>(device, config, ring, volume_ctrl, diagnostics)
        }
        SampleFormat::I16 => {
            build_output_stream_typed::<i16>(device, config, ring, volume_ctrl, diagnostics)
        }
        SampleFormat::U16 => {
            build_output_stream_typed::<u16>(device, config, ring, volume_ctrl, diagnostics)
        }
        SampleFormat::I8 => {
            build_output_stream_typed::<i8>(device, config, ring, volume_ctrl, diagnostics)
        }
        SampleFormat::U8 => {
            build_output_stream_typed::<u8>(device, config, ring, volume_ctrl, diagnostics)
        }
        SampleFormat::I32 => {
            build_output_stream_typed::<i32>(device, config, ring, volume_ctrl, diagnostics)
        }
        other => {
            warn!("unsupported output sample format: {:?}", other);
            Err(cpal::BuildStreamError::StreamConfigNotSupported)
        }
    }
}

fn build_input_stream_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    target_sample_rate: u32,
    target_channels: u16,
    ring: Arc<AudioRingBuffer>,
    diagnostics: Arc<AudioDiagnostics>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: Sample + SizedSample,
    f32: FromSample<T>,
{
    // MS2109 audio is converted and resampled from its decoded stereo format.
    let mut stereo_decoder = ms2109_stereo_input(device, config).then(ms2109::StereoDecoder::new);
    let (in_channels, in_rate) = if stereo_decoder.is_some() {
        info!("MS2109 audio input: decoding 96 kHz mono as 48 kHz stereo");
        (ms2109::STEREO_CHANNELS as usize, ms2109::STEREO_RATE)
    } else {
        (config.channels as usize, config.sample_rate.0)
    };
    let target_channels = target_channels as usize;

    let mut resampler = AudioResampler::new(in_rate, target_sample_rate, target_channels);

    // Pre-allocated buffers to prevent allocation in callback
    let mut scratch_f32 = Vec::with_capacity(4096);
    let mut channels_converted = Vec::with_capacity(4096);
    let mut resampled = Vec::with_capacity(4096);

    let err_diag = diagnostics.clone();
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            scratch_f32.clear();
            let samples = data.iter().copied().map(f32::from_sample);
            if let Some(decoder) = &mut stereo_decoder {
                decoder.process(samples, &mut scratch_f32);
            } else {
                scratch_f32.extend(samples);
            }
            diagnostics.record_input_callback(&scratch_f32);

            channels_converted.clear();
            convert_channels(
                &scratch_f32,
                in_channels,
                target_channels,
                &mut channels_converted,
            );

            resampled.clear();
            resampler.process(&channels_converted, &mut resampled);

            ring.push_samples(&resampled);
        },
        move |error| {
            error!("audio input stream error: {error}");
            err_diag.set_status(AudioStatus::Error(format!("Input error: {error}")));
        },
        None,
    )
}

fn build_output_stream_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    ring: Arc<AudioRingBuffer>,
    volume_ctrl: VolumeController,
    diagnostics: Arc<AudioDiagnostics>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: Sample + SizedSample + FromSample<f32>,
{
    let mut scratch = [0.0f32; 2048];
    let err_diag = diagnostics.clone();
    let mut limiter = common::AudioLatencyLimiter::new(config.sample_rate.0, config.channels);
    let per_ms = (config.sample_rate.0 as usize * config.channels.max(1) as usize / 1000).max(1);

    device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            diagnostics.record_output_callback(data.len());
            let excess = limiter.excess(ring.available(), data.len());
            if excess > 0 {
                let dropped = ring.skip(excess);
                diagnostics.record_latency_trim(dropped / per_ms);
            }
            let mut offset = 0;
            let gain = volume_ctrl.gain();

            while offset < data.len() {
                let chunk_len = (data.len() - offset).min(scratch.len());
                let scratch_slice = &mut scratch[..chunk_len];
                let filled = ring.pop_samples(scratch_slice);

                for i in 0..chunk_len {
                    let sample = if i < filled {
                        scratch_slice[i] * gain
                    } else {
                        0.0
                    };
                    // Cubic interpolation can overshoot even with bounded input.
                    data[offset + i] = common::f32_to_sample(sample);
                }
                offset += chunk_len;
            }
        },
        move |error| {
            error!("audio output stream error: {error}");
            err_diag.set_status(AudioStatus::Error(format!("Output error: {error}")));
        },
        None,
    )
}

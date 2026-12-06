//! MacroSilicon MS2109 capture cards (USB 534D:2109) declare 96 kHz mono, but
//! the samples are interleaved 48 kHz stereo, and the stream starts with one
//! unpaired sample. Linux corrects this in ALSA's USB quirks (a 48 kHz stereo
//! format and a 2-byte `stream_offset_adj`). Windows exposes the declared
//! format, so the input stream decodes it here.

pub const STEREO_RATE: u32 = 48_000;
pub const STEREO_CHANNELS: u16 = 2;

/// Only the declared native format holds the interleaved stereo samples. A
/// different shared-mode format has already been resampled or mixed by the
/// audio engine, so it cannot be decoded.
#[cfg(any(target_os = "windows", test))]
pub fn is_declared_format(sample_rate: u32, channels: u16) -> bool {
    sample_rate == STEREO_RATE * 2 && channels == 1
}

/// Pairs the declared mono samples into interleaved stereo frames. One decoder
/// serves one input stream: the alignment state carries across callbacks, so
/// odd-length callbacks keep the channel order and no sample is lost.
pub struct StereoDecoder {
    next: Next,
}

#[derive(Clone, Copy)]
enum Next {
    /// The unpaired sample at stream start, dropped as ALSA does.
    Unpaired,
    Left,
    Right(f32),
}

impl StereoDecoder {
    pub fn new() -> Self {
        Self {
            next: Next::Unpaired,
        }
    }

    pub fn process(
        &mut self,
        mut input: impl ExactSizeIterator<Item = f32>,
        output: &mut Vec<f32>,
    ) {
        if input.len() == 0 {
            return;
        }
        let start = output.len();
        match self.next {
            Next::Unpaired => {
                input.next();
            }
            Next::Right(left) => output.push(left),
            Next::Left => {}
        }
        output.extend(input);
        self.next = if (output.len() - start) % 2 == 1 {
            Next::Right(output.pop().unwrap())
        } else {
            Next::Left
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Device order for `frames` stereo frames: the unpaired sample, then
    /// left/right pairs. Left is positive and right negative, so a swap shows.
    fn device_stream(frames: usize) -> (Vec<f32>, Vec<f32>) {
        let stereo: Vec<f32> = (1..=frames)
            .flat_map(|frame| [frame as f32, -(frame as f32)])
            .collect();
        let mut declared = vec![-0.5];
        declared.extend_from_slice(&stereo);
        (declared, stereo)
    }

    #[test]
    fn decodes_left_right_pairs_after_the_unpaired_first_sample() {
        let (declared, stereo) = device_stream(4);
        let mut output = Vec::new();
        StereoDecoder::new().process(declared.into_iter(), &mut output);
        assert_eq!(output, stereo);
    }

    #[test]
    fn callback_boundaries_do_not_change_order_or_timing() {
        // One second at the declared rate, so 47,999 frames plus a held left.
        let (mut declared, mut stereo) = device_stream(48_000);
        declared.truncate(96_000);
        stereo.truncate(95_998);
        for samples_per_callback in [1, 2, 3, 5, 127, 480, 481, 960, 4097, 96_000] {
            let mut decoder = StereoDecoder::new();
            let mut output = Vec::new();
            for chunk in declared.chunks(samples_per_callback) {
                decoder.process(chunk.iter().copied(), &mut output);
            }
            assert_eq!(output, stereo, "{samples_per_callback} samples/callback");
        }
    }

    #[test]
    fn other_formats_are_left_to_the_generic_path() {
        assert!(is_declared_format(96_000, 1));
        for (rate, channels) in [(48_000, 2), (48_000, 1), (96_000, 2), (44_100, 1)] {
            assert!(
                !is_declared_format(rate, channels),
                "{rate} Hz {channels} ch"
            );
        }
    }
}

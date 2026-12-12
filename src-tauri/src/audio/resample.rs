use rubato::{Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction};

/// One stream's mono resampler. The caller fills each input block across
/// device callbacks and consumes the actual number of output frames.
pub(super) struct MonoResampler {
    filter: Option<SincFixedIn<f32>>,
    pub input: Vec<f32>,
    output: Vec<f32>,
    written: usize,
}

impl MonoResampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self, String> {
        if input_rate == 0 || output_rate == 0 {
            return Err("Invalid audio sample rate".to_string());
        }
        let block = (input_rate as usize / 200).max(1);
        let filter = if input_rate == output_rate {
            None
        } else {
            let parameters = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.9,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            Some(SincFixedIn::<f32>::new(
                f64::from(output_rate) / f64::from(input_rate),
                1.0,
                parameters,
                block,
                1,
            ).map_err(|error| error.to_string())?)
        };
        let output = filter.as_ref().map_or_else(Vec::new, |filter| vec![0.0; filter.output_frames_max()]);
        Ok(Self { filter, input: vec![0.0; block], output, written: 0 })
    }

    pub fn process(&mut self) -> Result<&[f32], rubato::ResampleError> {
        self.written = if let Some(filter) = &mut self.filter {
            filter.process_into_buffer(
                &[self.input.as_slice()],
                &mut [self.output.as_mut_slice()],
                None,
            )?.1
        } else {
            self.input.len()
        };
        Ok(self.converted())
    }

    pub fn converted(&self) -> &[f32] {
        if self.filter.is_some() {
            &self.output[..self.written]
        } else {
            &self.input[..self.written]
        }
    }

    pub fn reset(&mut self) {
        self.written = 0;
        if let Some(filter) = &mut self.filter {
            filter.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_preserves_duration_and_pitch_in_both_directions() {
        for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100), (16_000, 48_000), (48_000, 96_000)] {
            let mut converter = MonoResampler::new(input_rate, output_rate).unwrap();
            let mut index = 0;
            let mut result = Vec::new();
            for _ in 0..400 {
                for sample in &mut converter.input {
                    *sample = (std::f32::consts::TAU * 1000.0 * index as f32 / input_rate as f32).sin();
                    index += 1;
                }
                result.extend_from_slice(converter.process().unwrap());
            }
            let expected = (index as f64 * f64::from(output_rate) / f64::from(input_rate)) as usize;
            assert!(result.len().abs_diff(expected) < 400);
            let output = &result[400..];
            let crossings = output.windows(2).filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0).count();
            let pitch = crossings as f64 * f64::from(output_rate) / output.len() as f64;
            assert!((pitch - 1000.0).abs() < 2.0);
            assert!(output.windows(2).all(|pair| (pair[1] - pair[0]).abs() < 0.22));
        }
    }
}

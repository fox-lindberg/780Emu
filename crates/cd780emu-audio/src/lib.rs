//! `cd780emu-audio` — Real-time Redbook CD-DA (44.1 kHz) audio output via `cpal`.
//! Runs the audio device at its native hardware sample rate (e.g. 48 kHz / 96 kHz),
//! resamples 44.1 kHz stereo Redbook frames using 4-point cubic Hermite interpolation
//! with continuous phase/history across sector boundaries, and tracks lock-free underrun
//! and sector-splice jump telemetry.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use parking_lot::Mutex;
use cd780emu_core::{DriveSimulator, REDBOOK_SAMPLE_RATE};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("No audio output device available")]
    NoDevice,
    #[error("Audio stream error: {0}")]
    Stream(String),
}

/// Lock-free audio callback diagnostics (safe to read from UI/log loop).
#[derive(Debug, Clone, Default)]
pub struct AudioDiagnostics {
    pub underruns: Arc<AtomicUsize>,
    /// Bit-cast `f32` of the largest `|s[first] - s[prev_last]|` jump at a 588-frame sector splice.
    pub max_splice_jump_bits: Arc<AtomicU32>,
}

impl AudioDiagnostics {
    pub fn underrun_count(&self) -> usize {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn max_splice_jump(&self) -> f32 {
        f32::from_bits(self.max_splice_jump_bits.load(Ordering::Relaxed))
    }

    pub fn reset_max_splice_jump(&self) {
        self.max_splice_jump_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

/// Manages the host `cpal` output stream feeding from `DriveSimulator`.
pub struct AudioEngine {
    _stream: Stream,
    pub sample_rate: u32,
    pub device_name: String,
    pub diagnostics: AudioDiagnostics,
}

impl AudioEngine {
    /// Starts the real-time Redbook audio output stream at the device's native sample rate.
    pub fn start(
        drive: Arc<Mutex<DriveSimulator>>,
        ipc_pcm_tap: Option<Arc<Mutex<VecDeque<f32>>>>,
    ) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(AudioError::NoDevice)?;
        let device_name = device.name().unwrap_or_else(|_| "Default Output".into());

        let supported = device
            .default_output_config()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let device_sample_rate = supported.sample_rate().0;
        let channels = supported.channels().max(2);
        let config = StreamConfig {
            channels,
            sample_rate: cpal::SampleRate(device_sample_rate),
            buffer_size: cpal::BufferSize::Default,
        };

        let diagnostics = AudioDiagnostics::default();
        let mut resampler = StereoResampler::new(
            REDBOOK_SAMPLE_RATE,
            device_sample_rate,
            diagnostics.clone(),
        );
        let mut sector_buf: Vec<f32> = Vec::with_capacity(1176);

        let err_fn = |err| {
            log::error!("cpal audio stream error: {err}");
        };

        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    fill_audio_buffer(
                        data,
                        channels as usize,
                        &drive,
                        &ipc_pcm_tap,
                        &mut resampler,
                        &mut sector_buf,
                    );
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let mut tmp = vec![0.0f32; data.len()];
                    fill_audio_buffer(
                        &mut tmp,
                        channels as usize,
                        &drive,
                        &ipc_pcm_tap,
                        &mut resampler,
                        &mut sector_buf,
                    );
                    for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                },
                err_fn,
                None,
            ),
            other => {
                return Err(AudioError::Stream(format!(
                    "Unsupported sample format: {other:?}"
                )));
            }
        }
        .map_err(|e| AudioError::Stream(e.to_string()))?;

        stream
            .play()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        Ok(Self {
            _stream: stream,
            sample_rate: device_sample_rate,
            device_name,
            diagnostics,
        })
    }
}

/// 4-point cubic Hermite (Catmull-Rom) stereo resampler from 44.1 kHz to `dst_rate`.
/// Carries fractional phase and sample history continuously across all sector & chunk refills.
struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    phase: f64,
    queue: VecDeque<f32>,
    last_l: f32,
    last_r: f32,
    last_pushed_l: f32,
    last_pushed_r: f32,
    diagnostics: AudioDiagnostics,
}

impl StereoResampler {
    fn new(src_rate: u32, dst_rate: u32, diagnostics: AudioDiagnostics) -> Self {
        let step = src_rate as f64 / dst_rate.max(1) as f64;
        Self {
            src_rate,
            dst_rate,
            step,
            phase: 0.0,
            queue: VecDeque::with_capacity(8192),
            last_l: 0.0,
            last_r: 0.0,
            last_pushed_l: 0.0,
            last_pushed_r: 0.0,
            diagnostics,
        }
    }

    fn queued_frames(&self) -> usize {
        self.queue.len() / 2
    }

    fn push_interleaved(&mut self, samples: &[f32]) {
        if samples.len() >= 2 {
            // Track consecutive sample jump right across the 588-frame sector boundary.
            let jump_l = (samples[0] - self.last_pushed_l).abs();
            let jump_r = (samples[1] - self.last_pushed_r).abs();
            let jump = jump_l.max(jump_r);
            let cur_max = f32::from_bits(self.diagnostics.max_splice_jump_bits.load(Ordering::Relaxed));
            if jump > cur_max {
                self.diagnostics
                    .max_splice_jump_bits
                    .store(jump.to_bits(), Ordering::Relaxed);
            }
            self.last_pushed_l = samples[samples.len() - 2];
            self.last_pushed_r = samples[samples.len() - 1];
        }
        self.queue.extend(samples.iter().copied());
    }

    /// Produces the next resampled stereo `[L, R]` frame.
    fn next_frame(&mut self) -> (f32, f32) {
        if self.src_rate == self.dst_rate {
            if self.queue.len() >= 2 {
                let l = self.queue.pop_front().unwrap_or(0.0);
                let r = self.queue.pop_front().unwrap_or(0.0);
                self.last_l = l;
                self.last_r = r;
                return (l, r);
            }
            self.diagnostics.underruns.fetch_add(1, Ordering::Relaxed);
            self.last_l *= 0.95;
            self.last_r *= 0.95;
            return (self.last_l, self.last_r);
        }

        // Need at least 4 stereo frames (8 samples) for cubic Hermite interpolation.
        if self.queued_frames() < 4 {
            self.diagnostics.underruns.fetch_add(1, Ordering::Relaxed);
            self.last_l *= 0.95;
            self.last_r *= 0.95;
            return (self.last_l, self.last_r);
        }

        let t = self.phase as f32;
        let l = hermite4(
            self.queue[0],
            self.queue[2],
            self.queue[4],
            self.queue[6],
            t,
        );
        let r = hermite4(
            self.queue[1],
            self.queue[3],
            self.queue[5],
            self.queue[7],
            t,
        );

        self.last_l = l;
        self.last_r = r;

        self.phase += self.step;
        while self.phase >= 1.0 && self.queue.len() >= 2 {
            self.phase -= 1.0;
            self.queue.pop_front();
            self.queue.pop_front();
        }

        (l, r)
    }
}

#[inline]
fn hermite4(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

fn fill_audio_buffer(
    out: &mut [f32],
    channels: usize,
    drive: &Arc<Mutex<DriveSimulator>>,
    ipc_pcm_tap: &Option<Arc<Mutex<VecDeque<f32>>>>,
    resampler: &mut StereoResampler,
    sector_buf: &mut Vec<f32>,
) {
    let frames_needed = out.len() / channels;
    let src_frames_needed =
        ((frames_needed as f64 * resampler.step).ceil() as usize).saturating_add(16);
    // Always keep at least 4096 frames (~92ms) buffered so a missed try_lock never underruns.
    let target = src_frames_needed.max(4096);

    if resampler.queued_frames() < target {
        if let Some(mut guard) = drive.try_lock() {
            while resampler.queued_frames() < target {
                sector_buf.clear();
                guard.step_sector_audio(sector_buf);
                resampler.push_interleaved(sector_buf);
                if let Some(tap) = ipc_pcm_tap {
                    if let Some(mut tap_guard) = tap.try_lock() {
                        if tap_guard.len() > 44100 * 2 {
                            tap_guard.drain(..44100);
                        }
                        tap_guard.extend(sector_buf.iter().copied());
                    }
                }
            }
        }
    }

    for frame_idx in 0..frames_needed {
        let (l, r) = resampler.next_frame();
        let base = frame_idx * channels;
        if channels >= 2 {
            out[base] = l;
            out[base + 1] = r;
            for ch in 2..channels {
                out[base + ch] = 0.0;
            }
        } else if channels == 1 {
            out[base] = (l + r) * 0.5;
        }
    }
}

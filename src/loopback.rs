//! Test instrumentation (`--test-log` only): records what the REAL system
//! output plays, using a cpal WASAPI loopback stream on the default output
//! device (on WASAPI, `build_input_stream` on an output device records what
//! the speakers play).
//!
//! A background thread owns the stream and logs
//! `LOOPBACK peak=<f> rms=<f>` every 500 ms (max |sample| and RMS of the
//! window, 0..1; both 0 when nothing was playing). If the stream cannot be
//! opened it logs `LOOPBACK unavailable reason=<text>` once and stops.

use crate::testlog::TestLog;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Length of one reporting window.
const WINDOW: Duration = Duration::from_millis(500);

/// Level accumulator for one window.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Window {
    peak: f32,
    sum_sq: f64,
    count: u64,
}

impl Window {
    fn add(&mut self, peak: f32, sum_sq: f64, count: u64) {
        self.peak = self.peak.max(peak);
        self.sum_sq += sum_sq;
        self.count += count;
    }

    fn rms(&self) -> f32 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum_sq / self.count as f64).sqrt() as f32
        }
    }
}

/// The `LOOPBACK` line (without the time suffix) for a window.
fn log_line(w: &Window) -> String {
    format!(
        "LOOPBACK peak={:.4} rms={:.4}",
        w.peak.min(1.0),
        w.rms().min(1.0)
    )
}

/// Starts the loopback recorder thread.
pub fn start(log: Arc<TestLog>) {
    let _ = std::thread::Builder::new()
        .name("loopback".into())
        .spawn(move || run(log));
}

fn run(log: Arc<TestLog>) {
    let shared = Arc::new(Mutex::new(Window::default()));
    // The stream must stay alive (and on this thread) while we report.
    let _stream = match open(shared.clone(), log.clone()) {
        Ok(stream) => stream,
        Err(reason) => {
            let reason = reason.replace(['\r', '\n'], " ");
            log.line(&format!("LOOPBACK unavailable reason={reason}"));
            return;
        }
    };
    let mut next = Instant::now() + WINDOW;
    loop {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        next += WINDOW;
        let window = match shared.lock() {
            Ok(mut w) => std::mem::take(&mut *w),
            Err(_) => return,
        };
        log.line(&log_line(&window));
    }
}

fn open(shared: Arc<Mutex<Window>>, log: Arc<TestLog>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no default output device")?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("default_output_config: {e}"))?;
    let config: cpal::StreamConfig = supported.config();
    match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, shared, log),
        SampleFormat::I16 => build::<i16>(&device, &config, shared, log),
        SampleFormat::U16 => build::<u16>(&device, &config, shared, log),
        SampleFormat::I32 => build::<i32>(&device, &config, shared, log),
        SampleFormat::U8 => build::<u8>(&device, &config, shared, log),
        other => Err(format!("unsupported sample format {other:?}")),
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    shared: Arc<Mutex<Window>>,
    log: Arc<TestLog>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let error_logged = AtomicBool::new(false);
    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                let mut peak = 0.0f32;
                let mut sum_sq = 0.0f64;
                for &s in data {
                    let v: f32 = s.to_sample();
                    peak = peak.max(v.abs());
                    sum_sq += (v as f64) * (v as f64);
                }
                if let Ok(mut w) = shared.lock() {
                    w.add(peak, sum_sq, data.len() as u64);
                }
            },
            move |e| {
                if !error_logged.swap(true, Ordering::Relaxed) {
                    log.line(&format!(
                        "LOOPBACK error reason={}",
                        e.to_string().replace(['\r', '\n'], " ")
                    ));
                }
            },
            None,
        )
        .map_err(|e| format!("build_input_stream: {e}"))?;
    stream.play().map_err(|e| format!("play: {e}"))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_tracks_peak_and_rms() {
        let mut w = Window::default();
        assert_eq!(w.rms(), 0.0);
        assert_eq!(log_line(&w), "LOOPBACK peak=0.0000 rms=0.0000");
        // 4 samples of +-0.5 and one of 1.0.
        w.add(0.5, 0.25 * 4.0, 4);
        w.add(1.0, 1.0, 1);
        assert_eq!(w.peak, 1.0);
        assert!((w.rms() - (2.0f32 / 5.0).sqrt()).abs() < 1e-6);
    }
}

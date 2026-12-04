//! Bounded, memory-only desktop microphone recording and preview playback.
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_WAV: usize = 8 * 1024 * 1024;
const MAX_SECONDS: usize = 120;
const RATES: [u32; 7] = [16_000, 24_000, 32_000, 22_050, 44_100, 48_000, 8_000];

pub struct Audio {
    samples: Zeroizing<Vec<i16>>,
    rate: u32,
}
impl Audio {
    #[cfg(test)]
    pub(crate) fn for_test(samples: Vec<i16>, rate: u32) -> Self {
        Self {
            samples: Zeroizing::new(samples),
            rate,
        }
    }
    pub fn duration_ms(&self) -> u64 {
        (self.samples.len() as u64 * 1000) / u64::from(self.rate)
    }
    /// Resample the first microphone channel to Realtime's signed PCM16 24 kHz.
    pub fn realtime_pcm(&self) -> Result<Zeroizing<Vec<u8>>, String> {
        if !RATES.contains(&self.rate)
            || self.samples.is_empty()
            || self.samples.len() > max_samples(self.rate)
        {
            return Err("录音无效 / Invalid recording".into());
        }
        let count = self
            .samples
            .len()
            .saturating_mul(24_000)
            .div_ceil(self.rate as usize);
        let mut result = Zeroizing::new(Vec::with_capacity(count * 2));
        for index in 0..count {
            let position = index * self.rate as usize;
            let base = position / 24_000;
            let fraction = (position % 24_000) as i64;
            let a = i64::from(self.samples[base.min(self.samples.len() - 1)]);
            let b = i64::from(self.samples[(base + 1).min(self.samples.len() - 1)]);
            let sample = ((a * (24_000 - fraction) + b * fraction) / 24_000) as i16;
            result.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(result)
    }
    pub fn wav(&self) -> Result<Vec<u8>, String> {
        if !RATES.contains(&self.rate)
            || self.samples.is_empty()
            || self.samples.len() > max_samples(self.rate)
        {
            return Err("录音无效 / Invalid recording".into());
        }
        let len = (self.samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(len as usize + 44);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&self.rate.to_le_bytes());
        out.extend_from_slice(&(self.rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&len.to_le_bytes());
        for sample in self.samples.iter() {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(out)
    }
}
fn max_samples(rate: u32) -> usize {
    ((MAX_WAV - 44) / 2).min(rate as usize * MAX_SECONDS)
}

struct Buffer {
    samples: Zeroizing<Vec<i16>>,
    max: usize,
    channels: usize,
    reached_limit: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}
impl Buffer {
    fn push<T: Copy>(&mut self, data: &[T])
    where
        i16: FromSample<T>,
    {
        if !data.len().is_multiple_of(self.channels) {
            self.failed.store(true, Ordering::Release);
            return;
        }
        for frame in data.chunks_exact(self.channels) {
            if self.samples.len() == self.max {
                self.reached_limit.store(true, Ordering::Release);
                break;
            }
            self.samples.push(i16::from_sample(frame[0]));
        }
        if self.samples.len() == self.max {
            self.reached_limit.store(true, Ordering::Release);
        }
    }
}
fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    buffer: Arc<Mutex<Buffer>>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + Copy,
    i16: FromSample<T>,
{
    let callback_failed = failed.clone();
    device
        .build_input_stream(
            *config,
            move |data: &[T], _| {
                if let Ok(mut buffer) = buffer.try_lock() {
                    buffer.push(data);
                } else {
                    callback_failed.store(true, Ordering::Release);
                }
            },
            move |_| {
                failed.store(true, Ordering::Release);
            },
            Some(Duration::from_secs(5)),
        )
        .map_err(|_| "无法启动麦克风 / Could not start microphone".into())
}
/// Runs on a worker thread. The stop flag is set for explicit stop or discard.
pub fn record(stop: Arc<AtomicBool>) -> Result<Audio, String> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("未找到麦克风 / No microphone found")?;
    let ranges: Vec<_> = device
        .supported_input_configs()
        .map_err(|_| "无法读取麦克风格式 / Could not inspect microphone formats")?
        .collect();
    let mut selected = None;
    for rate in RATES {
        if let Some(range) = ranges.iter().find(|r| {
            r.channels() > 0
                && r.channels() <= 16
                && r.min_sample_rate() <= rate
                && rate <= r.max_sample_rate()
                && matches!(
                    r.sample_format(),
                    SampleFormat::I16 | SampleFormat::U16 | SampleFormat::F32 | SampleFormat::I32
                )
        }) {
            selected = Some((*range).with_sample_rate(rate));
            break;
        }
    }
    let supported =
        selected.ok_or("麦克风没有支持的采样格式 / Microphone has no supported sample format")?;
    let rate = supported.sample_rate();
    let config: cpal::StreamConfig = supported.into();
    let failed = Arc::new(AtomicBool::new(false));
    let full = Arc::new(AtomicBool::new(false));
    let max = max_samples(rate);
    let buffer = Arc::new(Mutex::new(Buffer {
        samples: Zeroizing::new(Vec::with_capacity(max)),
        max,
        channels: config.channels as usize,
        reached_limit: full.clone(),
        failed: failed.clone(),
    }));
    let stream = match supported.sample_format() {
        SampleFormat::I16 => build::<i16>(&device, &config, buffer.clone(), failed.clone()),
        SampleFormat::U16 => build::<u16>(&device, &config, buffer.clone(), failed.clone()),
        SampleFormat::F32 => build::<f32>(&device, &config, buffer.clone(), failed.clone()),
        SampleFormat::I32 => build::<i32>(&device, &config, buffer.clone(), failed.clone()),
        _ => return Err("麦克风格式不支持 / Unsupported microphone format".into()),
    }?;
    if stop.load(Ordering::Acquire) {
        return Err("录音已取消 / Recording canceled".into());
    }
    stream
        .play()
        .map_err(|_| "无法开始录音 / Could not begin recording")?;
    let start = Instant::now();
    while !stop.load(Ordering::Acquire)
        && !full.load(Ordering::Acquire)
        && !failed.load(Ordering::Acquire)
        && start.elapsed() < Duration::from_secs(MAX_SECONDS as u64)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stream);
    if failed.load(Ordering::Acquire) {
        return Err("录音设备错误 / Recording device error".into());
    }
    let mut buffer = buffer
        .lock()
        .map_err(|_| "录音缓冲错误 / Recording buffer error")?;
    let samples = std::mem::replace(&mut buffer.samples, Zeroizing::new(Vec::new()));
    if samples.is_empty() {
        return Err("没有录到音频 / No audio recorded".into());
    }
    Ok(Audio { samples, rate })
}
pub fn play(audio: Arc<Audio>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let samples: Vec<f32> = audio
        .samples
        .iter()
        .map(|sample| f32::from(*sample) / 32768.0)
        .collect();
    let device = rodio::DeviceSinkBuilder::open_default_sink()
        .map_err(|_| "无法打开音频设备 / Could not open audio device")?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let player = rodio::Player::connect_new(device.mixer());
    player.append(rodio::buffer::SamplesBuffer::new(
        std::num::NonZeroU16::new(1).unwrap(),
        std::num::NonZeroU32::new(audio.rate).unwrap(),
        samples,
    ));
    while !player.empty() && !stop.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
    }
    player.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wav_is_mono_pcm_with_bounded_length_and_exact_samples() {
        let audio = Audio {
            samples: Zeroizing::new(vec![i16::MIN, 0, i16::MAX]),
            rate: 16_000,
        };
        let wav = audio.wav().unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 6);
        assert_eq!(&wav[44..], &[0, 128, 0, 0, 255, 127]);
        assert!(max_samples(48_000) * 2 + 44 <= MAX_WAV);
    }
    #[test]
    fn realtime_resampling_preserves_duration_and_endpoints() {
        let audio = Audio {
            samples: Zeroizing::new(vec![0, 12000]),
            rate: 16_000,
        };
        let bytes = audio.realtime_pcm().unwrap();
        let samples: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| i16::from_le_bytes(*p))
            .collect();
        assert_eq!(samples, vec![0, 8000, 12000]);
    }
    #[test]
    fn buffer_extracts_first_channel_and_stops_at_limit() {
        let reached = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let mut b = Buffer {
            samples: Zeroizing::new(Vec::with_capacity(2)),
            max: 2,
            channels: 2,
            reached_limit: reached.clone(),
            failed: failed.clone(),
        };
        b.push(&[100i16, 200, 300, 400, 500, 600]);
        assert_eq!(&**b.samples, &[100, 300]);
        assert!(reached.load(Ordering::Acquire));
        b.push(&[1i16]);
        assert!(failed.load(Ordering::Acquire));
    }

    #[test]
    #[ignore = "requires ALSA_CONFIG_PATH configured with an isolated null input"]
    #[cfg(target_os = "linux")]
    fn synthetic_null_input_can_record_and_stop() {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || record(worker_stop));
        std::thread::sleep(Duration::from_millis(150));
        stop.store(true, Ordering::Release);
        let audio = worker.join().unwrap().unwrap();
        assert!(audio.duration_ms() <= 120_000);
        assert!(audio.wav().unwrap().len() <= MAX_WAV);
        // Preview synthetic silence through the same null device, never hardware.
        let short = Arc::new(Audio {
            samples: Zeroizing::new(vec![0; 160]),
            rate: 16_000,
        });
        play(short, Arc::new(AtomicBool::new(false))).unwrap();
    }
}

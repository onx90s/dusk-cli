use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, LinearResampler, OfflineRecognizer, OfflineRecognizerConfig};

use super::{
    Event,
    audio::{Input, device_unavailable},
};

const RATE: usize = 16_000;
const FRAME: usize = 320;
const WAKE: &str = "OK_DUSK";

pub(super) struct Models {
    wake: KeywordSpotterConfig,
    dictation: OfflineRecognizerConfig,
}

impl Models {
    pub fn from_directory(dir: &Path) -> Result<Self> {
        let file = |name: &str| -> Result<Option<String>> {
            let path = dir.join(name);
            ensure!(path.is_file(), "missing model file {}", path.display());
            Ok(Some(path.to_str().context("model path must be valid Unicode")?.into()))
        };
        let mut wake = KeywordSpotterConfig::default();
        wake.model_config.transducer.encoder = file("wake/encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx")?;
        wake.model_config.transducer.decoder = file("wake/decoder-epoch-13-avg-2-chunk-8-left-64.onnx")?;
        wake.model_config.transducer.joiner = file("wake/joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx")?;
        wake.model_config.tokens = file("wake/tokens.txt")?;
        wake.keywords_buf = Some(format!("OW0 K EY1 D AH1 S K @{WAKE}\nOW1 K EY1 D AH1 S K @{WAKE}"));
        wake.model_config.provider = Some("cpu".into());
        wake.model_config.num_threads = 1;
        let mut dictation = OfflineRecognizerConfig::default();
        let whisper = &mut dictation.model_config.whisper;
        whisper.encoder = file("whisper/tiny-encoder.int8.onnx")?;
        whisper.decoder = file("whisper/tiny-decoder.int8.onnx")?;
        whisper.language = Some("pt".into());
        whisper.task = Some("transcribe".into());
        dictation.model_config.tokens = file("whisper/tiny-tokens.txt")?;
        dictation.model_config.provider = Some("cpu".into());
        dictation.model_config.num_threads = 2;
        Ok(Self { wake, dictation })
    }
}

pub(super) fn listen(models: Models, stop: &AtomicBool, emit: &impl Fn(Event)) -> Result<()> {
    let wake = KeywordSpotter::create(&models.wake).context("could not load the wake-word model")?;
    if stopped(stop) {
        return Ok(());
    }
    let mut previous = None;
    let mut retries = 0;
    loop {
        if stopped(stop) {
            return Ok(());
        }
        let opened = Input::open(previous.as_ref());
        let result = match opened {
            Ok(input) => {
                previous = Some(input.id.clone());
                listen_input(&models, &wake, input, stop, emit, &mut retries)
            }
            Err(error) => Err(error),
        };
        match result {
            Err(error) if device_unavailable(&error) && retries < 3 && !stopped(stop) => {
                retries += 1;
                emit(Event::Status(format!("Mic: reconnecting ({retries}/3)…")));
                for _ in 0..retries * 4 {
                    if stopped(stop) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            other => return other,
        }
    }
}

fn listen_input(
    models: &Models,
    wake: &KeywordSpotter,
    input: Input,
    stop: &AtomicBool,
    emit: &impl Fn(Event),
    retries: &mut usize,
) -> Result<()> {
    let mut live_samples = 0;
    let stream = wake.create_stream();
    let resampler = if input.rate == RATE as i32 {
        None
    } else {
        Some(LinearResampler::create(input.rate, RATE as i32).context("unsupported microphone sample rate")?)
    };
    emit(Event::Status(format!("Mic: listening for ‘OK Dusk’ — {}", input.name)));
    let mut frame = Vec::with_capacity(FRAME);
    let mut capture: Option<Phrase> = None;
    while !stopped(stop) {
        if let Ok(error) = input.errors.try_recv() {
            return Err(error.into());
        }
        let data = match input.frames.recv_timeout(Duration::from_millis(100)) {
            Ok(data) => data,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err(cpal::StreamError::DeviceNotAvailable.into()),
        };
        let data = match &resampler {
            Some(resampler) => resampler.resample(&data, false),
            None => data,
        };
        if *retries != 0 {
            live_samples += data.len();
            if live_samples >= RATE * 2 {
                *retries = 0;
            }
        }
        for sample in data {
            frame.push(sample);
            if frame.len() != FRAME {
                continue;
            }
            if let Some(phrase) = &mut capture {
                if phrase.push(&frame) {
                    let phrase = capture.take().expect("active phrase");
                    if phrase.voiced >= FRAME * 5 && !stopped(stop) {
                        input.pause()?;
                        emit(Event::Status(format!("Mic paused: transcribing — {}", input.name)));
                        let result = transcribe(&models.dictation, &phrase.samples)?;
                        if stopped(stop) {
                            return Ok(());
                        }
                        while input.frames.try_recv().is_ok() {}
                        if let Some(resampler) = &resampler {
                            resampler.reset();
                        }
                        input.resume()?;
                        if let Some(text) = result {
                            emit(Event::Text(text));
                        }
                    }
                    wake.reset(&stream);
                    emit(Event::Status(format!("Mic: listening for ‘OK Dusk’ — {}", input.name)));
                }
            } else {
                stream.accept_waveform(RATE as i32, &frame);
                while wake.is_ready(&stream) {
                    wake.decode(&stream);
                    if wake_detected(wake, &stream) {
                        capture = Some(Phrase::default());
                        emit(Event::Status(format!("Mic: recording — {}", input.name)));
                        break;
                    }
                }
            }
            frame.clear();
        }
    }
    Ok(())
}

fn wake_detected(wake: &KeywordSpotter, stream: &sherpa_onnx::OnlineStream) -> bool {
    wake.get_result(stream).is_some_and(|result| result.keyword == WAKE)
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire)
}

fn transcribe(config: &OfflineRecognizerConfig, samples: &[f32]) -> Result<Option<String>> {
    // Keep Whisper unloaded while waiting for the wake word.
    let asr = OfflineRecognizer::create(config).context("could not load the Portuguese transcription model")?;
    let stream = asr.create_stream();
    stream.accept_waveform(RATE as i32, samples);
    asr.decode(&stream);
    Ok(stream.get_result().and_then(|result| normalize_draft(&result.text)))
}

fn normalize_draft(text: &str) -> Option<String> {
    let mut draft = String::new();
    for word in text.split_whitespace() {
        if draft.len() + word.len() + 1 > 4096 {
            break;
        }
        if !draft.is_empty() {
            draft.push(' ');
        }
        draft.extend(word.chars().filter(|char| !char.is_control()));
    }
    (!draft.is_empty()).then_some(draft)
}

#[derive(Default)]
struct Phrase {
    samples: Vec<f32>,
    voiced: usize,
    silence: usize,
}

impl Phrase {
    fn push(&mut self, frame: &[f32]) -> bool {
        let energy = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
        if energy >= 0.000_04 {
            self.voiced += frame.len();
            self.silence = 0;
        } else {
            self.silence += frame.len();
        }
        self.samples.extend_from_slice(frame);
        let pause = if self.voiced == 0 { RATE * 4 } else { RATE * 6 / 5 };
        self.silence >= pause || self.samples.len() >= RATE * 24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_dictation_after_silence_but_not_before_the_user_can_start() {
        let (quiet, speech) = ([0.0; FRAME], [0.08; FRAME]);
        let mut phrase = Phrase::default();
        for _ in 0..100 {
            assert!(!phrase.push(&quiet));
        }
        for _ in 0..10 {
            assert!(!phrase.push(&speech));
        }
        for _ in 0..59 {
            assert!(!phrase.push(&quiet));
        }
        assert!(phrase.push(&quiet));
        assert_eq!(phrase.voiced, FRAME * 10);
    }

    #[test]
    #[ignore = "requires locally provisioned ONNX models and synthetic WAV fixtures"]
    fn actual_models_detect_ok_dusk_and_transcribe_portuguese() {
        use sherpa_onnx::Wave;

        let fixtures = std::env::var("DUSK_VOICE_FIXTURES").expect("path to voice model and WAV fixtures");
        let models = Models::from_directory(Path::new(&fixtures)).unwrap();
        let wake = KeywordSpotter::create(&models.wake).unwrap();
        let wave = Wave::read(&format!("{fixtures}/wake-test.wav")).unwrap();
        let stream = wake.create_stream();
        stream.accept_waveform(wave.sample_rate(), wave.samples());
        stream.accept_waveform(wave.sample_rate(), &vec![0.0; wave.sample_rate() as usize / 2]);
        stream.input_finished();
        let mut detected = false;
        while wake.is_ready(&stream) {
            wake.decode(&stream);
            if wake_detected(&wake, &stream) {
                detected = true;
                break;
            }
        }
        assert!(detected, "wake word not detected in synthetic audio");

        let wave = Wave::read(&format!("{fixtures}/portuguese-test.wav")).unwrap();
        let resampler = LinearResampler::create(wave.sample_rate(), RATE as i32).unwrap();
        let text = transcribe(&models.dictation, &resampler.resample(wave.samples(), true)).unwrap().unwrap();
        assert!(text.to_lowercase().contains("bom dia"), "unexpected transcription: {text}");
    }

    #[test]
    fn preserves_portuguese_and_removes_terminal_control_characters() {
        assert_eq!(normalize_draft("\tOlá,\nJoão\u{1b}!"), Some("Olá, João!".into()));
        assert!(normalize_draft("  \t").is_none());
    }
}

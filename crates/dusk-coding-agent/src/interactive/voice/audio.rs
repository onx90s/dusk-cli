use std::sync::mpsc::{self, Receiver, SyncSender};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceId, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig, StreamError};

pub(super) struct Input {
    pub name: String,
    pub id: DeviceId,
    pub rate: i32,
    pub frames: Receiver<Vec<f32>>,
    pub errors: Receiver<StreamError>,
    stream: Stream,
}

impl Input {
    pub fn open(previous: Option<&DeviceId>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match previous {
            Some(id) => host.device_by_id(id).context(cpal::StreamError::DeviceNotAvailable)?,
            None => host.default_input_device().context("no default microphone")?,
        };
        let id = device.id()?;
        let name = device.description()?.name().to_owned();
        let supported = device.default_input_config()?;
        let format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let rate = i32::try_from(config.sample_rate)?;
        let (send, frames) = mpsc::sync_channel(12);
        let (fail, errors) = mpsc::sync_channel(1);
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, &config, send, fail),
            SampleFormat::I16 => build::<i16>(&device, &config, send, fail),
            SampleFormat::U16 => build::<u16>(&device, &config, send, fail),
            SampleFormat::I32 => build::<i32>(&device, &config, send, fail),
            _ => bail!("unsupported microphone format: {format}"),
        }?;
        stream.play()?;
        Ok(Self { name, id, rate, frames, errors, stream })
    }

    pub fn pause(&self) -> Result<()> {
        Ok(self.stream.pause()?)
    }

    pub fn resume(&self) -> Result<()> {
        Ok(self.stream.play()?)
    }
}

#[cfg(test)]
#[test]
fn retries_only_typed_device_loss() {
    assert!(device_unavailable(&StreamError::DeviceNotAvailable.into()));
    assert!(device_unavailable(&cpal::BuildStreamError::DeviceNotAvailable.into()));
    assert!(!device_unavailable(&anyhow::anyhow!("device is no longer available")));
}

pub(super) fn device_unavailable(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<StreamError>(), Some(StreamError::DeviceNotAvailable))
        || matches!(error.downcast_ref::<cpal::BuildStreamError>(), Some(cpal::BuildStreamError::DeviceNotAvailable))
        || matches!(
            error.downcast_ref::<cpal::DefaultStreamConfigError>(),
            Some(cpal::DefaultStreamConfigError::DeviceNotAvailable)
        )
        || matches!(error.downcast_ref::<cpal::PlayStreamError>(), Some(cpal::PlayStreamError::DeviceNotAvailable))
        || matches!(error.downcast_ref::<cpal::PauseStreamError>(), Some(cpal::PauseStreamError::DeviceNotAvailable))
}

fn build<T: SizedSample>(
    device: &cpal::Device,
    config: &StreamConfig,
    send: SyncSender<Vec<f32>>,
    fail: SyncSender<StreamError>,
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    anyhow::ensure!(channels != 0, "microphone has no input channels");
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            let samples = data
                .chunks_exact(channels)
                .take(16_384)
                .map(|frame| frame.iter().map(|sample| f32::from_sample(*sample)).sum::<f32>() / channels as f32)
                .collect();
            let _ = send.try_send(samples);
        },
        move |error| {
            let _ = fail.try_send(error);
        },
        None,
    )?)
}

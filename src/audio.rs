use std::io::{self, Read};
use std::thread;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::{mpsc, oneshot, watch};

use crate::encoder::{RATE, SpeechEncoder};
use crate::opus_input::{OGG, probe};

enum Block {
    Samples(Vec<f32>),
    Encoded(Bytes),
}

type Sender = mpsc::Sender<Result<Block>>;

pub struct Input {
    pub content_type: &'static str,
    blocks: mpsc::Receiver<Result<Block>>,
    rate: Option<u32>,
    device: Option<cpal::Stream>,
}

impl Input {
    pub async fn stdin(pcm: bool) -> Result<Self> {
        let (tx, blocks) = mpsc::channel(8);
        let (ready, mime) = oneshot::channel();
        // A blocked pipe read must not hold Tokio's runtime open on exit.
        thread::Builder::new().name("stdin".into()).spawn(move || {
            let mut stdin = io::stdin().lock();
            let result = if pcm {
                let _ = ready.send(Ok(OGG));
                read_pcm(&mut stdin, &tx)
            } else {
                match probe(&mut stdin) {
                    Ok((mime, prefix)) => {
                        let _ = ready.send(Ok(mime));
                        read_encoded(&mut stdin, &tx, prefix)
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                }
            };
            if let Err(err) = result {
                let _ = tx.blocking_send(Err(err));
            }
        })?;
        Ok(Self {
            content_type: mime.await??,
            blocks,
            rate: pcm.then_some(RATE),
            device: None,
        })
    }

    pub fn microphone() -> Result<Self> {
        let device = cpal::default_host()
            .default_input_device()
            .context("no default microphone")?;
        let config = device
            .default_input_config()
            .context("opening default microphone")?;
        let (tx, blocks) = mpsc::channel(128);
        macro_rules! capture {
            ($($variant:ident => $ty:ty),+ $(,)?) => {
                match config.sample_format() {
                    $(SampleFormat::$variant => microphone_stream::<$ty>(&device, &config, tx),)+
                    other => bail!("unsupported microphone sample format {other}"),
                }
            };
        }
        let stream = capture!(
            I8 => i8, U8 => u8, I16 => i16, U16 => u16, I24 => cpal::I24, U24 => cpal::U24,
            I32 => i32, U32 => u32, I64 => i64, U64 => u64, F32 => f32, F64 => f64,
        )?;
        Ok(Self {
            content_type: OGG,
            blocks,
            rate: Some(config.sample_rate()),
            device: Some(stream),
        })
    }

    pub async fn upload(
        mut self,
        tx: mpsc::Sender<Bytes>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut encoder = self.rate.map(SpeechEncoder::new).transpose()?;
        if let Some(device) = &self.device {
            device.play().context("starting default microphone")?;
        }
        loop {
            let block = tokio::select! {
                biased;
                _ = stop.wait_for(|v| *v) => {
                    if self.device.take().is_some() {
                        // Stop native capture, then flush samples already delivered.
                        while let Some(block) = self.blocks.recv().await {
                            send_block(block?, &mut encoder, &tx).await?;
                        }
                    }
                    break;
                }
                block = self.blocks.recv() => block,
            };
            let Some(block) = block else { break };
            send_block(block?, &mut encoder, &tx).await?;
        }
        if let Some(mut encoder) = encoder {
            tx.send(encoder.finish()?)
                .await
                .context("upload closed before final audio")?;
        }
        Ok(())
    }
}

async fn send_block(
    block: Block,
    encoder: &mut Option<SpeechEncoder>,
    tx: &mpsc::Sender<Bytes>,
) -> Result<()> {
    let bytes = match block {
        Block::Samples(samples) => encoder
            .as_mut()
            .context("missing PCM encoder")?
            .push(&samples)?,
        Block::Encoded(bytes) => bytes,
    };
    if !bytes.is_empty() {
        tx.send(bytes).await.context("audio upload closed")?;
    }
    Ok(())
}

fn read_encoded(input: &mut impl Read, tx: &Sender, prefix: Vec<u8>) -> Result<()> {
    tx.blocking_send(Ok(Block::Encoded(prefix.into())))?;
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        tx.blocking_send(Ok(Block::Encoded(Bytes::copy_from_slice(&buf[..n]))))?;
    }
}

fn read_pcm(input: &mut impl Read, tx: &Sender) -> Result<()> {
    let mut buf = [0; 8192];
    let mut carry = 0;
    loop {
        let n = input.read(&mut buf[carry..])?;
        if n == 0 {
            ensure!(carry == 0, "raw PCM ended in the middle of a 16-bit sample");
            return Ok(());
        }
        let len = carry + n;
        let samples = buf[..len]
            .chunks_exact(2)
            .map(|s| f32::from_sample(i16::from_le_bytes([s[0], s[1]])))
            .collect();
        tx.blocking_send(Ok(Block::Samples(samples)))?;
        carry = len % 2;
        buf[0] = buf[len - 1];
    }
}

fn microphone_stream<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    tx: Sender,
) -> Result<cpal::Stream>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels());
    // Reserve error slots so the native callbacks never block or drop audio silently.
    let mut overrun = Some(tx.clone().try_reserve_owned()?);
    let mut failure = Some(tx.clone().try_reserve_owned()?);
    Ok(device.build_input_stream(
        config.config(),
        move |data: &[T], _| {
            if overrun.is_none() {
                return;
            }
            let mono = data
                .chunks_exact(channels)
                .map(|frame| {
                    frame.iter().copied().map(f32::from_sample).sum::<f32>() / channels as f32
                })
                .collect();
            if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(Ok(Block::Samples(mono)))
                && let Some(slot) = overrun.take()
            {
                slot.send(Err(anyhow!(
                    "microphone buffer full: upload could not keep up"
                )));
            }
        },
        move |err| {
            if matches!(
                err.kind(),
                cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
            ) {
                eprintln!("microphone: {err}");
            } else if let Some(slot) = failure.take() {
                slot.send(Err(anyhow!("microphone capture failed: {err}")));
            }
        },
        None,
    )?)
}

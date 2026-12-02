mod audio;
mod conversation;
mod encoder;
mod opus_input;
mod service;

use std::io::{self, IsTerminal};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use reqwest::Url;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, ValueEnum)]
enum Source {
    /// Use the default microphone at a terminal, or read Opus from redirected stdin.
    Auto,
    /// Capture from the system's default microphone.
    Mic,
    /// Read Ogg/Opus or WebM/Opus from stdin and forward it byte-for-byte.
    Opus,
    /// Read raw 16 kHz mono signed 16-bit little-endian PCM from stdin.
    Pcm,
}

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Set TRANSCRIPTION_API_KEY to the service's bearer key. Ctrl+C ends the input and waits for the final translation."
)]
struct Args {
    #[arg(long, value_enum, default_value = "auto")]
    input: Source,
    /// Language to translate speech into, such as Spanish or Portuguese (Brazil).
    #[arg(long, env = "TRANSLATE_TARGET_LANGUAGE", default_value = "English", value_name = "LANGUAGE", value_parser = parse_target_language)]
    target_language: String,
    /// Full URL of the combined streaming endpoint.
    #[arg(long, env = "TRANSLATE_URL", hide_env_values = true)]
    url: Url,
}

fn parse_target_language(value: &str) -> Result<String, &'static str> {
    let language = value.trim();
    if language.is_empty() {
        return Err("expected a target language name");
    }
    Ok(language.to_owned())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let key = std::env::var("TRANSCRIPTION_API_KEY")
        .context("set TRANSCRIPTION_API_KEY to the service's bearer key")?;
    ensure!(!key.trim().is_empty(), "TRANSCRIPTION_API_KEY is empty");
    let (stop, stopping) = watch::channel(false);
    let signals = async {
        tokio::signal::ctrl_c().await?;
        stop.send_replace(true);
        tokio::signal::ctrl_c().await?;
        bail!("interrupted")
    };
    let run = async {
        let open_input = async {
            match args.input {
                Source::Mic => audio::Input::microphone(),
                Source::Auto if io::stdin().is_terminal() => audio::Input::microphone(),
                Source::Auto | Source::Opus => audio::Input::stdin(false).await,
                Source::Pcm => audio::Input::stdin(true).await,
            }
        };
        let mut opening = stopping.clone();
        let input = tokio::select! {
            _ = opening.wait_for(|v| *v) => return Ok(()),
            result = open_input => result?,
        };
        let mime = input.content_type;
        let (tx, rx) = mpsc::channel(8);
        tokio::try_join!(
            service::translate(args.url, &key, &args.target_language, mime, rx),
            input.upload(tx, stopping)
        )?;
        Ok(())
    };
    tokio::select! { result = run => result, result = signals => result }
}

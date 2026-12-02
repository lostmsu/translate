use std::{
    io::{self, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::{Body, Client, Url, header::CONTENT_TYPE, redirect::Policy};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub async fn translate(
    url: Url,
    key: &str,
    target_language: &str,
    mime: &str,
    audio: mpsc::Receiver<Bytes>,
) -> Result<()> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(Policy::none())
        .build()?;
    let body = ReceiverStream::new(audio).map(Ok::<_, io::Error>);
    let response = client
        .post(url)
        .query(&[("translate_to", target_language), ("finalize", "true")])
        .bearer_auth(key)
        .header(CONTENT_TYPE, mime)
        .body(Body::wrap_stream(body))
        .send()
        .await
        .context("connecting to the combined streaming service")?;
    let status = response.status();
    ensure!(status.is_success(), "service returned HTTP {status}");

    let mut stream = response.bytes_stream();
    let mut line = Vec::new();
    let mut stdout = io::stdout().lock();
    let mut events = Events::default();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading translation stream")?;
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            line.extend_from_slice(part);
            if line.last() == Some(&b'\n') {
                events.handle(&line, &mut stdout)?;
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        events.handle(&line, &mut stdout)?
    }
    ensure!(
        events.completed,
        "service disconnected before session.completed"
    );
    ensure!(
        !events.refinement_failed,
        "one or more utterances could not be translated"
    );
    Ok(())
}

// Ignore the nested transcripts, timestamps and archive data attached to events.
#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    translated: Option<String>,
    message: Option<String>,
    turn: Option<u64>,
}

#[derive(Default)]
struct Events {
    completed: bool,
    refinement_failed: bool,
}

impl Events {
    fn handle(&mut self, line: &[u8], out: &mut impl Write) -> Result<()> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let event: Event = serde_json::from_slice(line).context("invalid service event")?;
        match event.kind {
            "transcript.translated" => {
                let translated = event
                    .translated
                    .context("translation event is missing its text")?;
                let text = translated.trim();
                if !text.is_empty() {
                    write!(out, "{text}\n\n")?;
                    out.flush()?;
                }
            }
            "session.completed" => self.completed = true,
            "error" => bail!(
                "streaming service: {}",
                event.message.as_deref().unwrap_or("unknown error")
            ),
            "refinement.error" => {
                let turn = event
                    .turn
                    .context("refinement error is missing its turn number")?;
                let message = event.message.as_deref().unwrap_or("unknown error");
                eprintln!("translation failed for turn {turn}: {message}");
                self.refinement_failed = true;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_each_translation_once_and_preserves_the_blank_line() -> Result<()> {
        let mut events = Events::default();
        let mut output = Vec::new();
        for event in [
            r#"{"type":"transcript.partial","text":"Hola"}"#,
            r#"{"type":"transcript.final","text":"Hola"}"#,
            r#"{"type":"transcript.translated","translated":" Hello.\n"}"#,
            r#"{"type":"audio.ack"}"#,
            r#"{"type":"transcript.translated","translated":"See you."}"#,
            r#"{"type":"session.completed","text":"Hola. Adiós."}"#,
        ] {
            events.handle(event.as_bytes(), &mut output)?;
        }
        assert_eq!(output, b"Hello.\n\nSee you.\n\n");
        assert!(events.completed);
        assert!(
            events
                .handle(br#"{"type":"transcript.translated"}"#, &mut output)
                .is_err()
        );
        Ok(())
    }
}

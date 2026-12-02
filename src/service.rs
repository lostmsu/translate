use std::{
    collections::HashMap,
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

use crate::conversation::{SpeechResult, write_utterance};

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
    // The + form requests both the speaker-tagged source and the translation.
    let target = format!(
        "+{}",
        target_language.strip_prefix('+').unwrap_or(target_language)
    );
    let response = client
        .post(url)
        .query(&[("translate_to", target.as_str()), ("finalize", "true")])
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

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    translated: Option<String>,
    message: Option<String>,
    turn: Option<u64>,
    revision: Option<u64>,
    #[serde(default)]
    result: SpeechResult,
}

#[derive(Default)]
struct Events {
    sources: HashMap<(u64, Option<u64>), SpeechResult>,
    completed: bool,
    refinement_failed: bool,
}

impl Events {
    fn handle(&mut self, line: &[u8], out: &mut impl Write) -> Result<()> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let event: Event = serde_json::from_slice(line).context("invalid service event")?;
        let key = event.turn.map(|turn| (turn, event.revision));
        match event.kind {
            "transcript.refined" => {
                if let Some(key) = key {
                    if let Some(error) = event
                        .result
                        .translation
                        .as_ref()
                        .and_then(|t| t.error.as_ref())
                    {
                        eprintln!("translation failed for turn {}: {error}", key.0);
                        self.refinement_failed = true;
                    } else {
                        self.sources.insert(key, event.result);
                    }
                }
            }
            "transcript.translated" => {
                let translated = event
                    .translated
                    .context("translation event is missing its text")?;
                let source = key.and_then(|key| self.sources.remove(&key));
                write_utterance(out, &translated, &event.result, source.as_ref())?;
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
    use serde_json::{Value, json};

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
        assert_eq!(output, b"-? Hello.\n\n-? See you.\n\n");
        assert!(events.completed);
        assert!(
            events
                .handle(br#"{"type":"transcript.translated"}"#, &mut output)
                .is_err()
        );
        Ok(())
    }

    fn refined(turn: u64, revision: u64, segments: &[(&str, &str)]) -> Value {
        let segments: Vec<_> = segments
            .iter()
            .map(|(id, text)| json!({"speaker":id, "text":text}))
            .collect();
        json!({"type":"transcript.refined","turn":turn,"revision":revision,"result":{"speaker_segments":segments}})
    }

    fn translated(turn: u64, revision: u64, text: &str) -> Value {
        json!({"type":"transcript.translated","turn":turn,"revision":revision,"translated":text,
               "result":{"speaker_segments":[{"speaker":"Speaker 1","text":text}]}})
    }

    fn render(events: &[Value]) -> Result<String> {
        let mut state = Events::default();
        let mut output = Vec::new();
        for event in events {
            state.handle(&serde_json::to_vec(event)?, &mut output)?;
        }
        Ok(String::from_utf8(output)?)
    }

    #[test]
    fn labels_each_speaker_and_separates_only_completed_utterances() -> Result<()> {
        let exchange = refined(
            0,
            2,
            &[
                ("Speaker 1", "¡Hola!"),
                ("Speaker 2", "¡Hola!"),
                ("Speaker 1", "¿Cómo estás?"),
                ("Speaker 2", "Estoy bien, gracias."),
            ],
        );
        let next = refined(1, 3, &[("Speaker 2", "¡Adiós!")]);
        assert_eq!(
            render(&[
                exchange,
                next,
                translated(0, 2, "Hi! Hi! How is it going? I am well, thank you!"),
                translated(1, 3, "Bye!")
            ])?,
            "-0 Hi!\n-1 Hi!\n-0 How is it going?\n-1 I am well, thank you!\n\n-1 Bye!\n\n"
        );
        Ok(())
    }

    #[test]
    fn uses_translated_segments_directly() -> Result<()> {
        let event = json!({"type":"transcript.translated", "translated":"[Speaker 2]: はい。 [Speaker 1]: またね。",
                           "result":{"speaker_segments":[{"speaker":"Speaker 2","text":"はい。"},
                                                         {"speaker":"Speaker 1","text":"またね。"}]}});
        assert_eq!(render(&[event])?, "-1 はい。\n-0 またね。\n\n");
        Ok(())
    }

    #[test]
    fn preserves_unspaced_translated_text_with_word_speaker_labels() -> Result<()> {
        let mut event = translated(2, 1, "はい、いいえ。");
        event["result"]["words"] = json!([{"word":"はい","speaker":"Speaker 1"},
                                          {"word":"いいえ","speaker":"Speaker 2"}]);
        assert_eq!(render(&[event])?, "-0 はい、\n-1 いいえ。\n\n");
        Ok(())
    }

    #[test]
    fn keeps_several_translated_sentences_spoken_by_one_person_on_one_line() -> Result<()> {
        let source = refined(
            0,
            1,
            &[("Speaker 1", "Hola. ¿Vienes?"), ("Speaker 2", "¡Claro!")],
        );
        assert_eq!(
            render(&[source, translated(0, 1, "Hi. Are you coming? Of course!")])?,
            "-0 Hi. Are you coming?\n-1 Of course!\n\n"
        );
        Ok(())
    }

    #[test]
    fn matches_spoken_words_when_the_translation_changes_sentence_boundaries() -> Result<()> {
        let source = refined(
            0,
            1,
            &[
                ("Speaker 1", "Good morning, when is the train?"),
                ("Speaker 2", "Soon."),
            ],
        );
        assert_eq!(
            render(&[
                source,
                translated(0, 1, "Good morning. When is the train? Soon!")
            ])?,
            "-0 Good morning. When is the train?\n-1 Soon!\n\n"
        );
        Ok(())
    }

    #[test]
    fn aligns_words_to_source_speakers_when_sentence_counts_differ() -> Result<()> {
        let mut source = refined(0, 1, &[("Speaker 1", "Sí."), ("Speaker 2", "Ahora.")]);
        source["result"]["words"] = json!([{"word":"Sí.","speaker":"Speaker 1","start":0,"end":0.5},
                                           {"word":"Ahora.","speaker":"Speaker 2","start":0.8,"end":1}]);
        let mut target = translated(0, 1, "Yes, now.");
        target["result"]["words"] = json!([{"word":"Yes","speaker":"Speaker 1","start":0,"end":0.4},
                                           {"word":"now","speaker":"Speaker 1","start":0.8,"end":1}]);
        assert_eq!(render(&[source, target])?, "-0 Yes,\n-1 now.\n\n");
        Ok(())
    }

    #[test]
    fn preserves_ambiguous_text_and_pairs_only_matching_revisions() -> Result<()> {
        let source = refined(0, 1, &[("Speaker 1", "¡Sí!"), ("Speaker 2", "¿Hoy?")]);
        let stale = refined(1, 1, &[("Speaker 3", "Hola.")]);
        assert_eq!(
            render(&[
                source,
                stale,
                translated(0, 1, "Yes, today?"),
                translated(1, 2, "Hello.")
            ])?,
            "-? Yes, today?\n\n-0 Hello.\n\n"
        );
        Ok(())
    }

    #[test]
    fn reports_failure_of_the_translation_paired_with_a_successful_transcript() -> Result<()> {
        let mut state = Events::default();
        let mut output = Vec::new();
        state.handle(br#"{"type":"transcript.refined","turn":1,"revision":1,"result":{"translation":{"error":"failed"}}}"#, &mut output)?;
        assert!(state.refinement_failed && state.sources.is_empty() && output.is_empty());
        Ok(())
    }
}

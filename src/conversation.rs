use std::io::{self, Write};

use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default, Deserialize)]
pub struct SpeechResult {
    #[serde(default)]
    speaker_segments: Vec<Segment>,
    #[serde(default)]
    words: Vec<Word>,
    pub translation: Option<TranslationStatus>,
}

#[derive(Deserialize)]
pub struct TranslationStatus {
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct Segment {
    speaker: String,
    text: String,
}

#[derive(Deserialize)]
struct Word {
    word: String,
    speaker: Option<String>,
    start: Option<f64>,
    end: Option<f64>,
}

// The service converts the model's zero-based tags into "Speaker 1", etc.
type Speaker = Option<u32>;
type Line<'a> = (Speaker, &'a str);

fn speaker(label: &str) -> Speaker {
    label
        .strip_prefix("Speaker ")?
        .parse::<u32>()
        .ok()?
        .checked_sub(1)
}

pub fn write_utterance(
    out: &mut impl Write,
    translated: &str,
    target: &SpeechResult,
    source: Option<&SpeechResult>,
) -> io::Result<()> {
    let text = translated.trim();
    if text.is_empty() {
        return Ok(());
    }
    let mut previous = None;
    for (id, part) in conversation_lines(text, target, source) {
        for fragment in part.lines().map(str::trim).filter(|s| !s.is_empty()) {
            if previous != Some(id) {
                if previous.is_some() {
                    writeln!(out)?;
                }
                match id {
                    Some(n) => write!(out, "-{n} ")?,
                    None => write!(out, "-? ")?,
                }
            } else {
                write!(out, " ")?;
            }
            write!(out, "{fragment}")?;
            previous = Some(id);
        }
    }
    if previous.is_some() {
        write!(out, "\n\n")?;
        out.flush()?;
    }
    Ok(())
}

fn conversation_lines<'a>(
    text: &'a str,
    target: &'a SpeechResult,
    source: Option<&'a SpeechResult>,
) -> Vec<Line<'a>> {
    let segments = &target.speaker_segments;
    if segments.len() > 1
        || segments
            .first()
            .is_some_and(|s| s.speaker != "Speaker 1" || text.contains("[Speaker "))
    {
        return segments
            .iter()
            .map(|s| (speaker(&s.speaker), s.text.as_str()))
            .collect();
    }

    // An untagged translation is reported as one "Speaker 1" segment even
    // when the paired speaker-mode inference distinguishes several voices.
    let target_label = |w: &Word| w.speaker.as_deref().and_then(speaker);
    let mut labels = target.words.iter().filter_map(target_label);
    let first = labels.next();
    let multiple_word_speakers = labels.any(|id| Some(id) != first);
    if multiple_word_speakers && let Some(lines) = word_lines(text, &target.words, target_label) {
        return lines;
    }

    if let Some(source) = source
        && let Some(first_segment) = source.speaker_segments.first()
    {
        if source
            .speaker_segments
            .iter()
            .all(|s| s.speaker == first_segment.speaker)
        {
            return vec![(speaker(&first_segment.speaker), text)];
        }
        if let Some(lines) = matching_word_lines(text, &source.speaker_segments) {
            return lines;
        }
        if let Some(lines) = sentence_lines(text, &source.speaker_segments) {
            return lines;
        }
        return timed_lines(text, &target.words, &source.words)
            .unwrap_or_else(|| vec![(None, text)]);
    }
    if multiple_word_speakers {
        return vec![(None, text)];
    }
    let id = first.or_else(|| segments.first().and_then(|s| speaker(&s.speaker)));
    vec![(id, text)]
}

// Speech already in the target language may receive different punctuation
// or capitalization in the two inferences. Keep the translated rendering.
fn matching_word_lines<'a>(text: &'a str, source: &[Segment]) -> Option<Vec<Line<'a>>> {
    let mut target = text.unicode_word_indices().peekable();
    let mut lines = Vec::new();
    let mut start = 0;
    for segment in source {
        let mut words = segment.text.unicode_words().peekable();
        words.peek()?;
        for word in words {
            let (_, next) = target.next()?;
            if word != next && word.to_lowercase() != next.to_lowercase() {
                return None;
            }
        }
        let end = target.peek().map_or(text.len(), |&(offset, _)| offset);
        lines.push((speaker(&segment.speaker), &text[start..end]));
        start = end;
    }
    target.next().is_none().then_some(lines)
}

// Translations can merge or split sentences. Both sets of word times refer
// to the same audio, so a source speaker transition gives a target boundary.
fn timed_lines<'a>(text: &'a str, target: &[Word], source: &[Word]) -> Option<Vec<Line<'a>>> {
    let mut transitions = Vec::new();
    let mut previous_end = None;
    for word in source {
        let (start, end) = (word.start?, word.end?);
        let id = word.speaker.as_deref().and_then(speaker);
        if transitions.last().map(|&(_, last)| last) != Some(id) {
            transitions.push((previous_end.map_or(start, |t: f64| (t + start) / 2.), id));
        }
        previous_end = Some(end);
    }
    if transitions.len() < 2 {
        return None;
    }
    let lines = word_lines(text, target, |word| {
        let middle = (word.start? + word.end?) / 2.;
        let i = transitions.partition_point(|&(boundary, _)| boundary <= middle);
        transitions[i.saturating_sub(1)].1
    })?;
    // Cross-language timings sometimes collapse onto just one person's speech.
    // In that case they give no credible boundary for a multi-speaker clip.
    (lines.len() >= 2).then_some(lines)
}

// When sentence counts agree, transfer whole sentences in order. CTC word
// times for translated speech can drift when the languages sound different.
fn sentence_lines<'a>(text: &'a str, source: &[Segment]) -> Option<Vec<Line<'a>>> {
    let mut sentences = text
        .split_sentence_bound_indices()
        .filter(|(_, s)| !s.trim().is_empty());
    let mut lines = Vec::new();
    let mut start = 0;
    for segment in source {
        let count = segment
            .text
            .split_sentence_bounds()
            .filter(|s| !s.trim().is_empty())
            .count();
        if count == 0 {
            continue;
        }
        let (offset, last) = sentences.nth(count - 1)?;
        let end = offset + last.len();
        lines.push((speaker(&segment.speaker), &text[start..end]));
        start = end;
    }
    (sentences.next().is_none() && !lines.is_empty()).then_some(lines)
}

// Find boundaries in the original translation so punctuation and languages
// without spaces survive word alignment. An incomplete word list cannot
// justify attributing omitted speech to an adjacent speaker.
fn word_lines<'a>(
    text: &'a str,
    words: &[Word],
    label: impl Fn(&Word) -> Speaker,
) -> Option<Vec<Line<'a>>> {
    let mut lines = Vec::new();
    let mut end = 0;
    let mut run_start = 0;
    let mut previous = None;
    for word in words {
        let token = word.word.trim();
        if token.is_empty() {
            continue;
        }
        let gap = text[end..].find(token)?;
        let offset = end + gap;
        if text[end..offset].chars().any(char::is_alphanumeric) {
            return None;
        }
        let id = label(word);
        if let Some(last) = previous
            && last != id
        {
            lines.push((last, &text[run_start..offset]));
            run_start = offset;
        }
        previous = Some(id);
        end = offset + token.len();
    }
    if text[end..].chars().any(char::is_alphanumeric) {
        return None;
    }
    lines.push((previous?, &text[run_start..]));
    Some(lines)
}

use std::path::Path;

const LAST_LINE_SENTINEL_DURATION: f32 = 100.0;
const SAME_TIMESTAMP_EPSILON: f32 = 0.005;

#[derive(Clone, Debug, PartialEq)]
pub struct LyricWord {
    pub time: f32,
    pub duration: f32,
    pub text: slint::SharedString,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub time: f32,
    pub duration: f32,
    pub text: slint::SharedString,
    pub words: Vec<LyricWord>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayWord<'a> {
    pub time: f32,
    pub duration: f32,
    pub text: &'a str,
    pub space_after: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayLyricLine<'a> {
    pub time: f32,
    pub end_time: f32,
    pub text: &'a str,
    pub translation: String,
    pub words: Vec<DisplayWord<'a>>,
}

pub fn read_lyrics(path: &Path, embedded: Option<&str>) -> Vec<LyricLine> {
    let lines = parse_lyrics(embedded.unwrap_or_default());
    if !lines.is_empty() {
        return lines;
    }
    std::fs::read_to_string(path.with_extension("lrc"))
        .map(|s| parse_lyrics(&s))
        .unwrap_or_default()
}

fn parse_stamp_seconds(stamp: &str) -> Option<f32> {
    let (minutes, rest) = stamp.split_once(':')?;
    let m = minutes.parse::<u32>().ok()?;
    let s = if let Some((secs, frac)) = rest.split_once(':') {
        if secs.is_empty()
            || frac.is_empty()
            || !secs.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
        {
            return None;
        }
        format!("{secs}.{frac}").parse::<f32>().ok()?
    } else {
        rest.parse::<f32>().ok()?
    };
    (0.0..60.0).contains(&s).then_some(m as f32 * 60.0 + s)
}

/// Parses enhanced LRC inline word timestamps (`<mm:ss.xx>word`), returning the
/// clean joined text and any extracted word spans (durations finalized later).
fn parse_inline_words(raw: &str, line_time: f32) -> (slint::SharedString, Vec<LyricWord>) {
    let mut words = Vec::new();
    // Start of the word being collected; `None` until the first valid tag.
    let mut start: Option<f32> = None;
    let mut text = String::new();
    let mut rest = raw;

    while let Some(open) = rest.find('<') {
        let (before, after) = (&rest[..open], &rest[open + 1..]);
        let Some((ts, tail)) =
            after.split_once('>').and_then(|(tag, tail)| Some((parse_stamp_seconds(tag)?, tail)))
        else {
            text.push_str(before);
            text.push('<');
            rest = after;
            continue;
        };
        if !before.is_empty() {
            text.push_str(before);
            start.get_or_insert(line_time);
        }
        if let Some(start) = start
            && !text.is_empty()
        {
            words.push(LyricWord {
                time: start,
                duration: (ts - start).max(0.0),
                text: text.as_str().into(),
            });
            text.clear();
        }
        start = Some(ts);
        rest = tail;
    }
    text.push_str(rest);

    let Some(start) = start else {
        return (raw.trim().into(), Vec::new());
    };
    if !text.is_empty() {
        words.push(LyricWord {
            time: start,
            duration: 0.0,
            text: text.into(),
        });
    }
    words.shrink_to_fit();
    // Every character after a valid tag lands in exactly one word.
    let plain: String = words.iter().map(|word| word.text.as_str()).collect();
    (plain.trim().into(), words)
}

pub fn parse_lyrics(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut times = Vec::new();
    // Splitting on either byte also covers CRLF; the empty pieces have no timestamp.
    for line in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
        times.clear();
        let mut rest = line.trim();
        while let Some((stamp, tail)) = rest.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let Some(secs) = parse_stamp_seconds(stamp) else {
                break;
            };
            times.push(secs);
            rest = tail;
        }
        let Some((&first_time, repeats)) = times.split_first() else {
            continue;
        };
        let (clean, base_words) = parse_inline_words(rest.trim(), first_time);
        if clean.is_empty() {
            continue;
        }
        let first_index = lines.len();
        lines.push(LyricLine {
            time: first_time,
            duration: LAST_LINE_SENTINEL_DURATION,
            text: clean,
            words: base_words,
        });
        for &time in repeats {
            let mut repeated = lines[first_index].clone();
            repeated.time = time;
            let shift = time - first_time;
            for word in &mut repeated.words {
                word.time = (word.time + shift).max(0.0);
            }
            lines.push(repeated);
        }
    }
    lines.sort_by(|a, b| a.time.total_cmp(&b.time));
    for i in 1..lines.len() {
        lines[i - 1].duration = lines[i].time - lines[i - 1].time;
    }
    finalize_inline_word_durations(&mut lines);
    lines
}

/// End of `line` from its LRC timing, unless the duration is the last-line placeholder.
fn timed_end(line: &LyricLine) -> Option<f32> {
    (line.duration > 0.0 && line.duration < LAST_LINE_SENTINEL_DURATION - 0.5)
        .then_some(line.time + line.duration)
}

fn finalize_inline_word_durations(lines: &mut [LyricLine]) {
    for line in lines {
        let end = timed_end(line);
        if let Some(last) = line.words.last_mut()
            && last.duration <= 0.0
        {
            let est = match end {
                Some(end) => end - last.time,
                None => last.text.chars().count() as f32 * 0.25,
            };
            last.duration = est.clamp(0.15, 2.5);
        }
    }
}

/// Adds `text` as a translation of `primary`, skipping repeats.
pub(crate) fn push_translation(translation: &mut String, primary: &str, text: &str) {
    if text == primary || translation.split(" / ").any(|part| part == text) {
        return;
    }
    if !translation.is_empty() {
        translation.push_str(" / ");
    }
    translation.push_str(text);
}

fn normalize_timed_words(words: &[LyricWord]) -> Vec<DisplayWord<'_>> {
    let mut out: Vec<DisplayWord> = Vec::new();
    // Parsers never emit empty words, so a whitespace-only word has a leading space
    // and has already marked the gap before it is skipped.
    for word in words {
        if word.text.starts_with(char::is_whitespace)
            && let Some(prev) = out.last_mut()
        {
            prev.space_after = true;
        }
        let trimmed = word.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(DisplayWord {
            time: word.time,
            duration: word.duration.max(0.05),
            text: trimmed,
            space_after: word.text.ends_with(char::is_whitespace),
        });
    }
    if let Some(last) = out.last_mut() {
        last.space_after = false;
    }
    out
}

/// Groups consecutive lines that share a timestamp into primary + translation
/// pairs and keeps explicit word-level sweep timings intact while leaving plain
/// line-synced LRC unsplit.
pub fn group_for_display(lines: &[LyricLine], track_duration: f32) -> Vec<DisplayLyricLine<'_>> {
    let mut result: Vec<DisplayLyricLine<'_>> = Vec::new();
    let mut explicit_ends: Vec<Option<f32>> = Vec::new();

    let explicit_end_of = |line: &LyricLine| -> Option<f32> {
        if line.words.is_empty() {
            return None;
        }
        let word_end = line.words.iter().map(|w| w.time + w.duration).fold(line.time, f32::max);
        Some(word_end.max(timed_end(line).unwrap_or(word_end)))
    };

    for line in lines {
        let text = line.text.trim();
        if text.is_empty() || !line.time.is_finite() || line.time < 0.0 {
            continue;
        }
        if let Some(last) = result.last_mut()
            && (line.time - last.time).abs() < SAME_TIMESTAMP_EPSILON
        {
            push_translation(&mut last.translation, last.text, text);
            if last.words.is_empty() && !line.words.is_empty() {
                last.words = normalize_timed_words(&line.words);
                *explicit_ends.last_mut().unwrap() = explicit_end_of(line);
            }
            continue;
        }
        explicit_ends.push(explicit_end_of(line));
        result.push(DisplayLyricLine {
            time: line.time,
            end_time: 0.0,
            text,
            translation: String::new(),
            words: normalize_timed_words(&line.words),
        });
    }

    for i in 0..result.len() {
        let start = result[i].time;
        let next_start = result.get(i + 1).map(|next| next.time);
        let fallback_end = match next_start {
            Some(next) if next > start => next,
            _ if track_duration > start => track_duration,
            _ => start + LAST_LINE_SENTINEL_DURATION,
        };
        let end = match explicit_ends[i] {
            Some(exp) if exp > start => match next_start {
                Some(next) if next > start => exp.min(next),
                _ => exp,
            },
            _ => fallback_end,
        };
        result[i].end_time = end.max(start + 0.1);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct TempCleanup(Vec<PathBuf>);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn parses_bom_zero_and_repeated_stamps_in_time_order() {
        let lines = parse_lyrics("\u{feff}[00:03][00:00] First\n[ar:artist]\n[00:01.25]Middle");
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].time, lines[0].duration, lines[0].text.as_str()), (0., 1.25, "First"));
        assert_eq!(lines[2].time, 3.);
    }

    #[test]
    fn parses_enhanced_lrc_inline_word_timestamps_and_preserves_literal_angles() {
        let lines = parse_lyrics(
            "[00:01.00]<00:01.00>what <00:01.50>is <00:02.00>real?\n\
             [00:03.00]love <3 you\n\
             [00:05.00]lead <00:05.50>tail",
        );
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "what is real?");
        assert_eq!(lines[0].words.len(), 3);
        assert_eq!((lines[0].words[0].text.as_str(), lines[0].words[0].time), ("what ", 1.0));
        assert!((lines[0].words[0].duration - 0.5).abs() < 1e-4);
        assert_eq!((lines[0].words[2].text.as_str(), lines[0].words[2].time), ("real?", 2.0));
        assert!(lines[0].words[2].duration > 0.1);

        assert_eq!(lines[1].text, "love <3 you");
        assert!(lines[1].words.is_empty());

        assert_eq!(lines[2].text, "lead tail");
        assert_eq!(lines[2].words.len(), 2);
        assert_eq!((lines[2].words[0].text.as_str(), lines[2].words[0].time), ("lead ", 5.0));
        assert_eq!((lines[2].words[1].text.as_str(), lines[2].words[1].time), ("tail", 5.5));
    }

    #[test]
    fn repeated_stamps_shift_words_relative_to_the_first_stamp() {
        let lines = parse_lyrics("[00:05][00:09][00:01]<00:05.25>one <00:05.75>two");
        assert_eq!(lines.len(), 3);
        for (line, time) in lines.iter().zip([1., 5., 9.]) {
            assert_eq!(line.time, time);
            assert_eq!(line.text, "one two");
            assert_eq!(line.words.len(), 2);
            assert_eq!(line.words[0].time, time + 0.25);
            assert_eq!(line.words[0].duration, 0.5);
            assert_eq!(line.words[1].time, time + 0.75);
        }
    }

    #[test]
    fn groups_bilingual_lines_without_splitting_plain_lrc_and_keeps_timed_words() {
        let lines = parse_lyrics(
            "[00:01.54]夢ならば\n\
             [00:01.54]如果只是一场梦\n\
             [00:04.00]<00:04.00>was <00:04.50>heißt <00:05.00>Wirklichkeit?\n\
             [00:08.00]also,sehen wir vom Bildschirm auf",
        );
        let display = group_for_display(&lines, 180.0);
        assert_eq!(display.len(), 3);
        assert_eq!(display[0].text, "夢ならば");
        assert_eq!(display[0].translation, "如果只是一场梦");
        assert!((display[0].end_time - 4.0).abs() < 1e-3);
        assert!(display[0].words.is_empty());

        assert_eq!(display[1].text, "was heißt Wirklichkeit?");
        let tokens: Vec<_> = display[1].words.iter().map(|w| (w.text, w.space_after)).collect();
        assert_eq!(tokens, vec![("was", true), ("heißt", true), ("Wirklichkeit?", false)]);
        for pair in display[1].words.windows(2) {
            assert!(pair[1].time >= pair[0].time);
        }

        // Plain last line keeps words empty and extends to track duration.
        assert!(display[2].words.is_empty());
        assert!((display[2].end_time - 180.0).abs() < 1e-3);
    }

    #[test]
    fn read_lyrics_prefers_embedded_and_falls_back_to_sidecar_lrc() {
        let base =
            std::env::temp_dir().join(format!("sealmusic_lyrics_test_{}", std::process::id()));
        let audio_path = base.with_extension("flac");
        let lrc_path = base.with_extension("lrc");
        let _cleanup = TempCleanup(vec![lrc_path.clone()]);

        std::fs::write(&lrc_path, "[00:05.00]Sidecar line\n").unwrap();

        let embedded_first = read_lyrics(&audio_path, Some("[00:01.00]Embedded line"));
        assert_eq!(embedded_first.len(), 1);
        assert_eq!(
            (embedded_first[0].time, embedded_first[0].text.as_str()),
            (1., "Embedded line")
        );

        let fallback_none = read_lyrics(&audio_path, None);
        assert_eq!(fallback_none.len(), 1);
        assert_eq!((fallback_none[0].time, fallback_none[0].text.as_str()), (5., "Sidecar line"));

        let fallback_untimed = read_lyrics(&audio_path, Some("Untimed lyrics text"));
        assert_eq!(fallback_untimed.len(), 1);
        assert_eq!(fallback_untimed[0].text, "Sidecar line");
    }
}

use std::collections::{HashMap, HashSet};

pub(crate) fn normalized_lang(code: &str) -> &'static str {
    let lower = code.to_lowercase();
    let base = lower.split(['-', '_']).next().unwrap_or_default();
    match base {
        "en" => "en",
        "pt" => "pt",
        "fr" => "fr",
        "de" => "de",
        "ja" => "ja",
        "zh" => "zh",
        "ru" => "ru",
        "ar" => "ar",
        "hi" => "hi",
        _ => "es",
    }
}

pub(crate) fn clean_transcript(input: &str) -> String {
    let mut cleaned_lines: Vec<String> = Vec::new();
    let mut seen = HashSet::new();

    for raw_line in input.lines() {
        let mut line = raw_line.replace('♪', " ");
        for noise in ["[Music]", "[Applause]", "[Laughter]"] {
            line = line.replace(noise, " ");
        }
        line = collapse_whitespace(&line);
        line = line
            .trim_matches(|c: char| c == '[' || c == ']')
            .trim()
            .to_string();
        line = dedupe_repeated_halves(&line);
        line = collapse_whitespace(&line);

        if let Some(previous) = cleaned_lines.last() {
            line = strip_rolling_overlap(previous, &line);
            line = collapse_whitespace(&line);
        }

        if line.is_empty() {
            continue;
        }

        let normalized = normalize_for_dedup(&line);
        if normalized.len() < 8 || is_noise_line(&normalized) {
            continue;
        }
        if !seen.insert(normalized) {
            continue;
        }

        cleaned_lines.push(line);
    }

    cleaned_lines.join("\n")
}

/// Drops the prefix of `current` that repeats the tail of `previous`.
///
/// YouTube auto-captions roll: each line starts by repeating the last words of
/// the line before it. Joined without this step, the text repeats whole phrases
/// ("...que pesa medio" + "algo, porque un modelo que pesa medio...") and both
/// the model and the extractive fallback end up echoing fragments.
pub(crate) fn strip_rolling_overlap(previous: &str, current: &str) -> String {
    let previous_words = previous.split_whitespace().collect::<Vec<_>>();
    let current_words = current.split_whitespace().collect::<Vec<_>>();
    if previous_words.is_empty() || current_words.is_empty() {
        return current.to_string();
    }

    // Normalize each word once: comparing normalized words pairwise would build a
    // String for every comparison, and this runs for every caption line.
    let previous_normalized = previous_words
        .iter()
        .map(|word| normalize_word(word))
        .collect::<Vec<_>>();
    let current_normalized = current_words
        .iter()
        .map(|word| normalize_word(word))
        .collect::<Vec<_>>();

    let max_overlap = previous_normalized.len().min(current_normalized.len());
    for overlap in (1..=max_overlap).rev() {
        let tail = &previous_normalized[previous_normalized.len() - overlap..];
        let head = &current_normalized[..overlap];
        if tail == head {
            return current_words[overlap..].join(" ");
        }
    }

    current.to_string()
}

/// Lowercased alphanumeric core of a word, so punctuation and case do not defeat
/// the overlap comparison.
fn normalize_word(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub(crate) fn dedupe_repeated_halves(line: &str) -> String {
    let words = line.split_whitespace().collect::<Vec<_>>();
    if words.len() >= 6 && words.len() % 2 == 0 {
        let half = words.len() / 2;
        if words[..half] == words[half..] {
            return words[..half].join(" ");
        }
    }
    line.to_string()
}

pub(crate) fn normalize_for_dedup(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn is_noise_line(line: &str) -> bool {
    let words = line.split_whitespace().collect::<Vec<_>>();
    words.len() < 3 || words.windows(2).all(|w| w[0] == w[1])
}

pub(crate) fn limit_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

#[cfg(test)]
pub(crate) fn split_into_chunks(input: &str, chunk_size: usize, max_chunks: usize) -> Vec<String> {
    split_into_chunks_reporting(input, chunk_size, max_chunks).0
}

/// Same split, but also reports whether the `max_chunks` cap dropped content, so
/// the caller can tell the user instead of silently summarizing only a prefix.
pub(crate) fn split_into_chunks_reporting(
    input: &str,
    chunk_size: usize,
    max_chunks: usize,
) -> (Vec<String>, bool) {
    if input.is_empty() {
        return (Vec::new(), false);
    }

    let lines: Vec<&str> = input.lines().collect();
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut truncated = false;

    for (index, line) in lines.iter().enumerate() {
        let proposed_len = current.chars().count() + line.chars().count() + 1;
        if proposed_len > chunk_size && !current.is_empty() {
            chunks.push(current.trim().to_string());
            current.clear();
            if chunks.len() >= max_chunks {
                truncated = lines[index..].iter().any(|line| !line.trim().is_empty());
                break;
            }
        }

        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }

    if chunks.len() < max_chunks && !current.trim().is_empty() {
        chunks.push(current.trim().to_string());
    }

    (chunks, truncated)
}

pub(crate) fn select_relevant_sentences(text: &str, limit: usize) -> Vec<String> {
    let sentences = text
        .split_terminator(['.', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| s.len() > 35)
        .map(normalize_text)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();

    if sentences.is_empty() {
        return Vec::new();
    }

    let mut freq = HashMap::<String, usize>::new();
    for sentence in &sentences {
        for word in keywords(sentence) {
            *freq.entry(word).or_default() += 1;
        }
    }

    let mut scored = sentences
        .iter()
        .enumerate()
        .map(|(idx, sentence)| {
            let score = keywords(sentence)
                .into_iter()
                .map(|w| freq.get(&w).copied().unwrap_or(0))
                .sum::<usize>();
            (idx, score, sentence.clone())
        })
        .collect::<Vec<_>>();

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut top = scored.into_iter().take(limit).collect::<Vec<_>>();
    top.sort_by_key(|item| item.0);
    top.into_iter().map(|(_, _, s)| s).collect()
}

pub(crate) fn keywords(sentence: &str) -> Vec<String> {
    sentence
        .to_lowercase()
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != 'ñ'))
        .filter(|w| w.len() > 4)
        .map(|w| w.to_string())
        .collect()
}

pub(crate) fn normalize_text(input: &str) -> String {
    collapse_whitespace(input)
        .trim()
        .trim_matches('.')
        .to_string()
        + "."
}

pub(crate) fn dedup_items(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let key = normalize_for_dedup(&item);
        if key.len() < 8 || !seen.insert(key) {
            continue;
        }
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        clean_transcript, limit_chars, split_into_chunks, split_into_chunks_reporting,
        strip_rolling_overlap,
    };

    #[test]
    fn clean_transcript_collapses_rolling_caption_overlap() {
        let raw = "te estaba vendiendo algo, porque un modelo que pesa medio\n\
                   algo, porque un modelo que pesa medio terabyte no se mete\n\
                   terabyte no se mete en una grafica de consumo";
        let cleaned = clean_transcript(raw);
        assert_eq!(
            cleaned,
            "te estaba vendiendo algo, porque un modelo que pesa medio\n\
             terabyte no se mete\n\
             en una grafica de consumo"
        );
        assert!(!cleaned.contains("medio algo"));
        assert!(!cleaned.contains("se mete terabyte"));
    }

    #[test]
    fn strip_rolling_overlap_keeps_unrelated_lines_whole() {
        assert_eq!(
            strip_rolling_overlap("hola mundo", "contenido distinto"),
            "contenido distinto"
        );
        assert_eq!(
            strip_rolling_overlap("hola mundo", "mundo entero"),
            "entero"
        );
    }

    #[test]
    fn strip_rolling_overlap_ignores_case_and_punctuation() {
        assert_eq!(
            strip_rolling_overlap("Hola, MUNDO.", "mundo entero, otra vez"),
            "entero, otra vez"
        );
        assert_eq!(
            strip_rolling_overlap("hola mundo", "mundo"),
            "",
            "a line fully covered by the previous tail leaves nothing"
        );
        assert_eq!(strip_rolling_overlap("", "linea suelta"), "linea suelta");
    }

    #[test]
    fn clean_transcript_keeps_lines_without_overlap() {
        let raw = "primera linea distinta\nsegunda linea sin relacion";
        assert_eq!(
            clean_transcript(raw),
            "primera linea distinta\nsegunda linea sin relacion"
        );
    }

    #[test]
    fn clean_transcript_removes_noise_and_duplicates() {
        let raw = "[Music]\nHola hola hola\nHola hola hola\nContenido real de prueba";
        let cleaned = clean_transcript(raw);
        assert!(cleaned.contains("Contenido real de prueba"));
        assert!(!cleaned.contains("[Music]"));
    }

    #[test]
    fn limit_chars_respects_max() {
        let text = "abcdef";
        assert_eq!(limit_chars(text, 3), "abc");
    }

    #[test]
    fn split_into_chunks_reports_a_dropped_tail() {
        let input = "a\nb\nc\nd\ne\nf";
        let (chunks, truncated) = split_into_chunks_reporting(input, 3, 2);
        assert_eq!(chunks.len(), 2);
        assert!(truncated, "the cap dropped the remaining lines");

        let (all, truncated) = split_into_chunks_reporting(input, 100, 2);
        assert_eq!(all.len(), 1);
        assert!(!truncated, "everything fit in one chunk");
    }

    #[test]
    fn split_into_chunks_respects_max_chunks() {
        let input = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl";
        let chunks = split_into_chunks(input, 3, 2);
        assert!(chunks.len() <= 2);
    }
}

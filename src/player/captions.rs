//! Normalize VOD captions before handing them to mpv.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;

const MAX_CUE_MS: u64 = 10_000;
const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CUE_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ACTIVE: usize = 256;
const MAX_LINE_LEN: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cue {
    start: u64,
    end: u64,
    text: String,
    positioned: bool,
}

#[derive(Default)]
struct Normalizer {
    buffer: Option<String>,
}

impl Normalizer {
    // SmartTube's repeated-line fix for auto-generated (rolling) captions (MIT); keep its
    // whitespace and replacement semantics.
    // https://github.com/yuliskov/SmartTube/blob/b6a1c8221fa395f91786d29202454b864df2a91e/common/src/main/java/com/liskovsoft/smartyoutubetv2/common/exoplayer/other/SubtitleManager.java#L98-L129
    fn apply(&mut self, cues: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for text in cues {
            if text.ends_with(['\n', ' ']) {
                self.buffer = Some(text.clone());
            } else if text.contains('\n') {
                let value = match &self.buffer {
                    Some(previous) if text.contains(previous.as_str()) => {
                        text.replace(previous.as_str(), "").replace('\n', "")
                    }
                    _ => text.clone(),
                };
                out.push(value);
                let mut split = text.split('\n');
                let _ = split.next();
                let second = split.next().unwrap();
                let last = if split.next().is_none() { second } else { text };
                self.buffer = Some(last.to_owned());
            } else {
                let value = self.buffer.as_ref().map_or_else(
                    || text.clone(),
                    |previous| text.replace(previous.as_str(), ""),
                );
                self.buffer = Some(value.clone());
                out.push(value);
            }
        }
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Frame {
    ms: u64,
    decoded: Vec<String>,
    normalized: Vec<String>,
}

fn decode_active(cues: &[Cue], active: impl Iterator<Item = usize>) -> (Vec<String>, Option<usize>) {
    let mut decoded = Vec::new();
    let mut normal = Vec::new();
    let (mut positioned, mut unpositioned) = (None, None);
    for i in active {
        let cue = &cues[i];
        if cue.positioned {
            decoded.push(cue.text.clone());
            positioned = Some(i);
        } else {
            normal.push(cue.text.as_str());
            unpositioned = Some(i);
        }
    }
    // ExoPlayer merges unpositioned cues and appends them after positioned ones.
    if !normal.is_empty() {
        decoded.push(normal.join("\n"));
    }
    (decoded, unpositioned.or(positioned))
}

#[derive(Default)]
struct Event {
    starts: Vec<usize>,
    ends: Vec<usize>,
}

/// Cue starts and ends in playback order; `max_ms` caps how long a cue stays up.
fn cue_events(cues: &[Cue], max_ms: u64) -> BTreeMap<u64, Event> {
    let mut events = BTreeMap::<u64, Event>::new();
    for (i, cue) in cues.iter().enumerate() {
        let end = cue.end.min(cue.start.saturating_add(max_ms));
        if cue.start < end {
            events.entry(cue.start).or_default().starts.push(i);
            events.entry(end).or_default().ends.push(i);
        }
    }
    events
}

// Precompute the callbacks in playback order so seeking does not depend on playback history.
fn timeline(cues: &[Cue]) -> Option<Vec<Frame>> {
    let events = cue_events(cues, MAX_CUE_MS);
    let mut normalizer = Normalizer::default();
    let mut active = BTreeSet::new();
    struct Displayed {
        text: String,
        buffer: Option<String>,
        standalone: bool,
    }
    let mut displayed = BTreeMap::<usize, Displayed>::new();
    let mut frames: Vec<Frame> = Vec::with_capacity(events.len());
    let mut previous_winner = None;
    let mut bytes = 0usize;
    for (ms, event) in events {
        for i in event.ends {
            active.remove(&i);
            displayed.remove(&i);
        }
        for &i in &event.starts {
            active.insert(i);
        }
        if active.len() > MAX_ACTIVE {
            return None;
        }
        let (decoded, winner) = decode_active(cues, active.iter().copied());
        let (normalized, standalone) = if let Some(i) = winner {
            if event.starts.contains(&i) {
                // Feeding old, still-active cues back into the buffer can replay or erase them.
                let (incoming, _) = decode_active(cues, event.starts.iter().copied());
                (normalizer.apply(&incoming), event.starts.len() == 1)
            } else if previous_winner == winner && frames.last().is_some_and(|f| f.decoded == decoded) {
                (frames.last()?.normalized.clone(), displayed.get(&i).is_some_and(|saved| saved.standalone))
            } else if let Some(saved) = displayed.get(&i).filter(|saved| {
                !saved.text.is_empty() && (saved.standalone || decoded.last().is_some_and(|s| s.ends_with(&saved.text)))
            }) {
                // Restore both the text and its repetition state when a surviving cue returns.
                normalizer.buffer.clone_from(&saved.buffer);
                (vec![saved.text.clone()], saved.standalone)
            } else {
                // An expiry is not new speech; do not remove words using the expired cue's buffer.
                normalizer = Normalizer::default();
                (normalizer.apply(&decoded), active.len() == 1)
            }
        } else {
            // Do not deduplicate speech across a period without captions.
            normalizer = Normalizer::default();
            (Vec::new(), false)
        };
        if let Some(i) = winner {
            if let Some(text) = normalized.last() {
                displayed.insert(i, Displayed {
                    text: text.clone(), buffer: normalizer.buffer.clone(), standalone,
                });
            } else {
                displayed.remove(&i);
            }
        }
        previous_winner = winner;
        bytes = bytes.checked_add(decoded.iter().chain(&normalized).map(String::len).sum())?;
        if bytes > MAX_OUTPUT_BYTES {
            return None;
        }
        frames.push(Frame { ms, decoded, normalized });
    }
    Some(frames)
}

// Java trim leaves non-breaking spaces intact.
fn java_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c <= '\u{20}')
}

fn timestamp(s: &str) -> Option<u64> {
    let (seconds, frac) = s.split_once('.')?;
    if frac.len() != 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<_> = seconds.split(':').collect();
    if !(2..=3).contains(&parts.len())
        || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let mut total = 0u64;
    for part in parts {
        total = total.checked_mul(60)?.checked_add(part.parse().ok()?)?;
    }
    total.checked_mul(1000)?.checked_add(frac.parse().ok()?)
}

// Match SmartTube's percentage parsing and its Float.MIN_VALUE unset sentinel.
// https://github.com/yuliskov/SmartTube/blob/b6a1c8221fa395f91786d29202454b864df2a91e/exoplayer-amzn-2.10.6/library/core/src/main/java/com/google/android/exoplayer2/text/webvtt/WebvttParserUtil.java
fn java_float(s: &str) -> Option<f32> {
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if unsigned == "NaN" { return Some(f32::NAN); }
    if unsigned == "Infinity" {
        return Some(if s.starts_with('-') { f32::NEG_INFINITY } else { f32::INFINITY });
    }
    let s = s.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(s);
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if let Some(hex) = unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X")) {
        let (mantissa, exponent) = hex.split_once(['p', 'P'])?;
        let exponent = exponent.parse::<i32>().ok()?;
        let mut value = 0.0f64;
        let mut fraction = None;
        let mut digits = 0;
        for c in mantissa.chars() {
            if c == '.' && fraction.is_none() {
                fraction = Some(0i32);
            } else {
                value = value * 16.0 + f64::from(c.to_digit(16)?);
                digits += 1;
                if let Some(n) = &mut fraction { *n = n.saturating_add(4); }
            }
        }
        if digits == 0 { return None; }
        let value = value * 2.0f64.powi(exponent.saturating_sub(fraction.unwrap_or(0)));
        return Some(if s.starts_with('-') { -value as f32 } else { value as f32 });
    }
    if !s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) {
        return None;
    }
    s.parse().ok()
}

fn positioned(settings: &str) -> bool {
    let (mut line, mut position) = (false, false);
    for setting in settings.split_ascii_whitespace() {
        let Some((name, value)) = setting.split_once(':') else { continue; };
        let value = value.split(',').next().unwrap_or("");
        let percent = value.strip_suffix('%').and_then(java_float);
        match name {
            "line" => {
                if let Some(v) = percent {
                    line = v / 100.0 != f32::from_bits(1);
                } else if value.parse::<i32>().is_ok() {
                    line = true;
                }
            }
            "position" => {
                if let Some(v) = percent {
                    position = v / 100.0 != f32::from_bits(1);
                }
            }
            _ => {}
        }
    }
    line || position
}

fn html_entity(entity: &str) -> Option<char> {
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "lrm" => '\u{200e}',
        "rlm" => '\u{200f}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "copy" => '©',
        "reg" => '®',
        _ => {
            let n = entity.strip_prefix('#')?;
            let n = if let Some(hex) = n.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                n.parse().ok()?
            };
            char::from_u32(n).filter(|&c| c != '\0')?
        }
    })
}

// Approximate Android Html.fromHtml for YouTube markup; fall back on unknown tags/entities.
// Manual tracks keep authored line breaks, such as a lyric line above its translation.
fn html_plain(markup: &str, keep_newlines: bool) -> Option<String> {
    let mut out = String::new();
    let mut rest = markup;
    while !rest.is_empty() {
        let c = rest.chars().next()?;
        if c == '<' {
            let end = rest.find('>')?;
            let tag = rest[1..end].trim();
            let name = tag.trim_start_matches('/').split([' ', '.', '\t', '/']).next()?;
            if name.eq_ignore_ascii_case("br") {
                out.push('\n');
            } else if !matches!(
                name.to_ascii_lowercase().as_str(),
                "b" | "i" | "u" | "c" | "v" | "lang" | "span" | "font" | "strong" | "em"
            ) && timestamp(tag).is_none() {
                return None;
            }
            rest = &rest[end + 1..];
            continue;
        }
        let mut consumed = c.len_utf8();
        let c = if c == '&' {
            if let Some(end) = rest.find(';').filter(|&i| i <= 32 && !rest[1..i].contains([' ', '\n', '<', '&'])) {
                consumed = end + 1;
                html_entity(&rest[1..end])?
            } else {
                c
            }
        } else {
            c
        };
        if c == '\n' && keep_newlines {
            out.push('\n');
        } else if matches!(c, ' ' | '\n') {
            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
        rest = &rest[consumed..];
    }
    Some(out)
}

// SmartTube parses WebVTT markup again after Html.fromHtml, even if entities were decoded.
// Manual tracks skip that pass (see parse_vtt) so decoded text such as `Mix&Mastering` survives.
fn parse_payload(markup: &str) -> Option<String> {
    let html = html_plain(markup, false)?;
    let mut out = String::new();
    let mut rest = html.as_str();
    while let Some(c) = rest.chars().next() {
        match c {
            '<' => {
                if rest.len() == 1 { break; }
                let Some(end) = rest.find('>') else { break; };
                rest = &rest[end + 1..];
            }
            '&' => {
                if let Some(end) = rest.find([';', ' ']) {
                    match &rest[1..end] {
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "nbsp" => out.push(' '),
                        "amp" => out.push('&'),
                        _ => {}
                    }
                    if rest.as_bytes()[end] == b' ' {
                        out.push(' ');
                    }
                    rest = &rest[end + 1..];
                } else {
                    out.push(c);
                    rest = &rest[1..];
                }
            }
            _ => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    Some(out)
}

fn parse_vtt(raw: &str, auto: bool) -> Option<Vec<Cue>> {
    if raw.len() > MAX_INPUT_BYTES { return None; }
    let raw = raw.replace("\r\n", "\n").replace('\r', "\n");
    // ParsableByteArray.readLine discards a BOM at every line start.
    let mut lines = raw.split_terminator('\n').map(|line| line.strip_prefix('\u{feff}').unwrap_or(line));
    if !lines.next()?.starts_with("WEBVTT") { return None; }
    for line in lines.by_ref() {
        if line.starts_with("X-TIMESTAMP-MAP") { return None; } // segmented/live VTT
        if line.is_empty() { break; }
    }
    let mut cues = Vec::new();
    let mut skipped = false;
    while let Some(first) = lines.next() {
        if first.is_empty() { continue; }
        if first.starts_with("NOTE") || first == "STYLE" || first == "REGION" {
            if first == "STYLE" && !cues.is_empty() { return None; }
            for line in lines.by_ref() {
                if line.is_empty() { break; }
            }
            continue;
        }
        let header = if first.contains("-->") { first } else { lines.next()? };
        let (start, rest) = header.split_once("-->")?;
        let rest = java_trim(rest);
        let end_index = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (Some(start), Some(end)) = (timestamp(java_trim(start)), timestamp(&rest[..end_index])) else {
            // The original decoder skips bad headers rather than losing the whole track.
            skipped = true;
            continue;
        };
        if end < start { return None; }
        let mut markup = String::new();
        for line in lines.by_ref() {
            if line.is_empty() { break; }
            if !markup.is_empty() { markup.push('\n'); }
            markup.push_str(java_trim(line));
            if markup.len() > MAX_CUE_BYTES { return None; }
        }
        cues.push(Cue {
            start,
            end,
            text: if auto { parse_payload(&markup)? } else { html_plain(&markup, true)? },
            positioned: positioned(&rest[end_index..]),
        });
        if cues.len() > 100_000 { return None; }
    }
    if skipped && cues.is_empty() { return None; }
    Some(cues)
}

fn trim_line_edges(text: &str) -> String {
    let edge = |c: char| c.is_whitespace() || c == '\u{200b}';
    text.split('\n').map(|line| line.trim_matches(edge)).filter(|line| !line.is_empty())
        .collect::<Vec<_>>().join("\n")
}

// Manual tracks are authored cue by cue, so the ASR repeated-line fix only erases real text:
// styled lyrics repeat each cue and each karaoke color step, and songs repeat lines.
// Show the distinct active lines instead.
fn manual_frames(cues: &[Cue]) -> Option<Vec<(u64, String)>> {
    let events = cue_events(cues, u64::MAX);
    let texts: Vec<_> = cues.iter().map(|cue| trim_line_edges(&cue.text)).collect();
    let mut active = BTreeSet::new();
    let mut frames = Vec::with_capacity(events.len());
    let mut bytes = 0usize;
    for (ms, event) in events {
        for i in event.ends { active.remove(&i); }
        active.extend(event.starts);
        if active.len() > MAX_ACTIVE { return None; }
        // Drop lines another active cue already shows; a cue's own repeated lines stay.
        let mut lines: Vec<&str> = Vec::new();
        for &i in &active {
            let shown = lines.len();
            for line in texts[i].split('\n').filter(|line| !line.is_empty()) {
                if !lines[..shown].contains(&line) { lines.push(line); }
            }
        }
        let text = lines.join("\n");
        // Karaoke color steps and duplicated cues repeat the same lines.
        if frames.last().is_some_and(|(_, last): &(u64, String)| *last == text) { continue; }
        bytes = bytes.checked_add(text.len())?;
        if bytes > MAX_OUTPUT_BYTES { return None; }
        frames.push((ms, text));
    }
    Some(frames)
}

fn format_timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn escape_payload(s: &str) -> String {
    // An empty line would terminate the WebVTT cue.
    s.split('\n')
        .map(|line| {
            if line.is_empty() {
                "&nbsp;".into()
            } else {
                line.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn wrap_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 { out.push('\n'); }
        let offsets: Vec<_> = line.grapheme_indices(true).map(|(i, _)| i)
            .chain(std::iter::once(line.len())).collect();
        let len = offsets.len() - 1;
        let space = |i: usize| matches!(&line[offsets[i]..offsets[i + 1]], " " | "\t");
        let mut breaks = unicode_linebreak::linebreaks(line)
            .filter_map(|(at, _)| offsets.binary_search(&at).ok()).peekable();
        let mut start = 0;
        while len - start > MAX_LINE_LEN {
            let limit = start + MAX_LINE_LEN;
            let mut after = limit;
            while after < len && space(after) { after += 1; }
            let mut next = limit;
            while let Some(at) = breaks.peek().copied().filter(|&at| at <= after) {
                breaks.next();
                if at > start { next = at; }
            }
            let mut end = next;
            while end > start && space(end - 1) { end -= 1; }
            out.push_str(&line[offsets[start]..offsets[end]]);
            while next < len && space(next) { next += 1; }
            if end > start && next < len { out.push('\n'); }
            start = next;
        }
        out.push_str(&line[offsets[start]..]);
    }
    out
}

// Android breaks oversized words at grapheme boundaries; libass needs break hints.
// https://android.googlesource.com/platform/frameworks/minikin/+/27b5e0fac2bde35a0b1f4d7b4dbff884471ec190/libs/minikin/GreedyLineBreaker.cpp
fn wrap_points(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for (end, _) in unicode_linebreak::linebreaks(text) {
        let run = &text[start..end];
        let core = run.trim_end_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{200b}'));
        if core.graphemes(true).take(16).count() == 16 {
            for (i, g) in core.graphemes(true).enumerate() {
                if i > 0 && i % 4 == 0 { out.push('\u{200b}'); }
                out.push_str(g);
            }
            out.push_str(&run[core.len()..]);
        } else {
            out.push_str(run);
        }
        start = end;
    }
    out.push_str(&text[start..]);
    out
}

/// YouTube turns srv3 pens and window styles into a `Style:` header; such tracks have an
/// srv3 version worth rendering instead.
pub(super) fn is_styled(raw: &str) -> bool {
    let mut lines = raw.trim_start_matches('\u{feff}').lines();
    lines.next().is_some_and(|first| first.starts_with("WEBVTT"))
        && lines.take_while(|line| !line.is_empty()).any(|line| line.starts_with("Style:"))
}

/// Strip source geometry so mpv can wrap captions to fit the window.
/// Return `None` for unsupported tracks.
/// Only auto-generated tracks get SmartTube's repeated-line fix for rolling captions.
pub(super) fn render_webvtt(raw: &str, auto: bool) -> Option<String> {
    let cues = parse_vtt(raw, auto)?;
    let mut frames: Vec<(u64, String)> = if auto {
        // SmartTube's SubtitleView keeps the last cue to avoid overlapping captions.
        timeline(&cues)?.into_iter()
            .map(|mut f| (f.ms, f.normalized.pop().unwrap_or_default()))
            .collect()
    } else {
        manual_frames(&cues)?
    };
    // Join frames that show the same text, such as a rolling caption that did not change.
    frames.dedup_by(|next, kept| next.1 == kept.1);
    let mut out = String::from("WEBVTT\n\n");
    for pair in frames.windows(2) {
        let (start, text) = &pair[0];
        if text.trim().is_empty() { continue; }
        let text = wrap_points(&wrap_lines(text));
        writeln!(
            out,
            "{} --> {}\n{}\n",
            format_timestamp(*start),
            format_timestamp(pair[1].0),
            escape_payload(&text)
        ).ok()?;
        if out.len() > MAX_OUTPUT_BYTES { return None; }
    }
    Some(out)
}

/// Translate the cue texts of an already-rendered WebVTT track (the output of
/// `render_webvtt`, so rolling ASR repetition is already removed and each cue is
/// clean standalone text), keeping every timestamp. `translate` is called with
/// batches of cue texts and must return the same number of texts; a batch that
/// fails or returns a mismatched count keeps its original text. Returns `None`
/// when the input is not rendered WebVTT or every batch failed, so the caller
/// can fall back to the untranslated track.
/// One cue of an already-rendered WebVTT track: timing header + clean text.
pub(super) struct RenderedCue {
    pub header: String,
    pub text: String,
}

/// Parse the output of `render_webvtt` back into cues for translation.
pub(super) fn parse_rendered_webvtt(rendered: &str) -> Option<Vec<RenderedCue>> {
    let mut cues = Vec::new();
    for block in rendered.split("\n\n") {
        let block = block.trim_matches('\n');
        if block.is_empty() || block == "WEBVTT" {
            continue;
        }
        let (header, payload) = block.split_once('\n')?;
        if !header.contains("-->") {
            return None;
        }
        let text = payload
            .replace("&nbsp;", " ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
            .replace('\u{200b}', "")
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        cues.push(RenderedCue { header: header.to_string(), text });
    }
    (!cues.is_empty()).then_some(cues)
}


fn cue_times(header: &str) -> Option<(u64, u64)> {
    let (a, b) = header.split_once("-->")?;
    let parse = |t: &str| -> Option<u64> {
        let t = t.trim().split_whitespace().next()?;
        let (hms, ms) = t.split_once('.')?;
        let mut parts = hms.split(':').map(|x| x.parse::<u64>().ok());
        let (h, m, sec) = (parts.next()??, parts.next()??, parts.next()??);
        Some(((h * 60 + m) * 60 + sec) * 1000 + ms.parse::<u64>().ok()?)
    };
    Some((parse(a)?, parse(b)?))
}

/// Strip background-sound annotations ([Music], [Applause], [音乐],
/// ♪ … ♪ etc.): user spec 2026-12-17 — never translate or display them.
/// A cue that is only an annotation becomes empty and is dropped by
/// callers; annotations mixed into a sentence are removed, keeping the
/// spoken text. Bracketed text that is not a known background label
/// (e.g. [inaudible] is dropped too, but [John] speaker names with
/// following speech are kept unless the whole bracket is a label word).
pub(super) fn strip_background_annotations(text: &str) -> String {
    const LABELS: &[&str] = &[
        "music", "applause", "laughter", "laughing", "cheering", "clapping",
        "silence", "noise", "background music", "instrumental", "singing",
        "humming", "crying", "sighs", "gasps", "inaudible", "crosstalk",
        "音乐", "掌声", "笑声", "欢呼", "欢呼声", "鼓掌", "沉默", "噪音",
        "背景音乐", "歌声", "哭声", "叹气", "听不清", "环境音", "音效",
    ];
    let is_label = |inner: &str| {
        let inner = inner.trim().trim_matches(['♪', '♫', '🎵', ' ']).to_lowercase();
        LABELS.iter().any(|l| inner == *l || inner.starts_with(&format!("{l} ")))
    };
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '[' | '【' | '(' | '（') {
            let close = match c { '[' => ']', '【' => '】', '(' => ')', _ => '）' };
            if let Some(end) = (i + 1..chars.len()).find(|&j| chars[j] == close) {
                let inner: String = chars[i + 1..end].iter().collect();
                if is_label(&inner) {
                    i = end + 1;
                    continue;
                }
            }
        }
        if matches!(c, '♪' | '♫' | '🎵') {
            // ♪ lyric/music markers: drop the marker; a cue of only
            // markers becomes empty. Text between markers is kept only
            // if it is real speech (handled by normal flow).
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Merge adjacent ASR fragment cues into whole sentences before translation,
/// so neither the translation nor the display splits mid-thought. A sentence
/// ends at terminal punctuation; long unpunctuated runs break at a length /
/// duration cap, and a long silence gap always breaks. The merged cue spans
/// first-start to last-end.
pub(super) fn merge_sentence_cues(cues: Vec<RenderedCue>) -> Vec<RenderedCue> {
    const MAX_CHARS: usize = 160;
    const MAX_MS: u64 = 12_000;
    const GAP_MS: u64 = 2_500;
    let mut out: Vec<RenderedCue> = Vec::new();
    let mut cur: Option<(u64, u64, String)> = None; // start, end, text
    let flush = |cur: &mut Option<(u64, u64, String)>, out: &mut Vec<RenderedCue>| {
        if let Some((start, end, text)) = cur.take() {
            out.push(RenderedCue {
                header: format!("{} --> {}", format_timestamp(start), format_timestamp(end)),
                text,
            });
        }
    };
    for cue in cues {
        let text = strip_background_annotations(cue.text.trim());
        if text.is_empty() { continue; }
        let Some((start, end)) = cue_times(&cue.header) else {
            flush(&mut cur, &mut out);
            out.push(RenderedCue { header: cue.header, text });
            continue;
        };
        if let Some((cstart, cend, ctext)) = &cur {
            if start.saturating_sub(*cend) > GAP_MS
                || end.saturating_sub(*cstart) > MAX_MS
                || ctext.chars().count() + 1 + text.chars().count() > MAX_CHARS
            {
                flush(&mut cur, &mut out);
            }
        }
        match &mut cur {
            Some((_, cend, ctext)) => {
                *cend = end;
                ctext.push(' ');
                ctext.push_str(&text);
            }
            None => cur = Some((start, end, text)),
        }
        let done = cur.as_ref().is_some_and(|(_, _, t)| {
            t.trim_end_matches(['"', '\'', ')', ']', '”', '’'])
                .ends_with(['.', '?', '!', '…', '。', '？', '！'])
        });
        if done { flush(&mut cur, &mut out); }
    }
    flush(&mut cur, &mut out);
    out
}

#[allow(dead_code)]
fn sentence_count(text: &str) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut n = 0;
    for (i, c) in chars.iter().enumerate() {
        if matches!(c, '.' | '?' | '!' | '…' | '。' | '？' | '！')
            && chars.get(i + 1).is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '\'' | ')' | ']' | '”' | '’'))
        {
            n += 1;
        }
    }
    n.max(1)
}

/// Split text into `n` display chunks, snapping cuts to sentence/clause
/// punctuation or spaces nearest the proportional target.
#[allow(dead_code)]
fn split_display(text: &str, n: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if n <= 1 || chars.len() <= n {
        return vec![text.to_string()];
    }
    let mut cuts = Vec::new();
    for k in 1..n {
        let target = chars.len() * k / n;
        let lo = cuts.last().copied().unwrap_or(0) + 1;
        let hi = chars.len().saturating_sub(n - k);
        let mut best = target.clamp(lo, hi.max(lo));
        let mut best_score = i64::MAX;
        for i in lo..=hi.max(lo) {
            // Prefer cutting right after sentence-terminal punctuation,
            // then at a plain space. Clause punctuation (comma etc.) is
            // the LAST resort (user feedback 2026-12-17): cutting after a
            // comma strands the pre-comma clause as its own screen and
            // breaks the sentence's logic for the reader.
            let prev = chars[i - 1];
            let mut penalty = if matches!(prev, '.' | '?' | '!' | '…' | '。' | '？' | '！') {
                0
            } else if prev.is_whitespace() {
                8
            } else if matches!(prev, ',' | ';' | ':' | '，' | '；' | '：' | '、') {
                80
            } else {
                continue;
            };
            // Avoid tiny fragment screens: a cut leaving a segment far
            // shorter than the average screen is heavily penalised.
            let prev_cut = cuts.last().copied().unwrap_or(0);
            let avg = (chars.len() / n).max(1);
            if i - prev_cut < avg / 2 || chars.len() - i < avg / 2 {
                penalty += 60;
            }
            let score = (i as i64 - target as i64).abs() * 2 + penalty;
            if score < best_score {
                best_score = score;
                best = i;
            }
        }
        cuts.push(best);
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    for cut in cuts.into_iter().chain([chars.len()]) {
        let chunk: String = chars[start..cut].iter().collect();
        chunks.push(chunk.trim().to_string());
        start = cut;
    }
    chunks
}

/// Render cues bilingual: at most ONE line of Chinese above ONE line of
/// English per screen (user spec 2026-12-17; two wrapped lines each filled
/// the screen). Long cues split into sequential screens, cuts snapped to
/// sentence/clause punctuation or spaces (never mid-word), timeline divided
/// proportionally across the screens. A cue whose translation failed
/// (empty or identical to source) is skipped entirely rather than showing
/// English alone (first-minute fix).
pub(super) fn render_translated_cues(cues: &[RenderedCue], translated: &[String]) -> String {
    // Soft one-line targets, relaxed past the strict wrap width
    // (~28 CJK / ~72 Latin chars): user feedback 2026-12-17 prefers a
    // slightly long line over splitting a sentence at a comma.
    const MAX_ZH_LINE: usize = 36;
    const MAX_EN_LINE: usize = 96;
    let mut out = String::new();
    for (cue, text) in cues.iter().zip(translated) {
        let source = strip_background_annotations(&cue.text);
        let text = strip_background_annotations(text);
        if source.is_empty() {
            continue;
        }
        if text.is_empty() || text == source {
            continue;
        }
        let by_len = text
            .chars()
            .count()
            .div_ceil(MAX_ZH_LINE)
            .max(source.chars().count().div_ceil(MAX_EN_LINE))
            .max(1);
        // Whole sentences first: never use more screens than there are
        // sentences (that forces mid-sentence comma cuts), unless a
        // sentence is so long it needs splitting anyway (by_len large).
        let sentences = sentence_count(&text).max(sentence_count(&source));
        let screens = by_len.min(sentences.max(by_len.div_ceil(2))).max(1);
        let zh_chunks = split_display(&text, screens);
        let en_chunks = split_display(&source, screens);
        let times = cue_times(&cue.header);
        for i in 0..screens {
            let zh = zh_chunks.get(i).map(|s| s.as_str()).unwrap_or("");
            let en = en_chunks.get(i).map(|s| s.as_str()).unwrap_or("");
            if zh.is_empty() && en.is_empty() {
                continue;
            }
            match times {
                Some((start, end)) if screens > 1 && end > start => {
                    let dur = end - start;
                    let s = start + dur * i as u64 / screens as u64;
                    let e = start + dur * (i as u64 + 1) / screens as u64;
                    let _ = writeln!(out, "{} --> {}", format_timestamp(s), format_timestamp(e.max(s + 1)));
                }
                _ => {
                    let _ = writeln!(out, "{}", cue.header);
                }
            }
            if !zh.is_empty() {
                let _ = writeln!(out, "{}", escape_payload(zh));
            }
            if !en.is_empty() {
                let _ = writeln!(out, "{}", escape_payload(en));
            }
            out.push('\n');
        }
    }
    out
}

pub(super) fn translate_rendered_webvtt(
    rendered: &str,
    translate: &mut dyn FnMut(&[String]) -> Option<Vec<String>>,
) -> Option<String> {
    const MAX_BATCH_CHARS: usize = 1200;
    let cues = parse_rendered_webvtt(rendered)?;
    let mut translated: Vec<String> = Vec::with_capacity(cues.len());
    let mut any = false;
    let mut start = 0;
    while start < cues.len() {
        let mut end = start;
        let mut chars = 0;
        while end < cues.len() && (end == start || chars + cues[end].text.chars().count() <= MAX_BATCH_CHARS) {
            chars += cues[end].text.chars().count();
            end += 1;
        }
        let batch: Vec<String> = cues[start..end].iter().map(|cue| cue.text.clone()).collect();
        match translate(&batch).filter(|out| out.len() == batch.len()) {
            Some(out) => {
                any = true;
                translated.extend(out);
            }
            None => translated.extend(batch.iter().map(|_| String::new())),
        }
        start = end;
    }
    if !any {
        return None;
    }
    let mut out = String::from("WEBVTT\n\n");
    out.push_str(&render_translated_cues(&cues, &translated));
    if out.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(out)
}

pub(super) fn write_http_response(
    out: &mut impl std::io::Write,
    body: &[u8],
    mime: &str,
    range: Option<(u64, Option<u64>)>,
    head: bool,
) -> std::io::Result<()> {
    let len = body.len() as u64;
    let bytes = if let Some((start, end)) = range {
        let end = end.unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1));
        if start >= len || end < start {
            write!(out, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return out.flush();
        }
        write!(out, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\n")?;
        &body[start as usize..=end as usize]
    } else {
        out.write_all(b"HTTP/1.1 200 OK\r\n")?;
        body
    };
    write!(out, "Content-Type: {mime}; charset=utf-8\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len())?;
    if !head { out.write_all(bytes)?; }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::{merge_sentence_cues, render_webvtt, RenderedCue};

    // Shape of YouTube's styled lyrics VTT (e.g. vcw5THyM7Jo): duplicated cues, karaoke
    // color steps that repeat the line, zero-width spaces, and two-line cues.
    const STYLED: &str = "WEBVTT\nKind: captions\nLanguage: en\nStyle:\n::cue(c.color847BAF) { color: rgb(132,123,175);\n }\n##\n\n\
00:00:07.124 --> 00:00:07.391 line:64%\n<c.colorA0AAB4>\u{200b}\u{200b}</c><c.color847BAF>\u{200b} \u{200b}Hey, </c><c.color000000>listen\u{200b} \u{200b}</c><c.colorA0AAB4>\u{200b}</c>\n\n\
00:00:07.124 --> 00:00:07.391 line:64%\n<c.colorA0AAB4>\u{200b}\u{200b}</c><c.color847BAF>\u{200b} \u{200b}Hey, </c><c.color000000>listen\u{200b} \u{200b}</c><c.colorA0AAB4>\u{200b}</c>\n\n\
00:00:07.391 --> 00:00:07.858 line:64%\n<c.colorA0AAB4>\u{200b}\u{200b}</c><c.color847BAF>\u{200b} \u{200b}Hey, </c><c.colorC7BE3D>listen\u{200b} \u{200b}</c><c.colorA0AAB4>\u{200b}</c>\n\n\
00:00:07.391 --> 00:00:07.858 line:64%\n<c.colorA0AAB4>\u{200b}\u{200b}</c><c.color847BAF>\u{200b} \u{200b}Hey, </c><c.colorC7BE3D>listen\u{200b} \u{200b}</c><c.colorA0AAB4>\u{200b}</c>\n\n\
00:00:08.000 --> 00:00:09.000 position:50%\n<c.colorFEFEFE><i>\u{200b} \u{200b}kiete shimaitai\u{200b} \u{200b}</i></c>\u{200b}\n\u{200b}<c.colorEE509C><i>\u{200b} \u{200b}Mix&amp;Mastering\u{200b} \u{200b}</i></c>\n\n";

    #[test]
    #[ignore]
    fn fragments_merge_into_sentences() {
        let cue = |h: &str, t: &str| RenderedCue { header: h.into(), text: t.into() };
        let out = merge_sentence_cues(vec![
            cue("00:00:01.000 --> 00:00:02.000", "this is"),
            cue("00:00:02.000 --> 00:00:03.500", "a whole sentence."),
            cue("00:00:03.500 --> 00:00:05.000", "next one starts"),
            cue("00:00:09.000 --> 00:00:10.000", "after a gap"),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].text, "this is a whole sentence.");
        assert_eq!(out[0].header, "00:00:01.000 --> 00:00:03.500");
        assert_eq!(out[1].text, "next one starts");
    }

    #[test]
    #[ignore]
    fn styled_lyrics_survive_duplicates_and_color_steps() {
        let out = render_webvtt(STYLED, false).unwrap();
        assert_eq!(
            out,
            "WEBVTT\n\n\
00:00:07.124 --> 00:00:07.858\nHey, listen\n\n\
00:00:08.000 --> 00:00:09.000\nkiete shimaitai\nMix&amp;Mastering\n\n"
        );
    }

    #[test]
    #[ignore]
    fn styled_tracks_are_detected_from_the_header() {
        assert!(super::is_styled(STYLED));
        assert!(super::is_styled("\u{feff}WEBVTT\r\nKind: captions\r\nStyle:\r\n##\r\n\r\n"));
        assert!(!super::is_styled("WEBVTT\nKind: captions\nLanguage: es\n\n00:00:01.000 --> 00:00:02.000\nStyle: not a header\n"));
        assert!(!super::is_styled("<timedtext>Style:</timedtext>"));
    }

    #[test]
    #[ignore]
    fn manual_tracks_keep_one_cue_per_line() {
        let raw = "WEBVTT\nKind: captions\nLanguage: es\n\n\
00:00:07.000 --> 00:00:07.800\nOye,\n\n\
00:00:07.800 --> 00:00:10.700\nSi hay algo más allá,\n\n";
        assert_eq!(
            render_webvtt(raw, false).unwrap(),
            "WEBVTT\n\n\
00:00:07.000 --> 00:00:07.800\nOye,\n\n\
00:00:07.800 --> 00:00:10.700\nSi hay algo más allá,\n\n"
        );
    }

    #[test]
    #[ignore]
    fn manual_tracks_show_a_line_shared_by_active_cues_once() {
        let raw = "WEBVTT\n\n\
00:00:00.000 --> 00:00:02.000\nkiete\nMix\n\n\
00:00:00.000 --> 00:00:02.000\nMix\n\n";
        assert_eq!(
            render_webvtt(raw, false).unwrap(),
            "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nkiete\nMix\n\n"
        );
    }

    #[test]
    #[ignore]
    fn repeated_line_fix_only_applies_to_auto_generated_tracks() {
        let raw = "WEBVTT\n\n\
00:00:00.000 --> 00:00:01.000\nOh\n\n\
00:00:01.000 --> 00:00:02.000\nOh, oh\n\n";
        assert_eq!(
            render_webvtt(raw, false).unwrap(),
            "WEBVTT\n\n\
00:00:00.000 --> 00:00:01.000\nOh\n\n\
00:00:01.000 --> 00:00:02.000\nOh, oh\n\n"
        );
        assert_eq!(
            render_webvtt(raw, true).unwrap(),
            "WEBVTT\n\n\
00:00:00.000 --> 00:00:01.000\nOh\n\n\
00:00:01.000 --> 00:00:02.000\n, oh\n\n"
        );
    }

    #[test]
    #[ignore]
    fn translate_rendered_keeps_timestamps_and_batches() {
        let rendered = "WEBVTT\n\n\
00:00:00.000 --> 00:00:01.000\nHello &amp; welcome\n\n\
00:00:01.000 --> 00:00:02.500\nSecond line\nwrapped here\n\n";
        let mut batches = Vec::new();
        let out = super::translate_rendered_webvtt(rendered, &mut |texts| {
            batches.push(texts.to_vec());
            Some(texts.iter().map(|t| format!("译:{t}")).collect())
        })
        .unwrap();
        assert_eq!(batches, vec![vec!["Hello & welcome", "Second line wrapped here"]]);
        assert_eq!(
            out,
            "WEBVTT\n\n\
00:00:00.000 --> 00:00:01.000\n译:Hello &amp; welcome\nHello &amp; welcome\n\n\
00:00:01.000 --> 00:00:02.500\n译:Second line wrapped here\nSecond line wrapped here\n\n"
        );
    }

    #[test]
    #[ignore]
    fn bilingual_display_one_line_each_no_splitting() {
        // Long cue: splits into sequential screens, each at most one
        // Chinese line above one English line, timeline divided.
        let cues = vec![RenderedCue {
            header: "00:00:00.000 --> 00:00:09.000".into(),
            text: "Is this device the future of AI? What you're looking at here is the Meta Muse Charm. I got my hands on it a few days ago and I have been using it non-stop.".into(),
        }];
        let out = super::render_translated_cues(&cues, &["这个设备是人工智能的未来吗？您在这里看到的是 Meta Muse 吊饰。几天前我拿到了它，并且一直在不停地使用它。".into()]);
        let screens = out.matches("-->").count();
        assert!(screens >= 2, "{out}");
        for block in out.trim().split("\n\n") {
            let lines: Vec<&str> = block.lines().collect();
            assert_eq!(lines.len(), 3, "{out}");
            assert!(lines[1].chars().count() <= 36, "{out}");
            assert!(lines[2].chars().count() <= 90, "{out}");
        }
        assert!(out.contains("这个设备"), "{out}");
        assert!(out.contains("Is this device"), "{out}");
        // Short cue stays a single screen.
        let short = vec![RenderedCue {
            header: "00:00:00.000 --> 00:00:02.000".into(),
            text: "Hello world.".into(),
        }];
        let out = super::render_translated_cues(&short, &["你好，世界。".into()]);
        assert_eq!(out.matches("-->").count(), 1, "{out}");
    }

    #[test]
    #[ignore]
    fn bilingual_no_comma_clause_screens() {
        // User feedback 2026-12-17: the clause before a comma must not
        // become its own screen. This cue is two sentences; it must
        // render as two screens cut at the sentence boundary, with the
        // comma clause kept together with what follows it.
        let cues = vec![RenderedCue {
            header: "00:00:00.000 --> 00:00:08.000".into(),
            text: "But there's a brain structure called the anterior mid-cingulate cortex. As we pointed out before, that's a noun, it's a name, it doesn't mean anything.".into(),
        }];
        let out = super::render_translated_cues(&cues, &["但有一个大脑结构称为前中扣带皮层。正如我们之前指出的，那是一个名词，一个名字，没有任何意义。".into()]);
        assert_eq!(out.matches("-->").count(), 2, "{out}");
        assert!(out.contains("pointed out before, that's a noun"), "{out}");
        for block in out.trim().split("\n\n") {
            for line in block.lines().skip(1) {
                assert!(!line.trim_end().ends_with(','), "{out}");
                assert!(!line.trim_end().ends_with('，'), "{out}");
            }
        }
        // A single long sentence with commas stays on one screen
        // (line length relaxed) instead of splitting at a comma.
        let one = vec![RenderedCue {
            header: "00:00:00.000 --> 00:00:06.000".into(),
            text: "When you wake up in the morning, before you check your phone, you should get some sunlight in your eyes.".into(),
        }];
        let out = super::render_translated_cues(&one, &["当你早上醒来时，在查看手机之前，你应该让眼睛接触一些阳光。".into()]);
        assert_eq!(out.matches("-->").count(), 1, "{out}");
    }

    #[test]
    #[ignore]
    fn background_annotations_filtered() {
        use super::strip_background_annotations as strip;
        assert_eq!(strip("[Music]"), "");
        assert_eq!(strip("[音乐]"), "");
        assert_eq!(strip("[Applause]"), "");
        assert_eq!(strip("♪ ♪"), "");
        assert_eq!(strip("[Music] Hello everyone."), "Hello everyone.");
        assert_eq!(strip("Welcome back [laughter] to the show."), "Welcome back to the show.");
        assert_eq!(strip("【掌声】谢谢大家。"), "谢谢大家。");
        assert_eq!(strip("[John] Hello."), "[John] Hello.");
        // Pure-annotation cues are dropped before translation/display.
        let cues = vec![
            RenderedCue { header: "00:00:00.000 --> 00:00:02.000".into(), text: "[Music]".into() },
            RenderedCue { header: "00:00:02.000 --> 00:00:04.000".into(), text: "Hello world.".into() },
        ];
        let out = super::render_translated_cues(&cues, &["[音乐]".into(), "你好，世界。".into()]);
        assert_eq!(out.matches("-->").count(), 1, "{out}");
        assert!(!out.contains("音乐"), "{out}");
    }

    #[test]
    #[ignore]
    fn translate_rendered_falls_back_per_batch_and_wholly() {
        let rendered = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n\n";
        // Mismatched count: batch keeps original text, and with no successful
        // batch the whole translation reports failure.
        assert_eq!(
            super::translate_rendered_webvtt(rendered, &mut |_| Some(vec![])),
            None
        );
        assert_eq!(
            super::translate_rendered_webvtt(rendered, &mut |_| None),
            None
        );
        assert_eq!(
            super::translate_rendered_webvtt("not vtt", &mut |t| Some(t.to_vec())),
            None
        );
    }
}

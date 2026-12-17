//! Local streaming proxy for googlevideo URLs.
//!
//! YouTube refuses open-ended range requests on stream URLs (HTTP 403) and
//! throttles large single requests. mpv asks for whole files, so it talks to
//! this proxy instead, which serves mpv's (possibly open-ended) ranges by
//! fetching bounded chunks from YouTube, like yt-dlp's chunked downloader.
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, OnceLock};

const FIRST_CHUNK: u64 = 1 << 20; // small first chunk: fast start and seeks
const CHUNK: u64 = 8 << 20;
/// How long a freshly handed-out stream URL may answer 403 before it counts as refused.
const FRESH_URL_WAIT: std::time::Duration = std::time::Duration::from_secs(6);

// Key by the complete signed URL. Keep only immutable VOD playlists here.
type PlaylistCache = VecDeque<(String, Arc<str>)>;
static PLAYLISTS: Mutex<PlaylistCache> = Mutex::new(VecDeque::new());

pub(crate) fn remember_vod_playlist(url: &str, text: Arc<str>) {
    const MAX_BYTES: usize = 8 << 20;
    if text.len() > MAX_BYTES / 2 || !text.starts_with("#EXTM3U") {
        return;
    }
    let mut cache = PLAYLISTS.lock();
    if cache.iter().any(|(key, _)| key == url) {
        return;
    }
    let mut bytes = text.len() + cache.iter().map(|(_, p)| p.len()).sum::<usize>();
    while cache.len() >= 16 || bytes > MAX_BYTES {
        let Some((_, old)) = cache.pop_front() else { break };
        bytes -= old.len();
    }
    cache.push_back((url.to_owned(), text));
}

const MAX_ENTRIES: usize = 60_000;
// Every segment of the video and audio playlists of the playing video must fit:
// 2 × 20 000 segments of 5.33 s is about 29 h. Fewer evicted a 14 h video's first
// playlist while its second was being rewritten, so mpv skipped those segments.
const KEEP_MEDIA_ENTRIES: usize = 40_000;
const MAX_HLS_ENTRIES: usize = 1_024;

struct Entry {
    url: String,
    len: Option<u64>,
    mime: String,
    added: std::time::Instant,
    last_used: u64,
}

#[derive(Default)]
struct StreamTable {
    streams: HashMap<u64, Entry>,
    /// Deduplication index: mime -> (url -> id), kept in sync with `streams`.
    by_key: HashMap<String, HashMap<String, u64>>,
    next: u64,
    use_seq: u64,
}

impl StreamTable {
    fn touch(&mut self) -> u64 {
        self.use_seq = self.use_seq.wrapping_add(1);
        self.use_seq
    }

    fn register(&mut self, url: &str, len: Option<u64>, mime: &str) -> u64 {
        let used = self.touch();
        if let Some(id) = self
            .by_key
            .get(mime)
            .and_then(|urls| urls.get(url).copied())
        {
            if let Some(entry) = self.streams.get_mut(&id) {
                entry.last_used = used;
                if entry.len.is_none() {
                    entry.len = len;
                }
                return id;
            }
        }
        self.next += 1;
        let id = self.next;
        if self.streams.len() >= MAX_ENTRIES {
            self.evict();
        }
        self.streams.insert(
            id,
            Entry {
                url: url.to_string(),
                len,
                mime: mime.to_string(),
                added: std::time::Instant::now(),
                last_used: used,
            },
        );
        self.by_key
            .entry(mime.to_string())
            .or_default()
            .insert(url.to_string(), id);
        id
    }

    fn get_url(&mut self, id: u64) -> Option<String> {
        let used = self.touch();
        let entry = self.streams.get_mut(&id)?;
        entry.last_used = used;
        Some(entry.url.clone())
    }

    fn get_stream(&mut self, id: u64) -> Option<(String, Option<u64>, String, std::time::Instant)> {
        let used = self.touch();
        let entry = self.streams.get_mut(&id)?;
        entry.last_used = used;
        Some((
            entry.url.clone(),
            entry.len,
            entry.mime.clone(),
            entry.added,
        ))
    }

    fn set_len(&mut self, id: u64, len: u64) {
        if let Some(entry) = self.streams.get_mut(&id) {
            entry.len = Some(len);
        }
    }

    fn evict(&mut self) {
        // Evict least-recently-used non-HLS entries first so active/recent HLS
        // playlists are never displaced by live segment churn.
        let mut media: Vec<(u64, u64)> = self
            .streams
            .iter()
            .filter(|(_, e)| e.mime != HLS)
            .map(|(&id, e)| (e.last_used, id))
            .collect();
        if media.len() > KEEP_MEDIA_ENTRIES {
            let remove_count = media.len() - KEEP_MEDIA_ENTRIES;
            media.select_nth_unstable_by_key(remove_count, |&(used, _)| used);
            for &(_, id) in &media[..remove_count] {
                self.remove(id);
            }
        }
        let mut hls: Vec<(u64, u64)> = self
            .streams
            .iter()
            .filter(|(_, e)| e.mime == HLS)
            .map(|(&id, e)| (e.last_used, id))
            .collect();
        if hls.len() > MAX_HLS_ENTRIES {
            let remove_count = hls.len() - MAX_HLS_ENTRIES;
            hls.select_nth_unstable_by_key(remove_count, |&(used, _)| used);
            for &(_, id) in &hls[..remove_count] {
                self.remove(id);
            }
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some(entry) = self.streams.remove(&id) {
            if let Some(urls) = self.by_key.get_mut(&entry.mime) {
                if urls.get(&entry.url).copied() == Some(id) {
                    urls.remove(&entry.url);
                }
                if urls.is_empty() {
                    self.by_key.remove(&entry.mime);
                }
            }
        }
    }
}

struct Proxy {
    port: u16,
    /// Any local process can reach a loopback port, so every URL carries this
    /// secret first and requests without it are refused.
    token: String,
    table: Mutex<StreamTable>,
}

fn proxy() -> Option<&'static Proxy> {
    static P: OnceLock<Option<Proxy>> = OnceLock::new();
    P.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        std::thread::Builder::new()
            .name("stream-proxy".into())
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    std::thread::spawn(move || {
                        let _ = serve(conn);
                    });
                }
            })
            .ok()?;
        let token = {
            use rand::Rng;
            let mut rng = rand::rng();
            (0..24).map(|_| format!("{:02x}", rng.random::<u8>())).collect()
        };
        Some(Proxy { port, token, table: Mutex::new(StreamTable::default()) })
    })
    .as_ref()
}

impl Proxy {
    /// Where every local URL starts: the port and the secret.
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, self.token)
    }
}

/// The request path after the secret, or None when the secret is missing or wrong.
fn strip_token<'a>(path: &'a str, token: &str) -> Option<&'a str> {
    let rest = path.strip_prefix('/')?;
    let given = rest.get(..token.len())?;
    let same = given.bytes().zip(token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    let rest = &rest[token.len()..];
    (same && rest.starts_with('/')).then_some(rest)
}

/// Marks entries served as HLS playlists / plain pass-through instead of ranged media.
const HLS: &str = "#hls";
const PASS: &str = "#pass";

fn register(p: &Proxy, url: &str, len: Option<u64>, mime: &str) -> u64 {
    p.table.lock().register(url, len, mime)
}

/// Returns a local URL that serves `url` to mpv. Non-googlevideo URLs pass through.
pub fn local_url(url: &str, len: Option<u64>, mime: &str) -> String {
    if !url.contains("googlevideo.com") {
        return url.to_string();
    }
    let Some(p) = proxy() else { return url.to_string() };
    let id = register(p, url, len, mime);
    format!("{}/s/{id}", p.base())
}

/// Serves an HLS master playlist to mpv through the proxy. Every playlist and
/// segment is fetched by the app (so it uses the app's network settings, e.g.
/// IPv4 only, which the stream URLs are bound to), and variants taller than
/// `max_height` (0 = no limit) are left out so mpv plays the chosen quality.
pub fn local_hls(url: &str, max_height: u32, audio: Option<&str>) -> String {
    playback_hls(url, max_height, audio, false)
}

pub(super) fn playback_hls(url: &str, max_height: u32, audio: Option<&str>, prefer_avc: bool) -> String {
    let Some(p) = proxy() else { return url.to_string() };
    let id = register(p, url, None, HLS);
    let mut url = format!("{}/h/{id}.m3u8?max={max_height}", p.base());
    if let Some(audio) = audio {
        url.push_str("&audio=");
        url.push_str(&crate::api::http::urlencode(audio));
    }
    if prefer_avc {
        url.push_str("&avc=1");
    }
    url
}

/// Serves a single HTTP(S) resource (such as a caption track) through the
/// authenticated local proxy so mpv uses the app's configured SOCKS/HTTP proxy.
pub fn local_pass(url: &str) -> String {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return url.to_string();
    }
    let Some(p) = proxy() else { return url.to_string() };
    let id = register(p, url, None, PASS);
    format!("{}/p/{id}", p.base())
}

const CAPTION: &str = "text/vtt";
// Auto-generated tracks also get the repeated-line fix for rolling captions.
const CAPTION_ASR: &str = "text/vtt; asr";

/// Serves normalized VOD captions, falling back to the original track. `subrandr` says whether
/// mpv can render YouTube's styled srv3 captions itself (`subrandr-version` is set).
pub(crate) fn local_caption(track: &crate::api::types::CaptionTrack, subrandr: bool) -> String {
    let url = &track.url;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return url.to_string();
    }
    let Some(p) = proxy() else { return url.to_string() };
    let id = register(p, url, None, if track.auto { CAPTION_ASR } else { CAPTION });
    match track.srv3_url.as_deref().filter(|_| subrandr && !track.auto) {
        Some(srv3) => format!("{}/c/{id}.vtt?srv3={}", p.base(), register(p, srv3, None, PASS)),
        None => format!("{}/c/{id}.vtt", p.base()),
    }
}

/// Pre-translate a synthesized bilingual track in the background (video
/// open / hover prefetch) so mpv's later request hits the cache and
/// subtitles appear with playback instead of seconds after. Pulling our
/// own local caption URL runs the exact same translation+cache path.
pub(crate) fn prefetch_caption(track: &crate::api::types::CaptionTrack) {
    if strip_tlang(&track.url).is_none() {
        return;
    }
    ensure_caption_producer(&track.url);
}

/// Render a caption track for mpv. Styled tracks are served as their srv3 version when mpv
/// renders it through subrandr (it sniffs the content, so the `.vtt` URL does not matter).
/// Everything else is normalized WebVTT. The flag is false when a wanted srv3 version could not
/// be fetched, so the plain fallback is not cached in its place.
fn render_caption(raw: &str, auto: bool, srv3_url: Option<&str>) -> Option<(String, &'static str, bool)> {
    let Some(url) = srv3_url.filter(|_| super::captions::is_styled(raw)) else {
        return Some((super::captions::render_webvtt(raw, auto)?, "text/vtt", true));
    };
    match crate::api::http::get_text(url).ok().filter(|srv3| srv3.contains("<timedtext")) {
        Some(srv3) => Some((srv3, "application/xml", true)),
        None => Some((super::captions::render_webvtt(raw, auto)?, "text/vtt", false)),
    }
}

/// Split a timedtext URL's `tlang=<language>` parameter off, returning the
/// source-track URL and the requested translation language. `None` when the
/// URL carries no tlang (a real track, not a synthesized translated one).
fn strip_tlang(url: &str) -> Option<(String, String)> {
    let (base, query) = url.split_once('?')?;
    let mut tlang = None;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|part| match part.strip_prefix("tlang=") {
            Some(value) => {
                tlang = Some(value.to_string());
                false
            }
            None => true,
        })
        .collect();
    let tlang = tlang.filter(|value| !value.is_empty())?;
    Some((format!("{base}?{}", kept.join("&")), tlang))
}

/// Google Translate's free endpoint wants its own codes for Chinese scripts.
fn google_tl(tlang: &str) -> &str {
    match tlang {
        "zh-Hans" => "zh-CN",
        "zh-Hant" => "zh-TW",
        other => other,
    }
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Parse a translate_a/single response: `[[["translated","source",...],...],...]`
/// where the translated text may be split across segments.
fn parse_gtx_response(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let segments = value.get(0)?.as_array()?;
    let mut out = String::new();
    for segment in segments {
        if let Some(text) = segment.get(0).and_then(|t| t.as_str()) {
            out.push_str(text);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Translate a batch of cue texts in one request, joined by a separator line
/// the endpoint preserves verbatim. `None` on any failure or count mismatch.
fn translate_texts(texts: &[String], tl: &str) -> Option<Vec<String>> {
    const SEPARATOR: &str = "\n@@@\n";
    let joined = texts.join(SEPARATOR);
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
        percent_encode(tl),
        percent_encode(&joined)
    );
    let body = match crate::api::http::get_text(&url) {
        Ok(body) => body,
        Err(err) => {
            crate::api::http::diag_log(&format!("caption gtx fetch failed cues={}: {err:#}", texts.len()));
            return None;
        }
    };
    let Some(translated) = parse_gtx_response(&body) else {
        crate::api::http::diag_log(&format!("caption gtx unparseable cues={} body_len={}", texts.len(), body.len()));
        return None;
    };
    let parts: Vec<String> = translated
        .split("@@@")
        .map(|part| part.trim().to_string())
        .collect();
    if parts.len() != texts.len() {
        crate::api::http::diag_log(&format!(
            "caption gtx count mismatch cues={} parts={}",
            texts.len(),
            parts.len()
        ));
        return None;
    }
    Some(parts)
}

/// gtx with recursive split-on-failure: a batch that fails (rate limit,
/// separator count mismatch, flaky exit) is halved and retried down to
/// single cues, so one bad batch never blanks the whole track.
fn translate_texts_split(texts: &[String], tl: &str) -> Option<Vec<String>> {
    if let Some(out) = translate_texts(texts, tl) {
        return Some(out);
    }
    if texts.len() <= 1 {
        return None;
    }
    let mid = texts.len() / 2;
    let mut out = translate_texts_split(&texts[..mid], tl)?;
    out.extend(translate_texts_split(&texts[mid..], tl)?);
    Some(out)
}

/// Translate texts using LLM via Magpie gateway (OpenAI compatible).
/// Kept for a future fast model; too slow (12-22s+) for the caption path.
#[allow(dead_code)]
fn translate_texts_llm(texts: &[String], tl: &str) -> Option<Vec<String>> {
    let settings = crate::store::settings_snapshot();
    
    // Check if LLM translation is enabled
    if settings.translate_api_url.is_empty() || settings.translate_api_key.is_empty() {
        return None;
    }
    
    let model = if settings.translate_model.is_empty() {
        "zhipu/glm-4.5-flash"
    } else {
        settings.translate_model.as_str()
    };
    const SEPARATOR: &str = "\n@@@\n";
    let joined = texts.join(SEPARATOR);
    
    // Build the request body for OpenAI-compatible API
    let request_body = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": "You are a professional translator. Translate the following text captions to the target language. Preserve the original formatting and timing cues. Return only the translated text, separated by exact newlines."
            },
            {
                "role": "user", 
                "content": format!("Translate these text captions to {}: {}", tl, joined)
            }
        ],
        "max_tokens": 8000,
        "temperature": 0.3
    });
    
    // Reuse the app's proxied HTTP agent; no extra dependency.
    let base = settings.translate_api_url.trim_end_matches('/');
    let url = if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    };
    let auth = format!("Bearer {}", settings.translate_api_key);
    let json = crate::api::http::post_json(&url, &request_body, &[("Authorization", &auth)]).ok()?;
    let content = json["choices"][0]["message"]["content"].as_str()?;
    let parts: Vec<String> = content
        .trim()
        .split("@@@")
        .map(|part| part.trim().to_string())
        .collect();
    (parts.len() == texts.len()).then_some(parts)
}

/// Translate one batch via Google gtx with retries. On total failure return
/// empty strings (cues are skipped) — never fall back to source English,
/// which occupied the first minute of playback. LLM is not a fallback: too slow.
fn translate_batch(texts: &[String], tl: &str) -> Vec<String> {
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400 * attempt));
        }
        if let Some(out) = translate_texts_split(texts, tl).filter(|out| out.len() == texts.len()) {
            return out;
        }
    }
    crate::api::http::diag_log(&format!("caption batch translation failed after retries cues={}", texts.len()));
    vec![String::new(); texts.len()]
}

/// Split cue indices into translation batches of bounded total characters.
/// The first batch is kept small so the opening segment can be served (and
/// shown) while the rest is still translating.
fn caption_batches(cues: &[super::captions::RenderedCue]) -> Vec<(usize, usize)> {
    const FIRST_BATCH_CHARS: usize = 1; // first sentence only: fastest first paint
    const SECOND_BATCH_CHARS: usize = 240;
    const BATCH_CHARS: usize = 1600;
    let mut batches = Vec::new();
    let mut start = 0;
    while start < cues.len() {
        let limit = match batches.len() { 0 => FIRST_BATCH_CHARS, 1 => SECOND_BATCH_CHARS, _ => BATCH_CHARS };
        let mut end = start;
        let mut chars = 0;
        while end < cues.len() && (end == start || chars + cues[end].text.chars().count() <= limit) {
            chars += cues[end].text.chars().count();
            end += 1;
        }
        batches.push((start, end));
        start = end;
    }
    batches
}

/// Fallback for a synthesized tlang track YouTube refuses to serve (the
/// translated timedtext endpoint is widely 429-limited): fetch the source
/// track instead, render it (rolling-caption fix included), and translate the
/// clean cues in-app, single translated language. Batches
/// translate in parallel and are written to the client in cue order as they
/// land, chunked, so the opening segment reaches mpv without waiting for the
/// whole track. The assembled body is cached for probes/reopens.
/// Returns false when the fallback could not produce captions at all.
struct CaptionProgress {
    segments: Vec<String>,
    done: bool,
    ok: bool,
}
type SharedProgress = Arc<(Mutex<CaptionProgress>, parking_lot::Condvar)>;

fn caption_progress_map() -> &'static Mutex<HashMap<String, SharedProgress>> {
    static MAP: OnceLock<Mutex<HashMap<String, SharedProgress>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Start (or join) the background translation for a tlang track, keyed by
/// the track URL itself. The old cache key was the per-registration proxy
/// id, so a prefetch registered under one id could never serve mpv's
/// request under another; and the old global lock made mpv wait for the
/// whole track (~10s) even though the first segment was ready in ~1s.
/// Segments are now published as they land and every consumer streams
/// them in order.
fn ensure_caption_producer(url: &str) -> SharedProgress {
    {
        let map = caption_progress_map().lock();
        if let Some(shared) = map.get(url) {
            return shared.clone();
        }
    }
    let shared: SharedProgress = Arc::new((
        Mutex::new(CaptionProgress { segments: Vec::new(), done: false, ok: false }),
        parking_lot::Condvar::new(),
    ));
    {
        let mut map = caption_progress_map().lock();
        if let Some(existing) = map.get(url) {
            return existing.clone();
        }
        map.insert(url.to_string(), shared.clone());
    }
    crate::api::http::diag_log("caption producer start");
    let url_owned = url.to_string();
    let shared2 = shared.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let ok = produce_translated_caption(&url_owned, &shared2);
        {
            let mut prog = shared2.0.lock();
            prog.done = true;
            prog.ok = ok;
        }
        shared2.1.notify_all();
        caption_progress_map().lock().remove(&url_owned);
        crate::api::http::diag_log(&format!(
            "caption producer done ok={ok} ms={}",
            started.elapsed().as_millis()
        ));
    });
    shared
}

fn publish_segment(shared: &SharedProgress, segment: String) {
    shared.0.lock().segments.push(segment);
    shared.1.notify_all();
}

/// Fetch a timedtext track and render it, retrying transient failures.
/// This network drops connections mid-response (`io: unexpected end of
/// file`) often enough that a single attempt regularly left a whole video
/// without captions. Failures are logged by kind/status only: the signed
/// track URL must never reach the log.
fn fetch_rendered_caption(url: &str, label: &str) -> Option<String> {
    let mut rotated = false;
    for attempt in 1..=4u32 {
        match crate::api::http::get_bytes(url, &[]) {
            Ok(raw) => {
                let rendered = std::str::from_utf8(&raw).ok()
                    .and_then(|text| super::captions::render_webvtt(text, true))
                    .filter(|text| text.contains("-->"));
                if rendered.is_some() {
                    return rendered;
                }
                crate::api::http::diag_log(&format!(
                    "caption {label} attempt {attempt}/4 unusable body bytes={}",
                    raw.len()
                ));
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let kind = if let Some(rest) = msg.strip_prefix("HTTP ") {
                    format!("http-{}", rest.split_whitespace().next().unwrap_or("?"))
                } else if msg.contains("unexpected end of file") {
                    "io-eof".to_string()
                } else if msg.contains("timed out") || msg.contains("timeout") {
                    "timeout".to_string()
                } else if msg.contains("dns") || msg.contains("resolve") {
                    "dns".to_string()
                } else if msg.contains("connect") {
                    "connect".to_string()
                } else {
                    "fetch-error".to_string()
                };
                crate::api::http::diag_log(&format!(
                    "caption {label} attempt {attempt}/4 failed kind={kind}"
                ));
                // A definitive HTTP refusal (429/403) will not heal in
                // a second on the same exit: timedtext rate-limits the
                // flagged address itself. Rotate the Clash exit node
                // once and retry through the fresh address; other HTTP
                // refusals give up as before.
                if kind == "http-429" || kind == "http-403" {
                    if !rotated && crate::api::clash::rotate_exit("caption-429") {
                        rotated = true;
                        continue;
                    }
                    return None;
                }
                if kind.starts_with("http-") {
                    return None;
                }
            }
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(800 * u64::from(attempt)));
        }
    }
    None
}

fn produce_translated_caption(url: &str, shared: &SharedProgress) -> bool {
    let started = std::time::Instant::now();
    let Some((source_url, tlang)) = strip_tlang(url) else { return false };
    let source_lang = source_url
        .split(['?', '&'])
        .find_map(|p| p.strip_prefix("lang="))
        .unwrap_or("?");
    crate::api::http::diag_log(&format!(
        "caption fallback start tlang={tlang} source_lang={source_lang}"
    ));
    let Some(rendered) = fetch_rendered_caption(&source_url, "source") else {
        crate::api::http::diag_log("caption fallback: source track fetch/render failed");
        // Degraded fallback: if this exit serves YouTube's own translated
        // track, Chinese-only beats no captions at all. Not cached, so
        // the next open retries the bilingual path.
        if let Some(direct) = fetch_rendered_caption(url, "tlang-direct") {
            crate::api::http::diag_log("caption tlang-direct fallback published");
            publish_segment(shared, "WEBVTT\n\n".to_string());
            publish_segment(
                shared,
                direct.strip_prefix("WEBVTT\n\n").unwrap_or(&direct).to_string(),
            );
            return true;
        }
        return false;
    };
    let Some(cues) = super::captions::parse_rendered_webvtt(&rendered)
        .map(super::captions::merge_sentence_cues) else {
        crate::api::http::diag_log("caption fallback: cue parse failed");
        return false;
    };
    crate::api::http::diag_log(&format!("caption fallback cues={} source_ms={}", cues.len(), started.elapsed().as_millis()));
    let tl = google_tl(&tlang).to_string();
    let batches = caption_batches(&cues);
    let mut full = String::from("WEBVTT\n\n");
    publish_segment(shared, full.clone());
    let mut complete = true;
    if let Some(&(start, end)) = batches.first() {
        let texts: Vec<String> = cues[start..end].iter().map(|c| c.text.clone()).collect();
        let translated = translate_batch(&texts, &tl);
        complete &= translated.iter().all(|t| !t.trim().is_empty());
        let segment = super::captions::render_translated_cues(&cues[start..end], &translated);
        full.push_str(&segment);
        publish_segment(shared, segment);
        crate::api::http::diag_log(&format!("caption first segment cues={} first_ms={}", end - start, started.elapsed().as_millis()));
    }
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<String>)>();
    let next = std::sync::atomic::AtomicUsize::new(1);
    let workers = batches.len().saturating_sub(1).min(2);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            let batches = &batches;
            let cues = &cues;
            let tl = &tl;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&(start, end)) = batches.get(i) else { break };
                let texts: Vec<String> = cues[start..end].iter().map(|c| c.text.clone()).collect();
                if tx.send((i, translate_batch(&texts, tl))).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        let mut pending: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
        let mut emit = 1;
        while emit < batches.len() {
            if let Some(translated) = pending.remove(&emit) {
                let (start, end) = batches[emit];
                complete &= translated.iter().all(|t| !t.trim().is_empty());
                let segment = super::captions::render_translated_cues(&cues[start..end], &translated);
                full.push_str(&segment);
                publish_segment(shared, segment);
                emit += 1;
            } else {
                match rx.recv() {
                    Ok((i, translated)) => { pending.insert(i, translated); }
                    Err(_) => break,
                }
            }
        }
    });
    if complete {
        cache_caption(url, (full.into_bytes().into(), "text/vtt"));
    } else {
        crate::api::http::diag_log("caption incomplete translation not cached");
    }
    true
}

fn stream_translated_caption(
    conn: &mut TcpStream,
    _key: &str,
    url: &str,
    _auto: bool,
) -> std::io::Result<bool> {
    let consumer_started = std::time::Instant::now();
    if let Some((body, mime)) = cached_caption(url) {
        crate::api::http::diag_log("caption cache hit");
        super::captions::write_http_response(conn, &body, mime, None, false)?;
        return Ok(true);
    }
    let shared = ensure_caption_producer(url);
    // Wait for the first real segment (or failure) before committing to a
    // 200, so a failed producer still falls through to passthrough.
    let mut index = 0usize;
    {
        let mut prog = shared.0.lock();
        while prog.segments.len() < 2 && !prog.done {
            shared.1.wait(&mut prog);
        }
        if prog.segments.len() < 2 {
            return Ok(false);
        }
    }
    conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/vtt; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
    loop {
        let segment = {
            let mut prog = shared.0.lock();
            loop {
                if index < prog.segments.len() {
                    let segment = prog.segments[index].clone();
                    index += 1;
                    break Some(segment);
                }
                if prog.done {
                    break None;
                }
                shared.1.wait(&mut prog);
            }
        };
        match segment {
            Some(segment) => {
                write_chunk(conn, segment.as_bytes())?;
                if index == 2 {
                    crate::api::http::diag_log(&format!(
                        "caption consumer first_ms={}",
                        consumer_started.elapsed().as_millis()
                    ));
                }
            }
            None => break,
        }
    }
    write_chunk(conn, b"")?;
    Ok(true)
}

fn write_chunk(conn: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(conn, "{:x}\r\n", bytes.len())?;
    conn.write_all(bytes)?;
    conn.write_all(b"\r\n")?;
    conn.flush()
}

type CaptionBody = (Arc<[u8]>, &'static str);

fn caption_cache() -> &'static Mutex<VecDeque<(String, CaptionBody)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(String, CaptionBody)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn cached_caption(key: &str) -> Option<CaptionBody> {
    caption_cache().lock().iter().find(|(k, _)| k == key).map(|(_, body)| body.clone())
}

fn cache_caption(key: &str, body: CaptionBody) {
    const MAX_CACHE: usize = 32 * 1024 * 1024;
    if body.0.len() > MAX_CACHE {
        return;
    }
    let mut cache = caption_cache().lock();
    if cache.iter().any(|(k, _)| k == key) {
        return;
    }
    let mut size = cache.iter().map(|(_, (b, _))| b.len()).sum::<usize>() + body.0.len();
    while cache.len() >= 16 || size > MAX_CACHE {
        let Some((_, (old, _))) = cache.pop_front() else { break };
        size -= old.len();
    }
    cache.push_back((key.to_string(), body));
}

// mpv can probe and reopen the same caption track; keep its ranges consistent. `key` is the
// caption path, which names the track and its srv3 variant.
fn caption_body(key: &str, url: &str, auto: bool, srv3_url: Option<&str>) -> Option<CaptionBody> {
    if let Some(body) = cached_caption(key) {
        return Some(body);
    }
    let primary = crate::api::http::get_bytes(url, &[]).ok().and_then(|raw| {
        std::str::from_utf8(&raw)
            .ok()
            .and_then(|text| render_caption(text, auto, srv3_url))
            .filter(|(text, _, _)| text.contains("-->") || text.contains("<timedtext"))
            .map(|(text, mime, cache)| (text.into_bytes(), mime, cache))
            .or_else(|| {
                // Unrenderable body (e.g. an HTML refusal page): only a real
                // track keeps the old pass-it-to-mpv behavior; a tlang track
                // goes through the in-app translation fallback.
                strip_tlang(url).is_none().then_some((raw, "text/vtt", true))
            })
    });
    let (bytes, mime, cache) = primary?;
    let body: CaptionBody = (bytes.into(), mime);
    if cache {
        cache_caption(key, body.clone());
        if let Some(old) = cached_caption(key) {
            return Some(old);
        }
    }
    Some(body)
}

/// Serve a caption track: cached or primary body as before; a tlang track
/// YouTube refuses streams through the in-app translation fallback.
/// Returns false when nothing could be served (caller passes through).
fn serve_caption(
    conn: &mut TcpStream,
    key: &str,
    url: &str,
    auto: bool,
    srv3_url: Option<&str>,
    range: Option<(u64, Option<u64>)>,
    head: bool,
) -> std::io::Result<bool> {
    // Synthesized tlang tracks are 429-limited and single-language anyway;
    // translated display needs the source+gtx path, so skip the doomed
    // primary fetch (seconds of latency) and stream directly.
    if strip_tlang(url).is_some() {
        if head {
            return Ok(false);
        }
        return stream_translated_caption(conn, key, url, auto);
    }
    if let Some((body, mime)) = caption_body(key, url, auto, srv3_url) {
        super::captions::write_http_response(conn, &body, mime, range, head)?;
        return Ok(true);
    }
    if !head {
        // mpv may probe with a Range header; a 200 chunked stream is still
        // accepted, whereas refusing left translated captions blank.
        return stream_translated_caption(conn, key, url, auto);
    }
    Ok(false)
}


pub(super) fn hls_attr(line: &str, key: &str) -> Option<String> {
    // match KEY= at an attribute boundary (so AUDIO= doesn't hit "VIDEO-RANGE=..."-like names)
    let mut search = line;
    loop {
        let i = search.find(&format!("{key}="))?;
        let before = search[..i].chars().last();
        let rest = &search[i + key.len() + 1..];
        if matches!(before, Some(':') | Some(',')) {
            return Some(match rest.strip_prefix('"') {
                Some(q) => q.split('"').next()?.to_string(),
                None => rest.split(',').next()?.to_string(),
            });
        }
        search = rest;
    }
}

/// Reduces a master playlist to the one variant mpv should play (best fit for
/// `max_height` and the codec preference) plus its default audio rendition.
/// ffmpeg opens every playlist a master lists before starting, so serving the
/// full master (often 30+ playlists) delays the start by many seconds.
pub(super) fn select_master(text: &str, max_height: u32, audio_name: Option<&str>, prefer_avc: bool) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut header = Vec::new();
    let mut medias = Vec::new();
    let mut variants: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with("#EXT-X-STREAM-INF") {
            if let Some(u) = lines.get(i + 1).filter(|u| !u.starts_with('#')) {
                variants.push((l, u));
                i += 2;
                continue;
            }
        } else if l.starts_with("#EXT-X-MEDIA") {
            medias.push(l);
        } else if l.starts_with("#EXT-X-I-FRAME-STREAM-INF") || !l.starts_with('#') {
            // i-frame playlists aren't needed for playback
        } else {
            header.push(l);
        }
        i += 1;
    }
    let class = |l: &str| -> u32 {
        hls_attr(l, "RESOLUTION")
            .and_then(|r| r.split_once('x').and_then(|(w, h)| Some(crate::api::streams::quality_class(w.parse().ok()?, h.parse().ok()?))))
            .unwrap_or(0)
    };
    let pref = crate::store::settings_snapshot().codec_pref.clone();
    let codec_rank = |l: &str| -> u32 {
        let c = hls_attr(l, "CODECS").unwrap_or_default().to_lowercase();
        let kind = if c.contains("av01") { "av1" } else if c.contains("vp09") || c.contains("vp9") { "vp9" } else { "h264" };
        if kind == pref { 3 } else if kind == "h264" { 2 } else { 1 }
    };
    let bw = |l: &str| hls_attr(l, "BANDWIDTH").and_then(|b| b.parse::<u64>().ok()).unwrap_or(0);
    let compatible = |l: &str| prefer_avc && crate::api::streams::is_avc(&hls_attr(l, "CODECS").unwrap_or_default());
    let fits: Vec<&(&str, &str)> = variants.iter().filter(|(l, _)| max_height == 0 || class(l) <= max_height).collect();
    let chosen = if fits.is_empty() {
        variants.iter().min_by_key(|(l, _)| (class(l), bw(l)))
    } else {
        fits.into_iter().max_by_key(|(l, _)| (compatible(l), class(l), !crate::api::streams::is_hdr_codecs(&hls_attr(l, "CODECS").unwrap_or_default()), codec_rank(l), bw(l)))
    };
    let (inf, uri) = chosen?;
    let mut out = String::new();
    for h in header {
        out.push_str(h);
        out.push('\n');
    }
    if let Some(group) = hls_attr(inf, "AUDIO") {
        let in_group: Vec<&&str> = medias
            .iter()
            .filter(|m| hls_attr(m, "TYPE").as_deref() == Some("AUDIO") && hls_attr(m, "GROUP-ID").as_deref() == Some(group.as_str()))
            .collect();
        // the requested track, else the original, else the default, else the first
        let name_of = |m: &str| crate::api::streams::hls_media_name(m).unwrap_or_default();
        let audio = audio_name
            .and_then(|want| in_group.iter().find(|m| name_of(m) == want))
            .or_else(|| in_group.iter().find(|m| m.contains("acont=original") || m.contains("acont%3Doriginal") || crate::api::streams::is_original_audio_label(&name_of(m))))
            .or_else(|| in_group.iter().find(|m| hls_attr(m, "DEFAULT").as_deref() == Some("YES")))
            .or_else(|| in_group.first())
            .copied();
        if let Some(m) = audio {
            out.push_str(m);
            out.push('\n');
        }
    }
    out.push_str(inf);
    out.push('\n');
    out.push_str(uri);
    out.push('\n');
    Some(out)
}

/// Rewrites one playlist so all its URLs point back at the proxy. Whether a
/// URI is another playlist or media is decided by the tag it belongs to.
fn rewrite_playlist(p: &Proxy, base: &str, text: &str, max_height: u32) -> String {
    let fragmented_mp4 = text.lines().any(|line| line.trim_start().starts_with("#EXT-X-MAP:"));
    let local = |u: &str, playlist: bool| -> String {
        let Some(url) = playlist_url(base, u) else {
            return format!("{}/invalid", p.base());
        };
        if playlist {
            format!("{}/h/{}.m3u8?max=0", p.base(), register(p, &url, None, HLS))
        } else {
            // libavformat checks segment extensions against the detected
            // container. YouTube often identifies the segment only by a number.
            let path = url.split(['?', '#']).next().unwrap_or(&url);
            let extension = path.rsplit('/').next().and_then(|s| s.rsplit_once('.')).map(|(_, ext)| ext);
            let ext = match extension {
                Some(ext) if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|c| c.is_ascii_alphanumeric()) => ext,
                _ if fragmented_mp4 => "m4s",
                _ => "ts",
            };
            format!("{}/p/{}.{ext}", p.base(), register(p, &url, None, PASS))
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    // which variants fit the quality limit (if none do, keep them all)
    let height_of = |l: &str| -> Option<u32> {
        let r = l.split("RESOLUTION=").nth(1)?.split(',').next()?;
        let (w, h) = r.split_once('x')?;
        Some(crate::api::streams::quality_class(w.parse().ok()?, h.parse().ok()?))
    };
    let any_fits = max_height == 0
        || lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF") && height_of(l).map(|h| h <= max_height).unwrap_or(true));
    let mut out = String::with_capacity(text.len());
    let mut skip_next_uri = false;
    let mut next_is_playlist = false;
    for line in lines {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("#EXT-X-STREAM-INF") {
            if any_fits && max_height > 0 && height_of(t).map(|h| h > max_height).unwrap_or(false) {
                skip_next_uri = true;
                continue;
            }
            next_is_playlist = true;
        }
        if !t.starts_with('#') {
            if skip_next_uri {
                skip_next_uri = false;
                continue;
            }
            out.push_str(&local(t, next_is_playlist));
            next_is_playlist = false;
            out.push('\n');
            continue;
        }
        // tags carrying URIs: renditions / i-frame lists are playlists, EXT-X-MAP and keys are media
        if let Some(i) = t.find("URI=\"") {
            let rest = &t[i + 5..];
            if let Some(j) = rest.find('"') {
                let u = &rest[..j];
                let playlist = t.starts_with("#EXT-X-MEDIA") || t.starts_with("#EXT-X-I-FRAME-STREAM-INF");
                out.push_str(&t[..i + 5]);
                out.push_str(&local(u, playlist));
                out.push_str(&rest[j..]);
                out.push('\n');
                continue;
            }
        }
        out.push_str(t);
        out.push('\n');
    }
    out
}

pub(super) fn playlist_url(base: &str, uri: &str) -> Option<String> {
    if uri.starts_with("https://") || uri.starts_with("http://") {
        return Some(uri.to_owned());
    }
    let resolved = url::Url::parse(base).ok()?.join(uri).ok()?;
    matches!(resolved.scheme(), "https" | "http").then(|| resolved.into())
}

fn serve_playlist(conn: &mut TcpStream, p: &Proxy, url: &str, max_height: u32, audio: Option<&str>, prefer_avc: bool) -> std::io::Result<()> {
    let mut text = PLAYLISTS.lock().iter().find(|(key, _)| key == url).map(|(_, text)| text.clone());
    if text.is_none() {
        text = take_opening(url).and_then(|(body, _)| std::str::from_utf8(&body).ok().map(Arc::from));
    }
    if text.is_none() {
        text = super::shorts_preload::cached(url)
            .and_then(|media| std::str::from_utf8(&media.bytes).ok().map(Arc::from));
    }
    for attempt in 0..3u64 {
        if text.is_some() {
            break;
        }
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if let Ok(mut r) = agent(url).get(url).header("User-Agent", crate::api::http::BROWSER_UA).call() {
            if r.status().as_u16() < 400 {
                if let Ok(body) = r.body_mut().with_config().limit(16 << 20).read_to_string() {
                    let body: Arc<str> = body.into();
                    if body.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
                        remember_vod_playlist(url, body.clone());
                    }
                    text = Some(body);
                    break;
                }
            }
        }
    }
    let Some(text) = text else {
        // A DPI-shaped link can delay the TLS handshake past every retry. Let
        // mpv's libcurl try the same playlist directly: its TLS fingerprint
        // differs and it can succeed where our agent keeps timing out.
        write!(conn, "HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return conn.flush();
    };
    let selected = text.contains("#EXT-X-STREAM-INF").then(|| select_master(&text, max_height, audio, prefer_avc)).flatten();
    let body = rewrite_playlist(p, url, selected.as_deref().unwrap_or(&text), max_height);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(head.as_bytes())?;
    conn.write_all(body.as_bytes())?;
    conn.flush()
}

/// Plain pass-through (HLS segments): forwards the request and streams the reply.
fn serve_pass(conn: &mut TcpStream, url: &str, range: Option<(u64, Option<u64>)>, head_only: bool) -> std::io::Result<()> {
    if matches!(range, None | Some((0, None))) && !head_only {
        if let Some((body, mime)) = take_opening(url) {
            write!(conn, "HTTP/1.1 200 OK
Content-Type: {mime}
Content-Length: {}
Connection: close

", body.len())?;
            conn.write_all(&body)?;
            return conn.flush();
        }
    }
    if let Some(media) = super::shorts_preload::cached(url) {
        let total = media.total;
        let (start, end) = range.unwrap_or((0, None));
        let end = end.unwrap_or(total - 1).min(total - 1);
        if start <= end && end < media.bytes.len() as u64 {
            if range.is_some() {
                write!(conn, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\n")?;
            } else {
                conn.write_all(b"HTTP/1.1 200 OK\r\n")?;
            }
            write!(conn, "Content-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", media.mime, end - start + 1)?;
            if !head_only {
                conn.write_all(&media.bytes[start as usize..=end as usize])?;
                media.record_served(end - start + 1);
            }
            return conn.flush();
        }
    }
    let Some(r) = open_pass(url, range) else {
        // Same fallback as for playlists: redirect the segment to mpv's
        // libcurl instead of returning 502 when our agent cannot reach the CDN.
        write!(conn, "HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return conn.flush();
    };
    let status = r.status().as_u16();
    let hdr = |k: &str| r.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {}\r\nConnection: close\r\n",
        if status == 206 { "Partial Content" } else { "OK" },
        hdr("content-type").unwrap_or_else(|| "application/octet-stream".into())
    );
    let length = hdr("content-length");
    let can_have_body = status >= 200 && status != 204 && status != 304;
    let chunked = length.is_none() && can_have_body;
    // where a resumed request has to end: YouTube refuses open-ended ranges
    let (start, end) = range.unwrap_or((0, None));
    let end = end.or_else(|| length.as_deref()?.parse::<u64>().ok().filter(|l| *l > 0).map(|l| start + l - 1));
    if let Some(l) = length {
        head.push_str(&format!("Content-Length: {l}\r\n"));
    } else if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    }
    if let Some(cr) = hdr("content-range") {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("\r\n");
    conn.write_all(head.as_bytes())?;
    if head_only || !can_have_body {
        return Ok(());
    }
    let mut body = r.into_body().into_reader();
    let mut sent = 0u64;
    let mut resumes = 0;
    let mut buf = [0; 32 * 1024];
    let mut writer = std::io::BufWriter::with_capacity(buf.len() + 32, conn);
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // The upstream read failed part-way, typically because mpv paused with
            // a full cache and stopped reading until the agent's body timeout (a
            // total budget) ran out. A cut-off segment corrupts the picture until
            // the video is reloaded, so carry on from the same byte instead.
            Err(e) => {
                if crate::perf::on() {
                    eprintln!("[proxy] segment read error after {sent} bytes: {e}");
                }
                resumes += 1;
                if resumes > 5 {
                    return Err(e);
                }
                let Some(r) = open_pass(url, Some((start + sent, end))) else { return Err(e) };
                let whole = r.status().as_u16() == 200;
                body = r.into_body().into_reader();
                if whole {
                    // the server ignored the range: skip what mpv already has
                    let skip = start + sent;
                    if std::io::copy(&mut (&mut body).take(skip), &mut std::io::sink())? < skip {
                        return Err(e);
                    }
                }
                continue;
            }
        };
        if chunked {
            // ureq exposes the decoded body. Give libavformat an explicit end of
            // segment while still forwarding bytes as soon as they arrive.
            write!(writer, "{n:x}\r\n")?;
            writer.write_all(&buf[..n])?;
            writer.write_all(b"\r\n")?;
        } else {
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        sent += n as u64;
    }
    if chunked {
        writer.write_all(b"0\r\n\r\n")?;
    }
    writer.flush()
}

/// Requests `url` (optionally a byte range), retrying a few times on errors.
fn open_pass(url: &str, range: Option<(u64, Option<u64>)>) -> Option<ureq::http::Response<ureq::Body>> {
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let mut req = agent(url).get(url).header("User-Agent", crate::api::http::BROWSER_UA);
        let rg;
        if let Some((a, b)) = range {
            rg = match b {
                Some(b) => format!("bytes={a}-{b}"),
                None => format!("bytes={a}-"),
            };
            req = req.header("Range", &rg);
        }
        match req.call() {
            Ok(r) if r.status().as_u16() < 400 => return Some(r),
            _ => continue,
        }
    }
    None
}

/// The agent to fetch `url` with: over the address family a googlevideo URL was
/// handed out to (it only plays from that address), else the current one.
pub(crate) fn agent(url: &str) -> ureq::Agent {
    static AGENT: crate::api::http::NetworkAgent = crate::api::http::NetworkAgent::new();
    let settings = crate::store::settings_snapshot();
    let family = crate::api::http::family_of_url(url)
        .filter(|_| crate::store::proxy_setting().is_none())
        .unwrap_or_else(|| crate::api::http::family(&settings));
    AGENT.get_with(&settings, family, |builder| {
        builder
            .http_status_as_error(false)
            .timeout_connect(Some(std::time::Duration::from_secs(3)))
            .timeout_recv_response(Some(std::time::Duration::from_secs(8)))
            // Idle/read timeout, not a total-body budget: a slow but healthy
            // segment can take minutes as long as bytes keep arriving.
            .timeout_per_read(Some(std::time::Duration::from_secs(10)))
    })
}

/// Learns the total size with a 1-byte request when the API didn't provide it.
fn probe_len(url: &str) -> Option<u64> {
    let r = agent(url).get(url).header("User-Agent", crate::api::http::BROWSER_UA).header("Range", "bytes=0-0").call().ok()?;
    let cr = r.headers().get("content-range")?.to_str().ok()?.to_string();
    cr.rsplit('/').next()?.trim().parse().ok()
}

fn fetch_range(url: &str, start: u64, end: u64) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    agent(url)
        .get(url)
        .header("User-Agent", crate::api::http::BROWSER_UA)
        .header("Range", &format!("bytes={start}-{end}"))
        .call()
}

fn serve(mut conn: TcpStream) -> std::io::Result<()> {
    conn.set_nodelay(true).ok();
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut range: Option<(u64, Option<u64>)> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("range:") {
            if let Some(spec) = v.trim().strip_prefix("bytes=") {
                let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
                if let Ok(a) = a.trim().parse::<u64>() {
                    range = Some((a, b.trim().parse::<u64>().ok()));
                }
            }
        }
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let Some(p) = proxy() else { return Ok(()) };
    let Some(path) = strip_token(path, &p.token) else {
        return conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    if crate::perf::on() {
        eprintln!("[proxy] {method} {path} range={range:?}");
    }
    let id_of = |rest: &str| -> Option<u64> { rest.split(['?', '.']).next()?.parse().ok() };
    let lookup = |rest: &str| -> Option<String> { p.table.lock().get_url(id_of(rest)?) };
    let query = path.split_once('?').map_or("", |q| q.1);
    let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')));
    if let Some(rest) = path.strip_prefix("/h/") {
        let max = param("max").and_then(|m| m.parse().ok()).unwrap_or(0);
        let audio = param("audio").map(crate::api::http::urldecode);
        return match lookup(rest) {
            Some(url) => serve_playlist(&mut conn, p, &url, max, audio.as_deref(), param("avc") == Some("1")),
            None => conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        };
    }
    if let Some(rest) = path.strip_prefix("/c/") {
        let caption = id_of(rest).and_then(|id| p.table.lock().get_stream(id));
        // The srv3 version of a styled track, for an mpv that renders it (see local_caption).
        let srv3_url = param("srv3").and_then(lookup);
        return match caption {
            Some((url, _, mime, _)) => match serve_caption(&mut conn, rest, &url, mime == CAPTION_ASR, srv3_url.as_deref(), range, method == "HEAD") {
                Ok(true) => Ok(()),
                // A failed normalization fetch should not disable captions.
                Ok(false) => serve_pass(&mut conn, &url, range, method == "HEAD"),
                Err(err) => Err(err),
            },
            _ => conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        };
    }
    if let Some(rest) = path.strip_prefix("/p/") {
        return match lookup(rest) {
            Some(url) => serve_pass(&mut conn, &url, range, method == "HEAD"),
            None => conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        };
    }
    let id: Option<u64> = path.strip_prefix("/s/").and_then(|s| s.parse().ok());
    let entry = id.and_then(|id| p.table.lock().get_stream(id));
    let Some((url, mut len, mime, added)) = entry else {
        conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    };
    let cached = super::shorts_preload::cached(&url);
    if len.is_none() {
        len = cached.as_ref().map(|m| m.total).or_else(|| probe_len(&url));
        if let (Some(id), Some(l)) = (id, len) {
            p.table.lock().set_len(id, l);
        }
    }
    let Some(total) = len else {
        conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    };
    let (start, end) = match range {
        Some((a, b)) => (a.min(total), b.unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))),
        None => (0, total.saturating_sub(1)),
    };
    if start >= total || end < start {
        let h = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        conn.write_all(h.as_bytes())?;
        return Ok(());
    }
    let body_len = end - start + 1;
    let head = if range.is_some() {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n")
    };
    conn.write_all(head.as_bytes())?;
    if method == "HEAD" {
        return Ok(());
    }
    let mut pos = start;
    if let Some(media) = cached.filter(|media| media.total == total && start < media.bytes.len() as u64) {
        let stop = (end + 1).min(media.bytes.len() as u64);
        conn.write_all(&media.bytes[start as usize..stop as usize])?;
        media.record_served(stop - start);
        pos = stop;
    }
    let mut first = true;
    let mut stalls = 0;
    let mut buf = vec![0u8; 64 * 1024];
    let mut upcoming: Option<(u64, std::thread::JoinHandle<_>)> = None;
    while pos <= end {
        let size = if first { FIRST_CHUNK } else { CHUNK };
        first = false;
        let chunk_end = pos.saturating_add(size - 1).min(end);
        let mut attempt = 0;
        loop {
            let resp = upcoming.take()
                .filter(|(start, _)| *start == pos)
                .and_then(|(_, task)| task.join().ok())
                .unwrap_or_else(|| fetch_range(&url, pos, chunk_end));
            if crate::perf::on() {
                match &resp {
                    Ok(r) => eprintln!("[proxy] {pos}-{chunk_end} -> {}", r.status()),
                    Err(e) => eprintln!("[proxy] {pos}-{chunk_end} -> error {e}"),
                }
            }
            let status = resp.as_ref().ok().map(|r| r.status().as_u16());
            match resp {
                Ok(r) if r.status().as_u16() == 206 || r.status().as_u16() == 200 => {
                    // Overlap the next request's setup with forwarding this body.
                    if r.status().as_u16() == 206 && chunk_end < end {
                        let start = chunk_end + 1;
                        let stop = chunk_end.saturating_add(CHUNK).min(end);
                        let url = url.clone();
                        upcoming = std::thread::Builder::new().spawn(move || fetch_range(&url, start, stop))
                            .ok().map(|task| (start, task));
                    }
                    let mut body = r.into_body().into_reader();
                    loop {
                        let n = match body.read(&mut buf) {
                            Ok(n) => n,
                            Err(e) => {
                                if crate::perf::on() {
                                    eprintln!("[proxy] upstream read error at {pos}: {e}");
                                }
                                break;
                            }
                        };
                        if n == 0 {
                            break;
                        }
                        // a write error means mpv closed the connection (e.g. it seeked)
                        if let Err(e) = conn.write_all(&buf[..n]) {
                            if crate::perf::on() {
                                eprintln!("[proxy] client closed at {pos}: {e}");
                            }
                            return Err(e);
                        }
                        pos += n as u64;
                    }
                    break;
                }
                // YouTube refuses some clients' stream URLs (the signed-in TV
                // client's) for the first seconds after handing them out: keep
                // asking at a short interval rather than backing off
                _ if status == Some(403) && added.elapsed() < FRESH_URL_WAIT => {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                _ if attempt < 3 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(300 * attempt));
                }
                _ => return Ok(()),
            }
        }
        if pos <= chunk_end {
            // upstream ended early; retry from where we are (but don't spin forever)
            stalls += 1;
            if stalls > 5 {
                return Ok(());
            }
        }
    }
    conn.flush()
}

// ---- opening prefetch ----------------------------------------------------
// mpv opens an HLS video one request at a time: the rendition playlists, then
// the first segments of each rendition, each a fresh round trip to YouTube.
// For the video being opened, the proxy fetches those in parallel as soon as
// playback starts, and mpv's requests wait for (or take) the copies.

/// A prefetched response body and its content type.
type Body = (Arc<[u8]>, Arc<str>);

enum Slot {
    Pending,
    Ready(Body),
    Failed,
}

#[derive(Default)]
struct Opening {
    /// bumps with every new video so late downloads of the previous one are dropped
    generation: u64,
    slots: HashMap<String, Slot>,
    bytes: usize,
}

static OPENING: Mutex<Option<Opening>> = Mutex::new(None);
static OPENING_READY: parking_lot::Condvar = parking_lot::Condvar::new();
const OPENING_SEGMENTS: usize = 3;
const OPENING_LIMIT: usize = 32 << 20;

/// Starts fetching what mpv will ask for first when it opens `master_url`.
pub(super) fn prefetch_opening(master_url: &str, max_height: u32, audio: Option<&str>, prefer_avc: bool, start: f64) {
    let generation = {
        let mut o = OPENING.lock();
        let o = o.get_or_insert_with(Opening::default);
        o.generation += 1;
        o.slots.clear();
        o.bytes = 0;
        o.generation
    };
    OPENING_READY.notify_all();
    // copies mpv never asked for (it seeked away, or the video was left) don't stay in memory
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(60));
        let mut o = OPENING.lock();
        if let Some(o) = o.as_mut().filter(|o| o.generation == generation) {
            o.slots.retain(|_, slot| matches!(slot, Slot::Pending));
            o.bytes = 0;
        }
    });
    let master_url = master_url.to_owned();
    let audio = audio.map(str::to_owned);
    std::thread::spawn(move || {
        let master = PLAYLISTS.lock().iter().find(|(key, _)| *key == master_url).map(|(_, t)| t.clone()).or_else(|| fetch_text(&master_url));
        let Some(master) = master else { return };
        let Some(selected) = select_master(&master, max_height, audio.as_deref(), prefer_avc) else { return };
        for uri in rendition_uris(&selected) {
            let Some(url) = playlist_url(&master_url, &uri) else { continue };
            if !claim(generation, &url) {
                continue;
            }
            std::thread::spawn(move || {
                let text = fetch_text(&url);
                finish(generation, &url, text.as_ref().map(|t| (Arc::<[u8]>::from(t.as_bytes()), Arc::from("application/vnd.apple.mpegurl"))));
                let Some(text) = text else { return };
                // byte-range playlists share one file: leave those to mpv
                if text.contains("#EXT-X-BYTERANGE") || !text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
                    return;
                }
                for media in opening_media(&text, start).into_iter().filter_map(|u| playlist_url(&url, &u)) {
                    if !claim(generation, &media) {
                        continue;
                    }
                    std::thread::spawn(move || {
                        let body = fetch_bytes(&media);
                        finish(generation, &media, body);
                    });
                }
            });
        }
    });
}

/// The init section and the segments mpv plays first from `start` seconds, in
/// order. Opening a stream reads its first segment to learn the format, also
/// when playback then starts further in, so that one is always included.
fn opening_media(text: &str, start: f64) -> Vec<String> {
    let mut out = Vec::new();
    let mut segments = 0;
    let mut first = true;
    let mut at = 0.0;
    let mut duration = 0.0;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MAP:") {
            out.extend(hls_attr(line, "URI"));
        } else if let Some(d) = line.strip_prefix("#EXTINF:") {
            duration = d.split(',').next().and_then(|d| d.trim().parse::<f64>().ok()).unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            let end = at + duration;
            at = end;
            if end <= start {
                if std::mem::take(&mut first) {
                    out.push(line.to_owned());
                }
                continue;
            }
            first = false;
            out.push(line.to_owned());
            segments += 1;
            if segments == OPENING_SEGMENTS {
                break;
            }
        }
    }
    out
}

fn rendition_uris(selected: &str) -> Vec<String> {
    selected
        .lines()
        .filter_map(|line| {
            if line.starts_with("#EXT-X-MEDIA:") {
                hls_attr(line, "URI")
            } else if !line.is_empty() && !line.starts_with('#') {
                Some(line.trim().to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn claim(generation: u64, url: &str) -> bool {
    let mut o = OPENING.lock();
    let Some(o) = o.as_mut().filter(|o| o.generation == generation && o.bytes < OPENING_LIMIT) else { return false };
    if o.slots.contains_key(url) {
        return false;
    }
    o.slots.insert(url.to_owned(), Slot::Pending);
    true
}

fn finish(generation: u64, url: &str, body: Option<Body>) {
    let mut o = OPENING.lock();
    if let Some(o) = o.as_mut().filter(|o| o.generation == generation) {
        let slot = match body {
            Some(b) if o.bytes + b.0.len() <= OPENING_LIMIT => {
                o.bytes += b.0.len();
                Slot::Ready(b)
            }
            _ => Slot::Failed,
        };
        o.slots.insert(url.to_owned(), slot);
    }
    drop(o);
    OPENING_READY.notify_all();
}

/// The prefetched body of `url`, waiting while its download is still running.
/// Each copy is handed out once: later requests (seeks back) go upstream.
fn take_opening(url: &str) -> Option<Body> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    let mut o = OPENING.lock();
    loop {
        let state = o.as_mut()?;
        match state.slots.get(url)? {
            Slot::Pending => {}
            Slot::Failed => return None,
            Slot::Ready(_) => {
                let Some(Slot::Ready(body)) = state.slots.remove(url) else { return None };
                state.bytes = state.bytes.saturating_sub(body.0.len());
                if crate::perf::on() {
                    eprintln!("[proxy] opening prefetch served {} bytes", body.0.len());
                }
                return Some(body);
            }
        }
        if OPENING_READY.wait_until(&mut o, deadline).timed_out() {
            return None;
        }
    }
}

fn fetch_text(url: &str) -> Option<Arc<str>> {
    let (body, _) = fetch_bytes(url)?;
    let text: Arc<str> = std::str::from_utf8(&body).ok()?.into();
    if text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
        remember_vod_playlist(url, text.clone());
    }
    Some(text)
}

fn fetch_bytes(url: &str) -> Option<Body> {
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(300 * attempt));
        }
        let Ok(mut r) = agent(url).get(url).header("User-Agent", crate::api::http::BROWSER_UA).call() else { continue };
        if r.status().as_u16() >= 400 {
            continue;
        }
        let mime: Arc<str> = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").into();
        if let Ok(body) = r.body_mut().with_config().limit(32 << 20).read_to_vec() {
            return Some((body.into(), mime));
        }
    }
    None
}

#[cfg(test)]
mod translated_caption_tests {
    use super::{google_tl, parse_gtx_response, percent_encode, strip_tlang};

    #[test]
    #[ignore]
    fn strip_tlang_recovers_source_url() {
        assert_eq!(
            strip_tlang("https://www.youtube.com/api/timedtext?v=x&fmt=vtt&tlang=zh-Hans"),
            Some((
                "https://www.youtube.com/api/timedtext?v=x&fmt=vtt".to_string(),
                "zh-Hans".to_string()
            ))
        );
        assert_eq!(
            strip_tlang("https://www.youtube.com/api/timedtext?tlang=ja&fmt=vtt"),
            Some((
                "https://www.youtube.com/api/timedtext?fmt=vtt".to_string(),
                "ja".to_string()
            ))
        );
        assert_eq!(strip_tlang("https://www.youtube.com/api/timedtext?v=x&fmt=vtt"), None);
        assert_eq!(strip_tlang("https://example.com/no-query"), None);
    }

    #[test]
    #[ignore]
    fn google_tl_and_encoding() {
        assert_eq!(google_tl("zh-Hans"), "zh-CN");
        assert_eq!(google_tl("zh-Hant"), "zh-TW");
        assert_eq!(google_tl("ja"), "ja");
        assert_eq!(percent_encode("a b\n@@@"), "a%20b%0A%40%40%40");
    }

    #[test]
    #[ignore]
    fn parse_gtx_joins_segments() {
        let body = r#"[[["你好世界，","Hello world,",null,null,3],["这是一个测试。","this is a test.",null,null,3]],null,"en"]"#;
        assert_eq!(parse_gtx_response(body).unwrap(), "你好世界，这是一个测试。");
        assert_eq!(parse_gtx_response("not json"), None);
        assert_eq!(parse_gtx_response("[[],null,\"en\"]"), None);
    }
}

#[cfg(test)]
mod opening_tests {
    use super::opening_media;

    const PLAYLIST: &str = "#EXTM3U
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:5.0,
s0.ts
#EXTINF:5.0,
s1.ts
#EXTINF:5.0,
s2.ts
#EXTINF:5.0,
s3.ts
#EXTINF:5.0,
s4.ts
#EXT-X-ENDLIST
";

    #[test]
    #[ignore]
    fn from_the_start_takes_the_init_and_first_segments() {
        assert_eq!(opening_media(PLAYLIST, 0.0), ["init.mp4", "s0.ts", "s1.ts", "s2.ts"]);
    }

    #[test]
    #[ignore]
    fn resuming_takes_the_first_segment_and_the_ones_at_the_position() {
        assert_eq!(opening_media(PLAYLIST, 12.0), ["init.mp4", "s0.ts", "s2.ts", "s3.ts", "s4.ts"]);
    }
}

#[cfg(test)]
mod token_tests {
    #[test]
    #[ignore]
    fn requests_need_the_secret() {
        let t = "0123abcd";
        assert_eq!(super::strip_token("/0123abcd/s/5", t), Some("/s/5"));
        assert_eq!(super::strip_token("/s/5", t), None);
        assert_eq!(super::strip_token("/0123abce/s/5", t), None);
        assert_eq!(super::strip_token("/0123abcds/5", t), None);
        assert_eq!(super::strip_token("/01", t), None);
    }

    #[test]
    #[ignore]
    fn local_url_proxies_googlevideo_streams() {
        let proxied = super::local_url(
            "https://r1.googlevideo.com/videoplayback?expire=1&id=x",
            Some(1234),
            "video/mp4",
        );
        assert!(proxied.starts_with("http://127.0.0.1:"), "{proxied}");
        assert!(proxied.contains("/s/"), "{proxied}");
        assert_eq!(
            super::local_url("/tmp/video.mp4", None, "video/mp4"),
            "/tmp/video.mp4"
        );
        assert_eq!(
            super::local_url("https://example.com/video.mp4", None, "video/mp4"),
            "https://example.com/video.mp4"
        );
    }

    #[test]
    #[ignore]
    fn local_pass_proxies_only_http_urls_with_secret() {
        assert_eq!(super::local_pass("/tmp/local.vtt"), "/tmp/local.vtt");
        let proxied = super::local_pass("https://www.youtube.com/api/timedtext?v=abc");
        let rest = proxied.strip_prefix("http://127.0.0.1:").expect("loopback url");
        let path = rest.split_once('/').expect("path").1;
        let (token, tail) = path.split_once('/').expect("token prefix");
        assert_eq!(token.len(), 48, "48-hex-char session secret");
        assert!(tail.starts_with("p/"), "pass route: {tail}");
    }
}

#[cfg(test)]
mod live_hls_table_tests {
    use super::*;

    fn test_proxy() -> Proxy {
        Proxy {
            port: 12345,
            token: "testtoken".into(),
            table: Mutex::new(StreamTable::default()),
        }
    }

    #[test]
    #[ignore]
    fn live_playlist_reloads_deduplicate_and_never_evict_playlists() {
        let p = test_proxy();
        let master = "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8";
        let media = "https://manifest.googlevideo.com/api/manifest/hls_playlist/live720.m3u8";
        let master_id = register(&p, master, None, HLS);
        let media_id = register(&p, media, None, HLS);

        // Simulate 50 reloads of a 720-segment sliding DVR window (advancing 1 segment per reload).
        let mut reload0_seg0 = None;
        let mut reload0_seg1 = None;
        for reload in 0..50usize {
            // Simulate mpv requesting the media playlist before rewriting it.
            assert_eq!(p.table.lock().get_url(media_id).as_deref(), Some(media));
            let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:5\n");
            for seg in reload..(reload + 720) {
                playlist.push_str("#EXTINF:5.0,\n");
                playlist.push_str(&format!(
                    "https://rr1.googlevideo.com/videoplayback/sq/{seg}/file/seg.ts\n"
                ));
            }
            let rewritten = rewrite_playlist(&p, media, &playlist, 0);
            if reload == 0 {
                let mut lines = rewritten.lines().filter(|l| l.contains("/p/"));
                reload0_seg0 = lines.next().map(str::to_owned);
                reload0_seg1 = lines.next().map(str::to_owned);
            } else if reload == 1 {
                // Segments 1..719 were already registered, so seg 1 reuses its existing proxy URL.
                let lines: Vec<&str> = rewritten.lines().filter(|l| l.contains("/p/")).collect();
                assert_eq!(lines.len(), 720);
                assert_eq!(Some(lines[0].to_string()), reload0_seg1);
                assert_ne!(Some(lines[0].to_string()), reload0_seg0);
            }
        }

        let mut table = p.table.lock();
        // 2 HLS playlists + 720 initial segments + 49 newly arrived segments = 771 entries.
        assert_eq!(table.streams.len(), 771);
        let indexed: usize = table.by_key.values().map(HashMap::len).sum();
        assert_eq!(
            indexed,
            table.streams.len(),
            "dedup index must stay in sync with streams"
        );
        assert_eq!(table.get_url(master_id).as_deref(), Some(master));
        assert_eq!(table.get_url(media_id).as_deref(), Some(media));
    }

    #[test]
    #[ignore]
    fn long_vod_keeps_every_segment_of_its_video_and_audio_playlists() {
        let p = test_proxy();
        // a 14.5 h video: 11 068 segments of 5.33 s in each rendition
        let playlist = |itag: u32| {
            let mut text = String::from("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:7\n");
            for sq in 0..11_068 {
                text.push_str(&format!("#EXTINF:5.333333,\nhttps://rr1.googlevideo.com/videoplayback/itag/{itag}/sq/{sq}/file/seg.ts\n"));
            }
            text.push_str("#EXT-X-ENDLIST\n");
            text
        };
        let base = "https://manifest.googlevideo.com/api/manifest/hls_playlist/";
        let video = rewrite_playlist(&p, base, &playlist(311), 0);
        let audio = rewrite_playlist(&p, base, &playlist(234), 0);
        let mut table = p.table.lock();
        for line in video.lines().chain(audio.lines()).filter(|l| l.contains("/p/")) {
            let id: u64 = line.rsplit('/').next().and_then(|f| f.split('.').next()).and_then(|n| n.parse().ok()).unwrap();
            assert!(table.get_url(id).is_some(), "segment {line} was evicted");
        }
    }

    #[test]
    #[ignore]
    fn unique_segment_churn_past_eviction_limit_keeps_hls_playlists_and_bounds_table() {
        let p = test_proxy();
        let master = "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8";
        let media = "https://manifest.googlevideo.com/api/manifest/hls_playlist/live1080.m3u8";
        let master_id = register(&p, master, None, HLS);
        let media_id = register(&p, media, None, HLS);

        // Even if every reload produces 720 brand-new unique segment URLs (past MAX_ENTRIES),
        // cleanup must stay bounded and NEVER evict the active HLS playlist entries.
        let mut last_seg_id = 0;
        for reload in 0..(MAX_ENTRIES / 720 + 20) {
            assert_eq!(p.table.lock().get_url(media_id).as_deref(), Some(media));
            for seg in 0..720usize {
                let url =
                    format!("https://rr1.googlevideo.com/videoplayback/r{reload}/sq/{seg}/seg.ts");
                last_seg_id = register(&p, &url, None, PASS);
            }
        }

        let mut table = p.table.lock();
        assert!(
            table.streams.len() <= MAX_ENTRIES,
            "table grew to {}",
            table.streams.len()
        );
        let indexed: usize = table.by_key.values().map(HashMap::len).sum();
        assert_eq!(
            indexed,
            table.streams.len(),
            "dedup index must stay in sync with streams"
        );
        assert_eq!(table.get_url(master_id).as_deref(), Some(master));
        assert_eq!(table.get_url(media_id).as_deref(), Some(media));
        assert!(
            table.get_url(last_seg_id).is_some(),
            "most recent segment must remain resolvable"
        );
    }

    #[test]
    #[ignore]
    fn hls_cap_evicts_least_recently_used_playlists_and_keeps_index_in_sync() {
        let p = test_proxy();
        let active = "https://manifest.googlevideo.com/api/manifest/hls_playlist/active.m3u8";
        let active_id = register(&p, active, None, HLS);

        let mut stale_ids = Vec::with_capacity(MAX_HLS_ENTRIES + 50);
        for i in 0..(MAX_HLS_ENTRIES + 50) {
            let url =
                format!("https://manifest.googlevideo.com/api/manifest/hls_playlist/old{i}.m3u8");
            stale_ids.push(register(&p, &url, None, HLS));
        }
        // Keep the active playlist fresher than the oldest stale playlists.
        assert_eq!(p.table.lock().get_url(active_id).as_deref(), Some(active));

        // Fill with non-HLS entries until eviction triggers.
        for seg in 0..MAX_ENTRIES {
            let url = format!("https://rr1.googlevideo.com/videoplayback/seg/{seg}.ts");
            register(&p, &url, None, PASS);
        }

        let mut table = p.table.lock();
        let hls_count = table.streams.values().filter(|e| e.mime == HLS).count();
        assert_eq!(hls_count, MAX_HLS_ENTRIES);
        assert!(table.streams.len() <= MAX_ENTRIES);
        let indexed: usize = table.by_key.values().map(HashMap::len).sum();
        assert_eq!(
            indexed,
            table.streams.len(),
            "dedup index must stay in sync with streams"
        );
        assert_eq!(table.get_url(active_id).as_deref(), Some(active));
        assert!(
            table.get_url(stale_ids[0]).is_none(),
            "oldest untouched HLS playlist should be evicted once cap is exceeded"
        );
    }

    #[test]
    #[ignore]
    fn register_deduplicates_by_url_and_mime_and_fills_missing_length() {
        let p = test_proxy();
        let url = "https://rr1.googlevideo.com/videoplayback?id=1";
        let id_pass = register(&p, url, None, PASS);
        let id_pass_again = register(&p, url, Some(4096), PASS);
        let id_pass_no_len = register(&p, url, None, PASS);
        let id_hls = register(&p, url, None, HLS);
        assert_eq!(id_pass, id_pass_again);
        assert_eq!(id_pass, id_pass_no_len);
        assert_ne!(id_pass, id_hls);
        let mut table = p.table.lock();
        assert_eq!(
            table.get_stream(id_pass).map(|(_, l, _, _)| l),
            Some(Some(4096))
        );
        let indexed: usize = table.by_key.values().map(HashMap::len).sum();
        assert_eq!(indexed, table.streams.len());
    }
}

#[cfg(test)]
mod range_prefetch_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn request(socket: &TcpStream) -> String {
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(socket);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut request).unwrap(), 0);
        }
        request.to_ascii_lowercase()
    }

    #[test]
    #[ignore]
    fn requests_the_next_range_before_the_first_body_finishes() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let total = FIRST_CHUNK + 3;
        let proxy = proxy().unwrap();
        let url = format!("http://{}/data", upstream.local_addr().unwrap());
        let id = register(proxy, &url, Some(total), "application/octet-stream");
        let server = std::thread::spawn(move || {
            let (mut first, _) = upstream.accept().unwrap();
            assert!(request(&first).contains(&format!("range: bytes=0-{}", FIRST_CHUNK - 1)));
            write!(first, "HTTP/1.1 206 Partial Content\r\nContent-Length: {FIRST_CHUNK}\r\nConnection: close\r\n\r\n").unwrap();
            upstream.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let second = loop {
                match upstream.accept() {
                    Ok((socket, _)) => break Some(socket),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break None,
                }
            };
            let Some(mut second) = second else { return false };
            assert!(request(&second).contains(&format!("range: bytes={FIRST_CHUNK}-{}", total - 1)));
            second.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nConnection: close\r\n\r\nend").unwrap();
            first.write_all(&vec![b'a'; FIRST_CHUNK as usize]).unwrap();
            true
        });
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(client, "GET /{}/s/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", proxy.token).unwrap();
        let mut result = Vec::new();
        let bytes = client.read_to_end(&mut result);
        assert!(server.join().unwrap(), "next request started after the first body");
        bytes.unwrap();
        let body = result.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(result.len() - body, total as usize);
        assert!(result[body..body + FIRST_CHUNK as usize].iter().all(|&b| b == b'a'));
        assert!(result.ends_with(b"end"));
    }

    #[test]
    #[ignore]
    fn unknown_length_with_an_unreachable_upstream_is_502() {
        let proxy = proxy().unwrap();
        // Bind and release a port so connections to it are refused.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let id = register(proxy, &format!("http://127.0.0.1:{port}/gone"), None, "video/mp4");
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(client, "GET /{}/s/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", proxy.token).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    }
}

#[cfg(test)]
mod live_proxy_tests {
    use std::io::Read;

    fn get(url: &str) -> (u16, usize) {
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let mut r = agent.get(url).header("Range", "bytes=0-65535").call().unwrap();
        let status = r.status().as_u16();
        let mut buf = Vec::new();
        let _ = r.body_mut().as_reader().take(65536).read_to_end(&mut buf);
        (status, buf.len())
    }

    /// A real video through the proxy: served with the secret, refused without it.
    #[test]
    #[ignore]
    #[ignore = "network"]
    fn serves_real_streams_only_with_the_secret() {
        for id in ["dQw4w9WgXcQ", "bvMPTXaLq5k"] {
            let info = crate::api::streams::get_streams(id).unwrap();
            let url = if let Some(hls) = &info.hls_url {
                super::local_hls(hls, 720, None)
            } else {
                let f = info.video.first().unwrap();
                super::local_url(&f.url, f.content_length, &f.mime)
            };
            assert!(url.starts_with("http://127.0.0.1:"), "{url}");
            let (status, n) = get(&url);
            eprintln!("{id}: {} via {} -> {status}, {n} bytes", info.source, &url[..url.len().min(90)]);
            assert!((200..300).contains(&status) && n > 0, "{id}: {status}");
            // the same path without the secret
            let p = super::proxy().unwrap();
            let bare = url.replacen(&format!("/{}", p.token), "", 1);
            assert_eq!(get(&bare).0, 403);
        }
    }

    fn text(url: &str) -> String {
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        agent.get(url).call().unwrap().body_mut().read_to_string().unwrap()
    }

    /// A 4K video (VID overrides it): its segments are bigger than the socket
    /// buffers, so a reader that stops part-way also stops the upstream read.
    fn hls_4k_master() -> (String, String) {
        let id = std::env::var("VID").unwrap_or_else(|_| "LXb3EKWsInQ".into());
        let info = crate::api::streams::get_streams(&id).unwrap();
        (id, super::local_hls(info.hls_url.as_deref().expect("an HLS stream"), 2160, None))
    }

    /// A reader that pauses part-way through a segment for longer than the
    /// upstream body timeout still gets the whole segment.
    #[test]
    #[ignore]
    #[ignore = "network, ~45 s"]
    fn hls_segment_survives_a_paused_reader() {
        let (id, master) = hls_4k_master();
        let variant = text(&master).lines().filter(|l| l.contains("/h/")).last().expect("variant").to_string();
        let seg = text(&variant).lines().filter(|l| l.contains("/p/")).nth(3).expect("segment").to_string();
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let full = agent.get(&seg).call().unwrap().body_mut().with_config().limit(256 << 20).read_to_vec().unwrap();
        assert!(full.len() > 8 << 20, "segment too small to block the proxy: {}", full.len());
        let mut r = agent.get(&seg).call().unwrap().into_body().into_reader();
        let mut slow = vec![0u8; 64 * 1024];
        r.read_exact(&mut slow).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(40));
        let rest = r.read_to_end(&mut slow);
        eprintln!("{id}: segment {} bytes, paused read got {} ({rest:?})", full.len(), slow.len());
        assert!(slow == full, "the paused read lost part of the segment");
    }

    /// End to end: mpv pauses for longer than the upstream body timeout while its
    /// cache is full (so mid-segment), then plays on. The picture must keep going.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    #[ignore = "network, macOS libmpv, ~90 s"]
    fn mpv_plays_on_after_a_long_pause() {
        use std::time::{Duration, Instant};
        let (id, master) = hls_4k_master();
        let log = std::env::temp_dir().join(format!("streamtube-pause-test-{}.log", std::process::id()));
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = frames.clone();
        let mpv = crate::player::mpv::Mpv::new(
            &[
                ("vo", "libmpv"),
                ("ao", "null"),
                ("hwdec", "auto-copy"),
                ("config", "no"),
                ("keep-open", "yes"),
                ("cache", "yes"),
                ("demuxer-max-bytes", "48MiB"),
                ("demuxer-readahead-secs", "40"),
                ("network-timeout", "20"),
                ("log-file", log.to_str().unwrap()),
            ],
            move |ev| {
                if matches!(ev, crate::player::mpv::MpvEvent::Frame) {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            },
        )
        .expect("libmpv");
        mpv.set_render_size(64, 36);
        mpv.command_sync(&["loadfile", &master]).unwrap();
        let time = || mpv.get_string("time-pos").and_then(|t| t.parse::<f64>().ok()).unwrap_or(0.0);
        let until = |secs: f64, limit: u64| {
            let end = Instant::now() + Duration::from_secs(limit);
            while time() < secs && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(200));
            }
            time()
        };
        assert!(until(3.0, 60) >= 3.0, "playback did not start");
        mpv.set("pause", "yes");
        std::thread::sleep(Duration::from_secs(45));
        let paused_at = time();
        let before = frames.load(std::sync::atomic::Ordering::Relaxed);
        mpv.set("pause", "no");
        // play well past what the cache held when the pause began
        let reached = until(paused_at + 45.0, 120);
        let after = frames.load(std::sync::atomic::Ordering::Relaxed) - before;
        drop(mpv);
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        let broken = log_text
            .lines()
            .filter(|l| l.contains("Error while decoding") || l.contains("Invalid frame marker") || l.contains("video EOF"))
            .count();
        eprintln!("{id}: paused at {paused_at:.1}s, reached {reached:.1}s, {after} frames after resuming, {broken} decode-error/EOF lines, log {}", log.display());
        assert!(reached >= paused_at + 45.0, "playback stopped at {reached:.1}s");
        assert_eq!(broken, 0, "the video broke after the pause, see {}", log.display());
        assert!(after > 45 * 20, "only {after} video frames in 45 s after resuming");
    }
}

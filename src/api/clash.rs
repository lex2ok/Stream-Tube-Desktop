//! Automatic exit rotation through the local Clash (mihomo) controller.
//!
//! YouTube flags individual exit addresses: anonymous playback is refused
//! (LOGIN_REQUIRED / "not a bot") and timedtext answers 429, while the
//! connection itself is perfectly healthy — so Clash's own fallback/url-test
//! groups, which only probe connectivity, never notice. When the app hits
//! that refusal it asks the controller to move the selector group to
//! another node and retries, instead of leaving the user to switch by hand.
//!
//! Transport: Clash Verge Rev on Windows serves the controller API over a
//! named pipe (`\\.\pipe\verge-mihomo-*`, no secret needed) and only opens
//! the TCP controller (127.0.0.1:9097) when the user enables it. Try the
//! pipe first, then TCP. No secret is read or stored; if TCP demands one,
//! rotation simply does not happen and the original error stands.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Minimum gap between two rotations, so a burst of failing videos cannot
/// churn through the whole node list.
const COOLDOWN: Duration = Duration::from_secs(3);
/// After this long without a rotation the tried-node memory resets: an exit
/// flagged an hour ago may well be clean again.
const TRIED_RESET: Duration = Duration::from_secs(600);
/// Hard cap for one rotation attempt (pipe opens can block).
const ROTATE_TIMEOUT: Duration = Duration::from_secs(6);

struct RotateState {
    last: Option<Instant>,
    tried: HashSet<String>,
    tried_regions: HashSet<String>,
}

fn state() -> &'static parking_lot::Mutex<RotateState> {
    static STATE: OnceLock<parking_lot::Mutex<RotateState>> = OnceLock::new();
    STATE.get_or_init(|| {
        parking_lot::Mutex::new(RotateState { last: None, tried: HashSet::new(), tried_regions: HashSet::new() })
    })
}

/// Move the Clash selector group to a fresh node. Returns true when the
/// switch was accepted and the caller should retry. Never blocks longer
/// than [`ROTATE_TIMEOUT`]; failures are logged by kind only.
static PLAYBACK_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Mark whether a video stream has resolved and playback is starting.
/// While active, rotation is suppressed: switching exit mid-playback
/// breaks mpv's live connections (diag 2026-12-17).
pub fn set_playback_active(active: bool) {
    PLAYBACK_ACTIVE.store(active, std::sync::atomic::Ordering::SeqCst);
}

pub fn rotate_exit(reason: &str) -> bool {
    if PLAYBACK_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        super::http::diag_log(&format!(
            "clash rotate skipped ({reason}): playback active"
        ));
        return false;
    }
    {
        // Wait out the cooldown instead of giving up: returning false made
        // the caller abandon its retry budget, so a video opened right
        // after another rotation spun and landed on the blocked page
        // without ever trying a fresh exit (diag 2026-12-17).
        loop {
            let wait = {
                let mut st = state().lock();
                match st.last {
                    Some(last) if last.elapsed() < COOLDOWN => {
                        Some(COOLDOWN - last.elapsed())
                    }
                    Some(last) => {
                        if last.elapsed() > TRIED_RESET {
                            st.tried.clear();
                            st.tried_regions.clear();
                        }
                        st.last = Some(Instant::now());
                        None
                    }
                    None => {
                        st.last = Some(Instant::now());
                        None
                    }
                }
            };
            match wait {
                Some(d) => std::thread::sleep(d),
                None => break,
            }
        }
    }
    let (tried, tried_regions): (HashSet<String>, HashSet<String>) = {
        let st = state().lock();
        (st.tried.clone(), st.tried_regions.clone())
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(rotate_inner(&tried, &tried_regions));
    });
    match rx.recv_timeout(ROTATE_TIMEOUT) {
        Ok(Ok((group, from, to))) => {
            let mut st = state().lock();
            st.tried.insert(from.clone());
            st.tried.insert(to.clone());
            st.tried_regions.insert(region_of(&from));
            st.tried_regions.insert(region_of(&to));
            super::http::diag_log(&format!(
                "clash rotate ({reason}): {group} {from} -> {to}"
            ));
            true
        }
        Ok(Err(kind)) => {
            super::http::diag_log(&format!("clash rotate failed ({reason}): {kind}"));
            false
        }
        Err(_) => {
            super::http::diag_log(&format!("clash rotate failed ({reason}): timeout"));
            false
        }
    }
}

fn rotate_inner(tried: &HashSet<String>, tried_regions: &HashSet<String>) -> Result<(String, String, String), String> {
    let body = controller_request("GET", "/proxies", None)?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|_| "bad-json".to_string())?;
    let proxies = json
        .get("proxies")
        .and_then(|p| p.as_object())
        .ok_or("no-proxies")?;
    let (group, from, to) = pick_candidate(proxies, tried, tried_regions).ok_or("no-candidate")?;
    let payload = serde_json::json!({ "name": to }).to_string();
    let path = format!("/proxies/{}", percent_encode(&group));
    controller_request("PUT", &path, Some(&payload))?;
    Ok((group, from, to))
}

/// Choose the selector group and the next node in it. Prefers the 良心云
/// group (the one YouTube traffic is routed through on this setup), then
/// PROXY, then any other selector with several nodes. GLOBAL is never
/// rotated: it would move every application's traffic, not just ours.
fn pick_candidate(
    proxies: &serde_json::Map<String, serde_json::Value>,
    tried: &HashSet<String>,
    tried_regions: &HashSet<String>,
) -> Option<(String, String, String)> {
    let mut groups: Vec<&String> = proxies
        .iter()
        .filter(|(name, v)| {
            v.get("type").and_then(|t| t.as_str()) == Some("Selector")
                && name.as_str() != "GLOBAL"
                && v.get("all").and_then(|a| a.as_array()).is_some_and(|a| a.len() > 3)
        })
        .map(|(name, _)| name)
        .collect();
    groups.sort_by_key(|name| match name.as_str() {
        "良心云" => 0,
        "PROXY" => 1,
        _ => 2,
    });
    for group in groups {
        let entry = &proxies[group];
        let now = entry.get("now").and_then(|n| n.as_str()).unwrap_or("");
        let Some(all) = entry.get("all").and_then(|a| a.as_array()) else {
            continue;
        };
        let mut candidates: Vec<(bool, bool, bool, u64, String)> = all
            .iter()
            .filter_map(|n| n.as_str())
            .filter(|name| {
                *name != now
                    && !tried.contains(*name)
                    && !is_info_node(name)
                    && !matches!(*name, "DIRECT" | "REJECT" | "PASS" | "COMPATIBLE")
            })
            .filter(|name| {
                // Skip nested groups; only real exit nodes.
                proxies
                    .get(*name)
                    .and_then(|v| v.get("type"))
                    .and_then(|t| t.as_str())
                    .is_none_or(|t| !matches!(t, "Selector" | "URLTest" | "Fallback" | "LoadBalance"))
            })
            .map(|name| {
                let node = proxies.get(name);
                let alive = node
                    .and_then(|v| v.get("alive"))
                    .and_then(|a| a.as_bool())
                    .unwrap_or(false);
                let delay = node
                    .and_then(|v| v.get("history"))
                    .and_then(|h| h.as_array())
                    .and_then(|h| h.last())
                    .and_then(|h| h.get("delay"))
                    .and_then(|d| d.as_u64())
                    .filter(|d| *d > 0)
                    .unwrap_or(9_999);
                (alive, tried_regions.contains(&region_of(name)), region_of(name) == region_of(now), delay, name.to_string())
            })
            .collect();
        // Alive first, then a region not yet tried this session, then a
        // different region than current, then lowest measured delay.
        // Flagged exits cluster by region/provider segment, and the
        // lowest-delay nodes are all in the same few nearby regions
        // (Singapore/Japan/Hong Kong): without the tried-region memory
        // rotation cycles inside that cluster forever and never reaches
        // a clean far region (Taiwan/US/UK).
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
        });
        if let Some((_, _, _, _, to)) = candidates.into_iter().next() {
            return Some((group.clone(), now.to_string(), to));
        }
    }
    None
}

/// Region label of a node name: text before 高速/专线/节点 etc, emoji and
/// digits stripped （新加坡高速05 -> 新加坡， 台湾高速02 -> 台湾）.
fn region_of(name: &str) -> String {
    let cut = ["高速", "专线", "节点", "BGP", "|", " "]
        .iter()
        .filter_map(|m| name.find(m))
        .min()
        .unwrap_or(name.len());
    name[..cut]
        .chars()
        .filter(|c| !c.is_ascii_digit() && !c.is_ascii_punctuation())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Subscription info entries masquerading as nodes （剩余流量/到期时间/…).
fn is_info_node(name: &str) -> bool {
    const MARKERS: [&str; 10] = [
        "剩余", "流量", "到期", "过期", "官网", "订阅", "重置", "套餐", "距离", "更新",
    ];
    MARKERS.iter().any(|m| name.contains(m))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One HTTP/1.0 request to the controller; returns the body on 2xx.
fn controller_request(method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    let mut req = format!("{method} {path} HTTP/1.0\r\nHost: localhost\r\n");
    if let Some(body) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    if let Some(body) = body {
        req.push_str(body);
    }
    let raw = pipe_request(&req)
        .or_else(|_| tcp_request(&req))
        .map_err(|_| "controller-unreachable".to_string())?;
    parse_response(&raw)
}

fn parse_response(raw: &str) -> Result<String, String> {
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| "bad-response".to_string())?;
    let status: u32 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| "bad-response".to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!("http-{status}"));
    }
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        Ok(dechunk(body))
    } else {
        Ok(body.to_string())
    }
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, after)) = rest.split_once("\r\n") else { break };
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else { break };
        if size == 0 || after.len() < size {
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    out
}

#[cfg(windows)]
fn pipe_request(req: &str) -> std::io::Result<String> {
    // Enumerate the pipe namespace for the mihomo controller pipe; its
    // suffix is a per-install hash that changes across reinstalls.
    let mut last_err = None;
    let entries = std::fs::read_dir(r"\\.\pipe\")?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("verge-mihomo-") {
            continue;
        }
        let path = format!(r"\\.\pipe\{name}");
        match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(mut pipe) => {
                pipe.write_all(req.as_bytes())?;
                let mut resp = String::new();
                pipe.read_to_string(&mut resp)?;
                if !resp.is_empty() {
                    return Ok(resp);
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no mihomo pipe")
    }))
}

#[cfg(not(windows))]
fn pipe_request(_req: &str) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "named pipes are Windows-only",
    ))
}

fn tcp_request(req: &str) -> std::io::Result<String> {
    let addr: std::net::SocketAddr = "127.0.0.1:9097".parse().expect("static addr");
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(req.as_bytes())?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp)?;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(json: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        json["proxies"].as_object().unwrap().clone()
    }

    #[test]
    fn picks_lowest_delay_alive_node_in_preferred_group() {
        let p = proxies(serde_json::json!({"proxies": {
            "良心云": {"type": "Selector", "now": "新加坡05", "all": ["新加坡05", "日本04", "美国01", "剩余流量：511 GB"]},
            "新加坡05": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 80}]},
            "日本04": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 120}]},
            "美国01": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 60}]},
            "剩余流量：511 GB": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 1}]}
        }}));
        let (group, from, to) = pick_candidate(&p, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(group, "良心云");
        assert_eq!(from, "新加坡05");
        assert_eq!(to, "美国01");
    }

    #[test]
    fn skips_tried_and_dead_nodes() {
        let p = proxies(serde_json::json!({"proxies": {
            "良心云": {"type": "Selector", "now": "A", "all": ["A", "B", "C", "D"]},
            "A": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 50}]},
            "B": {"type": "Shadowsocks", "alive": false, "history": [{"delay": 10}]},
            "C": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 90}]},
            "D": {"type": "Shadowsocks", "alive": true, "history": [{"delay": 70}]}
        }}));
        let tried: HashSet<String> = ["D".to_string()].into_iter().collect();
        let (_, _, to) = pick_candidate(&p, &tried, &HashSet::new()).unwrap();
        assert_eq!(to, "C");
    }

    #[test]
    fn prefers_untried_region_over_low_delay_tried_region() {
        let p = proxies(serde_json::json!({"proxies": {
            "良心云": {"type": "Selector", "now": "新加坡05", "all": ["新加坡05", "日本04", "香港02", "台湾01"]},
            "新加坡05": {"type": "Vless", "alive": true, "history": [{"delay": 90}]},
            "日本04": {"type": "Vless", "alive": true, "history": [{"delay": 105}]},
            "香港02": {"type": "Vless", "alive": true, "history": [{"delay": 109}]},
            "台湾01": {"type": "Vless", "alive": true, "history": [{"delay": 410}]}
        }}));
        let tried_regions: HashSet<String> =
            ["新加坡".to_string(), "日本".to_string(), "香港".to_string()]
                .into_iter()
                .collect();
        let (_, _, to) = pick_candidate(&p, &HashSet::new(), &tried_regions).unwrap();
        assert_eq!(to, "台湾01");
    }

    #[test]
    fn never_rotates_global() {
        let p = proxies(serde_json::json!({"proxies": {
            "GLOBAL": {"type": "Selector", "now": "A", "all": ["A", "B", "C", "D"]},
            "A": {"type": "Shadowsocks", "alive": true, "history": []},
            "B": {"type": "Shadowsocks", "alive": true, "history": []},
            "C": {"type": "Shadowsocks", "alive": true, "history": []},
            "D": {"type": "Shadowsocks", "alive": true, "history": []}
        }}));
        assert!(pick_candidate(&p, &HashSet::new(), &HashSet::new()).is_none());
    }

    #[test]
    fn parses_chunked_response() {
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap(), "hello world");
        assert_eq!(
            parse_response("HTTP/1.1 401 Unauthorized\r\n\r\n{}").unwrap_err(),
            "http-401"
        );
    }
}

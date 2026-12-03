use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};
use tungstenite::{Message, client};

pub const DEFAULT_CDP_PORT: u16 = 9222;
const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MIN_IO_TIMEOUT: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CdpOptions {
    pub allow_cdp_fallback: bool,
    pub cdp_port: Option<u16>,
    pub cdp_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpError {
    pub message: String,
    pub hint: String,
}

impl CdpError {
    pub fn new(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: hint.into(),
        }
    }
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CdpError {}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CdpTarget {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    pub web_socket_debugger_url: Option<String>,
}

pub fn default_cdp_optin_hint() -> String {
    "Chromium window returned a thin UIA tree. To enable opt-in CDP accessibility fallback, \
     launch the app with --remote-debugging-port=9222 and pass allow_cdp_fallback=true, cdp_port, \
     or cdp_url (restricted to localhost / 127.0.0.1)."
        .to_string()
}

/// Validate that `endpoint` is a loopback `http://(localhost|127.0.0.1):<port>` URL.
pub fn validate_loopback_http_endpoint(endpoint: &str) -> Result<(String, SocketAddr), CdpError> {
    let trimmed = endpoint.trim();
    let Some(rest) = trimmed
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])
    else {
        return Err(CdpError::new(
            "CDP URL must use http:// and target localhost or 127.0.0.1",
            "Pass a loopback URL such as http://127.0.0.1:9222 or http://localhost:9222.",
        ));
    };

    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return Err(CdpError::new(
            "Invalid CDP endpoint",
            "Use http://127.0.0.1:<port> or http://localhost:<port> without path or credentials.",
        ));
    }

    let (host, port) = parse_loopback_host_port(authority)?;
    let normalized = format!("http://{host}:{port}");
    Ok((normalized, SocketAddr::from(([127, 0, 0, 1], port))))
}

/// Validate that `ws_url` is a loopback `ws://(localhost|127.0.0.1):<port>/...` URL.
pub fn validate_loopback_ws_url(ws_url: &str) -> Result<SocketAddr, CdpError> {
    let trimmed = ws_url.trim();
    let Some(rest) = trimmed
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("ws://"))
        .map(|_| &trimmed[5..])
    else {
        return Err(CdpError::new(
            "CDP WebSocket URL must use ws:// and target localhost or 127.0.0.1",
            "Ensure DevTools advertises a local ws://127.0.0.1:<port>/devtools/... URL.",
        ));
    };

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return Err(CdpError::new(
            "Invalid CDP WebSocket URL",
            "Ensure DevTools advertises ws://127.0.0.1:<port>/devtools/page/<id>.",
        ));
    }

    let (_, port) = parse_loopback_host_port(authority)?;
    Ok(SocketAddr::from(([127, 0, 0, 1], port)))
}

fn parse_loopback_host_port(authority: &str) -> Result<(String, u16), CdpError> {
    let Some((host_raw, port_raw)) = authority.rsplit_once(':') else {
        return Err(CdpError::new(
            "CDP endpoint must include an explicit numeric port",
            "Specify a loopback port, for example http://127.0.0.1:9222.",
        ));
    };

    let host = host_raw.to_ascii_lowercase();
    if host != "127.0.0.1" && host != "localhost" {
        return Err(CdpError::new(
            "Refusing non-loopback CDP host",
            "CDP connections are restricted to localhost and 127.0.0.1.",
        ));
    }

    let port = port_raw
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| {
            CdpError::new(
                "Invalid CDP port",
                "Specify a valid TCP port in range 1..=65535.",
            )
        })?;

    Ok((host, port))
}

/// Resolve which CDP HTTP endpoint (if any) should be queried for a thin Chromium snapshot.
///
/// Precedence:
/// 1. Explicit `cdp_url` (validated for `localhost` / `127.0.0.1`).
/// 2. Explicit `cdp_port` (bound strictly to `127.0.0.1`).
/// 3. Only when `allow_cdp_fallback` is `true`:
///    - `AGENT_DESKTOP_CDP_URL`
///    - `CDP_URL`
///    - default `http://127.0.0.1:9222`
pub fn resolve_cdp_endpoint(
    options: &CdpOptions,
) -> Result<Option<(String, SocketAddr)>, CdpError> {
    let agent_env = std::env::var("AGENT_DESKTOP_CDP_URL").ok();
    let cdp_env = std::env::var("CDP_URL").ok();
    resolve_cdp_endpoint_with_env(options, agent_env.as_deref(), cdp_env.as_deref())
}

pub fn resolve_cdp_endpoint_with_env(
    options: &CdpOptions,
    agent_cdp_url: Option<&str>,
    cdp_url_env: Option<&str>,
) -> Result<Option<(String, SocketAddr)>, CdpError> {
    if let Some(url) = options
        .cdp_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return validate_loopback_http_endpoint(url).map(Some);
    }
    if let Some(port) = options.cdp_port {
        if port == 0 {
            return Err(CdpError::new(
                "Invalid cdp_port 0",
                "Specify a valid loopback port in range 1..=65535.",
            ));
        }
        return Ok(Some((
            format!("http://127.0.0.1:{port}"),
            SocketAddr::from(([127, 0, 0, 1], port)),
        )));
    }
    if !options.allow_cdp_fallback {
        return Ok(None);
    }

    if let Some(url) = agent_cdp_url.map(str::trim).filter(|s| !s.is_empty()) {
        return validate_loopback_http_endpoint(url).map(Some);
    }
    if let Some(url) = cdp_url_env.map(str::trim).filter(|s| !s.is_empty()) {
        return validate_loopback_http_endpoint(url).map(Some);
    }

    Ok(Some((
        format!("http://127.0.0.1:{DEFAULT_CDP_PORT}"),
        SocketAddr::from(([127, 0, 0, 1], DEFAULT_CDP_PORT)),
    )))
}

fn remaining_timeout(deadline: Instant) -> Result<Duration, CdpError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(CdpError::new(
            "CDP operation timed out before completion",
            default_cdp_optin_hint(),
        ));
    }
    Ok(deadline.saturating_duration_since(now).max(MIN_IO_TIMEOUT))
}

pub fn list_targets(endpoint: &str, timeout: Duration) -> Result<Vec<CdpTarget>, String> {
    list_targets_checked(endpoint, timeout).map_err(|e| e.message)
}

pub fn list_targets_checked(endpoint: &str, timeout: Duration) -> Result<Vec<CdpTarget>, CdpError> {
    let (_, addr) = validate_loopback_http_endpoint(endpoint)?;
    let deadline = Instant::now() + timeout.max(MIN_IO_TIMEOUT);

    let connect_budget = remaining_timeout(deadline)?;
    let mut stream = TcpStream::connect_timeout(&addr, connect_budget).map_err(|e| {
        CdpError::new(
            format!("Failed to connect to CDP endpoint {endpoint}: {e}"),
            "Start Chromium/Edge/Electron with --remote-debugging-port=9222 (or pass the active port via cdp_port/cdp_url).",
        )
    })?;

    let io_budget = remaining_timeout(deadline)?;
    stream.set_write_timeout(Some(io_budget)).map_err(|e| {
        CdpError::new(
            format!("CDP socket write timeout error: {e}"),
            default_cdp_optin_hint(),
        )
    })?;
    stream.set_read_timeout(Some(io_budget)).map_err(|e| {
        CdpError::new(
            format!("CDP socket read timeout error: {e}"),
            default_cdp_optin_hint(),
        )
    })?;

    let req = format!(
        "GET /json/list HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        addr
    );
    stream.write_all(req.as_bytes()).map_err(|e| {
        CdpError::new(
            format!("Failed to write CDP /json/list request: {e}"),
            default_cdp_optin_hint(),
        )
    })?;

    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut expected_content_len: Option<usize> = None;
    let mut is_chunked = false;

    loop {
        let step_budget = remaining_timeout(deadline)?;
        stream.set_read_timeout(Some(step_budget)).map_err(|e| {
            CdpError::new(
                format!("CDP socket read timeout error: {e}"),
                default_cdp_optin_hint(),
            )
        })?;

        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if response.len().saturating_add(n) > MAX_HTTP_RESPONSE_BYTES {
                    return Err(CdpError::new(
                        "CDP /json/list response exceeded maximum allowed size",
                        default_cdp_optin_hint(),
                    ));
                }
                response.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(split) = response.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = split + 4;
                    header_end = Some(end);
                    let header = String::from_utf8_lossy(&response[..split]);
                    if !header
                        .lines()
                        .next()
                        .is_some_and(|line| line.contains(" 200 "))
                    {
                        return Err(CdpError::new(
                            format!("DevTools /json/list returned non-200 status"),
                            default_cdp_optin_hint(),
                        ));
                    }
                    expected_content_len = parse_content_length(&header);
                    is_chunked = has_chunked_encoding(&header);
                }
                if let Some(end) = header_end {
                    let body = &response[end..];
                    if let Some(cl) = expected_content_len
                        && body.len() >= cl
                    {
                        break;
                    }
                    if is_chunked && body.windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(CdpError::new(
                        "Timed out reading DevTools /json/list response",
                        default_cdp_optin_hint(),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(CdpError::new(
                    format!("Failed reading DevTools /json/list response: {err}"),
                    default_cdp_optin_hint(),
                ));
            }
        }
    }

    let end = header_end.ok_or_else(|| {
        CdpError::new(
            "Invalid HTTP response from DevTools /json/list",
            default_cdp_optin_hint(),
        )
    })?;
    let raw_body = &response[end..];
    let body_owned;
    let body_slice = if is_chunked {
        body_owned = decode_chunked_body(raw_body)?;
        body_owned.as_slice()
    } else if let Some(cl) = expected_content_len {
        let len = cl.min(raw_body.len());
        &raw_body[..len]
    } else {
        raw_body
    };

    serde_json::from_slice(body_slice).map_err(|e| {
        CdpError::new(
            format!("Failed to parse DevTools /json/list JSON: {e}"),
            default_cdp_optin_hint(),
        )
    })
}

fn parse_content_length(headers: &str) -> Option<usize> {
    headers.lines().skip(1).find_map(|line| {
        let (name, val) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            val.trim().parse::<usize>().ok()
        } else {
            None
        }
    })
}

fn has_chunked_encoding(headers: &str) -> bool {
    headers.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, val)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
        })
    })
}

fn decode_chunked_body(mut raw: &[u8]) -> Result<Vec<u8>, CdpError> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = raw.windows(2).position(|w| w == b"\r\n") else {
            return Err(CdpError::new(
                "Malformed chunked DevTools /json/list response",
                default_cdp_optin_hint(),
            ));
        };
        let size_line = String::from_utf8_lossy(&raw[..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| {
            CdpError::new(
                "Malformed chunk size in DevTools /json/list response",
                default_cdp_optin_hint(),
            )
        })?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            break;
        }
        if raw.len() < size + 2 {
            return Err(CdpError::new(
                "Truncated chunked DevTools /json/list response",
                default_cdp_optin_hint(),
            ));
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
    Ok(out)
}

fn is_devtools_or_worker_target(target: &CdpTarget) -> bool {
    let url_lower = target.url.trim().to_ascii_lowercase();
    if url_lower.starts_with("devtools://") || url_lower.starts_with("chrome-devtools://") {
        return true;
    }
    let kind = target.target_type.trim().to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "devtools" | "service_worker" | "background_page" | "worker" | "shared_worker"
    )
}

fn strip_browser_suffix(title: &str) -> &str {
    let trimmed = title.trim();
    for suffix in [
        " - Google Chrome",
        " - Microsoft Edge",
        " - Brave",
        " - Chromium",
        " - Visual Studio Code",
        " - Electron",
        " \u{2014} Google Chrome",
        " \u{2014} Microsoft Edge",
        " \u{2014} Brave",
        " \u{2014} Chromium",
        " \u{2014} Visual Studio Code",
    ] {
        if trimmed.len() >= suffix.len() {
            let split_at = trimmed.len() - suffix.len();
            if trimmed.is_char_boundary(split_at)
                && trimmed[split_at..].eq_ignore_ascii_case(suffix)
            {
                return trimmed[..split_at].trim();
            }
        }
    }
    trimmed
}

fn target_match_score(target: &CdpTarget, window_title: &str) -> u8 {
    let t_norm = target.title.trim().to_ascii_lowercase();
    if t_norm.is_empty() {
        return 0;
    }
    let raw_norm = window_title.trim().to_ascii_lowercase();
    let stripped_norm = strip_browser_suffix(window_title).to_ascii_lowercase();

    if t_norm == raw_norm || (!stripped_norm.is_empty() && t_norm == stripped_norm) {
        4
    } else if raw_norm.starts_with(&format!("{t_norm} - "))
        || raw_norm.starts_with(&format!("{t_norm} \u{2014} "))
    {
        3
    } else if !stripped_norm.is_empty()
        && (stripped_norm.contains(&t_norm) || t_norm.contains(&stripped_norm))
    {
        2
    } else {
        0
    }
}

/// Select the DevTools target matching `window_title`, excluding DevTools and worker targets.
pub fn select_target<'a>(
    targets: &'a [CdpTarget],
    window_title: &str,
) -> Result<&'a CdpTarget, CdpError> {
    let eligible: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| {
            t.web_socket_debugger_url
                .as_deref()
                .is_some_and(|ws| !ws.trim().is_empty())
                && !is_devtools_or_worker_target(t)
        })
        .collect();

    let page_targets: Vec<&CdpTarget> = eligible
        .iter()
        .copied()
        .filter(|t| t.target_type.trim().eq_ignore_ascii_case("page"))
        .collect();
    if page_targets.is_empty() {
        return Err(CdpError::new(
            "No debuggable CDP page target with a WebSocket debugger URL was found",
            "Ensure the target Chromium page is open and DevTools debugging is active on a loopback port.",
        ));
    }

    let scored: Vec<(&CdpTarget, u8)> = page_targets
        .iter()
        .copied()
        .map(|t| (t, target_match_score(t, window_title)))
        .collect();
    let max_score = scored.iter().map(|(_, s)| *s).max().unwrap_or(0);

    if max_score > 0 {
        let best: Vec<&CdpTarget> = scored
            .into_iter()
            .filter_map(|(t, s)| (s == max_score).then_some(t))
            .collect();
        if best.len() == 1 {
            return Ok(best[0]);
        }
        return Err(ambiguous_target_error(&best, window_title));
    }

    if page_targets.len() == 1 {
        return Ok(page_targets[0]);
    }

    Err(ambiguous_target_error(&page_targets, window_title))
}

fn ambiguous_target_error(candidates: &[&CdpTarget], _window_title: &str) -> CdpError {
    CdpError::new(
        format!(
            "Ambiguous CDP target match: {} candidate tabs matched",
            candidates.len()
        ),
        "Close other tabs or use a more specific browser window title.",
    )
}

/// Connect to a loopback DevTools WebSocket target and invoke `Accessibility.getFullAXTree`.
pub fn fetch_ax_tree(ws_url: &str, timeout: Duration) -> Result<Vec<Value>, CdpError> {
    let addr = validate_loopback_ws_url(ws_url)?;
    let deadline = Instant::now() + timeout.max(MIN_IO_TIMEOUT);

    let connect_budget = remaining_timeout(deadline)?;
    let stream = TcpStream::connect_timeout(&addr, connect_budget).map_err(|e| {
        CdpError::new(
            format!(
                "Failed to connect to loopback CDP WebSocket port {}: {e}",
                addr.port()
            ),
            default_cdp_optin_hint(),
        )
    })?;
    let io_budget = remaining_timeout(deadline)?;
    stream.set_write_timeout(Some(io_budget)).map_err(|e| {
        CdpError::new(
            format!("CDP WebSocket write timeout error: {e}"),
            default_cdp_optin_hint(),
        )
    })?;
    stream.set_read_timeout(Some(io_budget)).map_err(|e| {
        CdpError::new(
            format!("CDP WebSocket read timeout error: {e}"),
            default_cdp_optin_hint(),
        )
    })?;

    let (mut socket, _) = client(ws_url, stream).map_err(|e| {
        CdpError::new(
            format!(
                "CDP WebSocket handshake failed on loopback port {}: {e}",
                addr.port()
            ),
            default_cdp_optin_hint(),
        )
    })?;

    let req = json!({
        "id": 1,
        "method": "Accessibility.getFullAXTree",
        "params": {}
    })
    .to_string();
    socket.send(Message::Text(req)).map_err(|e| {
        CdpError::new(
            format!("Failed sending CDP Accessibility.getFullAXTree request: {e}"),
            default_cdp_optin_hint(),
        )
    })?;

    loop {
        let step_budget = remaining_timeout(deadline)?;
        socket
            .get_mut()
            .set_read_timeout(Some(step_budget))
            .map_err(|e| {
                CdpError::new(
                    format!("CDP WebSocket read timeout error: {e}"),
                    default_cdp_optin_hint(),
                )
            })?;

        match socket.read() {
            Ok(Message::Text(text)) => {
                let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                    CdpError::new(
                        format!("Invalid JSON frame from CDP WebSocket: {e}"),
                        default_cdp_optin_hint(),
                    )
                })?;
                if parsed.get("id").and_then(Value::as_i64) != Some(1) {
                    continue;
                }
                if let Some(err) = parsed.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown CDP protocol error");
                    return Err(CdpError::new(
                        format!("CDP Accessibility.getFullAXTree returned error: {msg}"),
                        default_cdp_optin_hint(),
                    ));
                }
                let nodes = parsed
                    .pointer("/result/nodes")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| {
                        CdpError::new(
                            "CDP Accessibility.getFullAXTree response missing result.nodes",
                            default_cdp_optin_hint(),
                        )
                    })?;
                let _ = socket.close(None);
                return Ok(nodes);
            }
            Ok(Message::Ping(payload)) => {
                let _ = socket.send(Message::Pong(payload));
            }
            Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => continue,
            Ok(Message::Binary(_)) => continue,
            Ok(Message::Close(_)) => {
                return Err(CdpError::new(
                    "CDP WebSocket closed before returning Accessibility.getFullAXTree result",
                    default_cdp_optin_hint(),
                ));
            }
            Err(tungstenite::Error::Io(ref io_err))
                if matches!(io_err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                if Instant::now() >= deadline {
                    return Err(CdpError::new(
                        "Timed out waiting for CDP Accessibility.getFullAXTree response",
                        default_cdp_optin_hint(),
                    ));
                }
            }
            Err(err) => {
                return Err(CdpError::new(
                    format!("CDP WebSocket read error: {err}"),
                    default_cdp_optin_hint(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use tungstenite::accept;

    fn target(id: &str, title: &str, url: &str, target_type: &str, ws: Option<&str>) -> CdpTarget {
        CdpTarget {
            id: id.into(),
            title: title.into(),
            url: url.into(),
            target_type: target_type.into(),
            web_socket_debugger_url: ws.map(str::to_string),
        }
    }

    #[test]
    fn resolves_endpoint_in_documented_precedence_and_enforces_loopback() {
        // Default disabled -> None even if env vars exist.
        let opts_disabled = CdpOptions::default();
        assert_eq!(
            resolve_cdp_endpoint_with_env(
                &opts_disabled,
                Some("http://127.0.0.1:9333"),
                Some("http://127.0.0.1:9444"),
            )
            .unwrap(),
            None
        );

        // Explicit cdp_url beats cdp_port and env.
        let opts_url = CdpOptions {
            allow_cdp_fallback: true,
            cdp_port: Some(9555),
            cdp_url: Some("http://localhost:9111/".into()),
        };
        let (ep, addr) =
            resolve_cdp_endpoint_with_env(&opts_url, Some("http://127.0.0.1:9333"), None)
                .unwrap()
                .unwrap();
        assert_eq!(ep, "http://localhost:9111");
        assert_eq!(addr.port(), 9111);

        // Explicit cdp_port beats env even when allow_cdp_fallback is false.
        let opts_port = CdpOptions {
            allow_cdp_fallback: false,
            cdp_port: Some(9223),
            cdp_url: None,
        };
        let (ep, addr) =
            resolve_cdp_endpoint_with_env(&opts_port, Some("http://127.0.0.1:9333"), None)
                .unwrap()
                .unwrap();
        assert_eq!(ep, "http://127.0.0.1:9223");
        assert_eq!(addr.port(), 9223);

        // Fallback enabled checks AGENT_DESKTOP_CDP_URL -> CDP_URL -> 9222.
        let opts_fb = CdpOptions {
            allow_cdp_fallback: true,
            cdp_port: None,
            cdp_url: None,
        };
        let (ep1, _) = resolve_cdp_endpoint_with_env(
            &opts_fb,
            Some("http://127.0.0.1:9333"),
            Some("http://127.0.0.1:9444"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ep1, "http://127.0.0.1:9333");

        let (ep2, _) = resolve_cdp_endpoint_with_env(&opts_fb, None, Some("http://127.0.0.1:9444"))
            .unwrap()
            .unwrap();
        assert_eq!(ep2, "http://127.0.0.1:9444");

        let (ep3, addr3) = resolve_cdp_endpoint_with_env(&opts_fb, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(ep3, "http://127.0.0.1:9222");
        assert_eq!(addr3.port(), 9222);

        // Non-loopback host must be rejected.
        let opts_remote = CdpOptions {
            allow_cdp_fallback: false,
            cdp_port: None,
            cdp_url: Some("http://example.com:9222".into()),
        };
        assert!(resolve_cdp_endpoint_with_env(&opts_remote, None, None).is_err());
    }

    #[test]
    fn malformed_unicode_endpoint_schemes_are_rejected_without_panicking() {
        assert!(validate_loopback_http_endpoint("123456éhttp://127.0.0.1:9222").is_err());
        assert!(validate_loopback_ws_url("1234éws://127.0.0.1:9222/devtools/page/1").is_err());
    }

    #[test]
    fn rejected_endpoints_do_not_echo_credentials() {
        let http =
            validate_loopback_http_endpoint("http://user:secret@127.0.0.1:9222").unwrap_err();
        let ws = validate_loopback_ws_url("ws://user:secret@127.0.0.1:9222/devtools/page/token")
            .unwrap_err();

        assert!(!http.message.contains("secret"));
        assert!(!ws.message.contains("secret"));
    }

    #[test]
    fn select_target_filters_devtools_matches_title_and_reports_ambiguity() {
        let targets = vec![
            target(
                "dt",
                "DevTools - Docs",
                "devtools://devtools/bundled/inspector.html",
                "page",
                Some("ws://127.0.0.1:9222/devtools/page/dt"),
            ),
            target(
                "sw",
                "Service Worker",
                "https://example.com/sw.js",
                "service_worker",
                Some("ws://127.0.0.1:9222/devtools/page/sw"),
            ),
            target(
                "p1",
                "Inbox - Mail",
                "https://mail.example.com",
                "page",
                Some("ws://127.0.0.1:9222/devtools/page/p1"),
            ),
            target(
                "p2",
                "Docs Portal",
                "https://docs.example.com",
                "page",
                Some("ws://127.0.0.1:9222/devtools/page/p2"),
            ),
        ];

        let chosen = select_target(&targets, "Docs Portal - Google Chrome").unwrap();
        assert_eq!(chosen.id, "p2");

        // Tied / ambiguous tabs return an ambiguity error with hint.
        let ambiguous = vec![
            target(
                "a1",
                "Dashboard",
                "https://app.local/one",
                "page",
                Some("ws://127.0.0.1:9222/devtools/page/a1"),
            ),
            target(
                "a2",
                "Dashboard",
                "https://app.local/two",
                "page",
                Some("ws://127.0.0.1:9222/devtools/page/a2"),
            ),
        ];
        let err = select_target(&ambiguous, "Dashboard - Microsoft Edge").unwrap_err();
        assert!(
            err.message.to_ascii_lowercase().contains("ambiguous"),
            "expected ambiguity error, got: {}",
            err.message
        );
        assert!(!err.hint.is_empty());
    }

    #[test]
    fn select_target_rejects_browser_and_other_targets_without_a_page() {
        for target_type in ["browser", "service_worker"] {
            let targets = vec![target(
                "non-page",
                "Electron App",
                "https://example.com/",
                target_type,
                Some("ws://127.0.0.1:9222/devtools/browser/id"),
            )];

            let error = select_target(&targets, "Electron App")
                .expect_err("CDP fallback must never select a non-page target");
            assert!(
                error.message.contains("page target"),
                "expected missing-page error for {target_type}, got: {}",
                error.message
            );
        }
    }

    #[test]
    fn closed_port_returns_clean_error_with_hint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let endpoint = format!("http://127.0.0.1:{port}");
        let err = list_targets_checked(&endpoint, Duration::from_millis(300)).unwrap_err();
        assert!(err.message.contains(&port.to_string()));
        assert!(err.hint.contains("--remote-debugging-port"));
    }

    #[test]
    fn mock_cdp_http_and_websocket_roundtrip_returns_ax_nodes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            // 1. Handle HTTP GET /json/list
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let targets = json!([
                    {
                        "id": "dt1",
                        "title": "DevTools",
                        "url": "devtools://devtools/bundled/inspector.html",
                        "type": "devtools",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/dt1")
                    },
                    {
                        "id": "tab1",
                        "title": "Mock App",
                        "url": "http://127.0.0.1/app",
                        "type": "page",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/tab1")
                    }
                ])
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    targets.len(),
                    targets
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }

            // 2. Handle WebSocket Accessibility.getFullAXTree
            if let Ok((stream, _)) = listener.accept() {
                let mut ws = accept(stream).unwrap();
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(req["method"], "Accessibility.getFullAXTree");
                let id = req["id"].as_i64().unwrap();
                let reply = json!({
                    "id": id,
                    "result": {
                        "nodes": [
                            {
                                "nodeId": "1",
                                "ignored": false,
                                "backendDOMNodeId": 77,
                                "role": { "type": "role", "value": "button" },
                                "name": { "type": "computedString", "value": "Launch" }
                            }
                        ]
                    }
                })
                .to_string();
                ws.send(Message::Text(reply)).unwrap();
                let _ = ws.close(None);
            }
        });

        let endpoint = format!("http://127.0.0.1:{port}");
        let targets = list_targets_checked(&endpoint, Duration::from_secs(2)).unwrap();
        let target = select_target(&targets, "Mock App - Google Chrome").unwrap();
        assert_eq!(target.id, "tab1");

        let ws_url = target.web_socket_debugger_url.as_deref().unwrap();
        let nodes = fetch_ax_tree(ws_url, Duration::from_secs(2)).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["backendDOMNodeId"], 77);

        server.join().unwrap();
    }

    #[test]
    #[ignore = "requires a live local Chrome/Edge/Electron instance launched with --remote-debugging-port=9222"]
    fn live_local_cdp_9222_smoke() {
        let targets =
            list_targets_checked("http://127.0.0.1:9222", Duration::from_secs(2)).unwrap();
        assert!(!targets.is_empty());
        let first_page = targets
            .iter()
            .find(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
            .expect("at least one debuggable page target");
        let nodes = fetch_ax_tree(
            first_page.web_socket_debugger_url.as_deref().unwrap(),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(!nodes.is_empty());
    }
}

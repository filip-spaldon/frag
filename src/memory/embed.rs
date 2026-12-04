//! Pure `std::net::TcpStream` HTTP/1.1 client for local OpenAI-compatible
//! `/v1/embeddings` endpoints (Ollama, LM Studio) plus binary vector helpers.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 30_000;
const PROBE_TIMEOUT_MS: u64 = 300;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const MAX_TRAILER_BYTES: usize = 16 * 1024;
const MAX_TRAILER_LINES: usize = 64;

const OLLAMA_TAGS_URL: &str = "http://127.0.0.1:11434/api/tags";
const OLLAMA_EMBED_URL: &str = "http://127.0.0.1:11434/v1/embeddings";
const LMSTUDIO_MODELS_URL: &str = "http://127.0.0.1:1234/v1/models";
const LMSTUDIO_EMBED_URL: &str = "http://127.0.0.1:1234/v1/embeddings";

const PREFERRED_EMBED_MODELS: [&str; 4] = [
    "bge-m3",
    "nomic-embed-text",
    "mxbai-embed-large",
    "multilingual-e5",
];

/// Configuration for calling an OpenAI-compatible embeddings endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedConfig {
    pub endpoint: String,
    pub model: String,
    pub timeout_ms: u64,
    pub allow_remote: bool,
}

impl EmbedConfig {
    pub fn enabled(&self) -> bool {
        !self.endpoint.trim().is_empty() && !self.model.trim().is_empty()
    }
}

/// Detected local embedding server discovered by [`probe_local_servers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalServer {
    pub kind: &'static str,
    pub endpoint: String,
    pub models: Vec<String>,
    pub suggested_model: Option<String>,
}

#[derive(Serialize)]
struct EmbedOneRequest<'a> {
    model: &'a str,
    input: &'a str,
}

#[derive(Serialize)]
struct EmbedBatchRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedItem>,
}

#[derive(Deserialize)]
struct EmbedItem {
    embedding: Vec<f32>,
    #[serde(default)]
    index: Option<usize>,
}

#[derive(Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaModel>,
}

#[derive(Deserialize)]
struct OllamaModel {
    name: String,
}

#[derive(Deserialize)]
struct LmStudioModelsResponse {
    #[serde(default)]
    data: Vec<LmStudioModel>,
}

#[derive(Deserialize)]
struct LmStudioModel {
    id: String,
}

/// Embeds a single input string via `POST <endpoint>` (`data[0].embedding`).
pub fn embed_one(cfg: &EmbedConfig, text: &str) -> Result<Vec<f32>> {
    if !cfg.enabled() {
        bail!("embedding endpoint and model must be configured");
    }
    let req = EmbedOneRequest {
        model: cfg.model.trim(),
        input: text,
    };
    let payload = serde_json::to_vec(&req).context("failed to serialize embedding request")?;
    let timeout = effective_timeout(cfg.timeout_ms);
    let body = http_request(
        "POST",
        &cfg.endpoint,
        Some(&payload),
        timeout,
        cfg.allow_remote,
    )?;
    let resp: EmbedResponse =
        serde_json::from_slice(&body).context("failed to parse embedding response JSON")?;
    let item = resp
        .data
        .into_iter()
        .next()
        .context("embedding response missing data[0]")?;
    validate_embedding(&item.embedding)?;
    Ok(item.embedding)
}

/// Embeds a batch of strings via `POST <endpoint>`, ordering results by `index` when present.
pub fn embed_batch(cfg: &EmbedConfig, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
    if !cfg.enabled() {
        bail!("embedding endpoint and model must be configured");
    }
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let req = EmbedBatchRequest {
        model: cfg.model.trim(),
        input: texts,
    };
    let payload = serde_json::to_vec(&req).context("failed to serialize batch embedding request")?;
    let timeout = effective_timeout(cfg.timeout_ms);
    let body = http_request(
        "POST",
        &cfg.endpoint,
        Some(&payload),
        timeout,
        cfg.allow_remote,
    )?;
    let resp: EmbedResponse =
        serde_json::from_slice(&body).context("failed to parse batch embedding response JSON")?;
    if resp.data.len() != texts.len() {
        bail!(
            "embedding response count mismatch: expected {}, got {}",
            texts.len(),
            resp.data.len()
        );
    }

    let mut indexed: Vec<(usize, usize, Vec<f32>)> = Vec::with_capacity(resp.data.len());
    for (pos, item) in resp.data.into_iter().enumerate() {
        validate_embedding(&item.embedding)?;
        indexed.push((item.index.unwrap_or(pos), pos, item.embedding));
    }
    indexed.sort_by_key(|(idx, pos, _)| (*idx, *pos));
    Ok(indexed.into_iter().map(|(_, _, emb)| emb).collect())
}

/// Encodes an `f32` slice as tightly packed little-endian bytes.
pub fn encode_f32(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decodes little-endian `f32` bytes; returns `None` if empty or length is not a multiple of 4.
pub fn decode_f32(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for &chunk in bytes.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(chunk));
    }
    Some(out)
}

/// Computes cosine similarity in `[-1.0, 1.0]`, returning `0.0` on dimension mismatch or zero norm.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return 0.0;
        }
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return 0.0;
    }
    (dot / denom).clamp(-1.0, 1.0) as f32
}

/// Probes standard local Ollama and LM Studio ports for available embedding models.
pub fn probe_local_servers() -> Vec<LocalServer> {
    let timeout = Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut servers = Vec::new();
    if let Some(ollama) = probe_ollama(OLLAMA_TAGS_URL, OLLAMA_EMBED_URL, timeout) {
        servers.push(ollama);
    }
    if let Some(lmstudio) = probe_lmstudio(LMSTUDIO_MODELS_URL, LMSTUDIO_EMBED_URL, timeout) {
        servers.push(lmstudio);
    }
    servers
}

fn probe_ollama(tags_url: &str, embed_endpoint: &str, timeout: Duration) -> Option<LocalServer> {
    let body = http_request("GET", tags_url, None, timeout, false).ok()?;
    let parsed: OllamaTagsResponse = serde_json::from_slice(&body).ok()?;
    let models: Vec<String> = parsed.models.into_iter().map(|m| m.name).collect();
    let suggested_model = pick_suggested_model(&models);
    Some(LocalServer {
        kind: "ollama",
        endpoint: embed_endpoint.to_string(),
        models,
        suggested_model,
    })
}

fn probe_lmstudio(
    models_url: &str,
    embed_endpoint: &str,
    timeout: Duration,
) -> Option<LocalServer> {
    let body = http_request("GET", models_url, None, timeout, false).ok()?;
    let parsed: LmStudioModelsResponse = serde_json::from_slice(&body).ok()?;
    let models: Vec<String> = parsed.data.into_iter().map(|m| m.id).collect();
    let suggested_model = pick_suggested_model(&models);
    Some(LocalServer {
        kind: "lmstudio",
        endpoint: embed_endpoint.to_string(),
        models,
        suggested_model,
    })
}

fn pick_suggested_model(models: &[String]) -> Option<String> {
    for pref in PREFERRED_EMBED_MODELS {
        if let Some(found) = models.iter().find(|m| {
            let lower = m.to_ascii_lowercase();
            lower == pref || lower.starts_with(&format!("{pref}:"))
        }) {
            return Some(found.clone());
        }
        if let Some(found) = models
            .iter()
            .find(|m| m.to_ascii_lowercase().contains(pref))
        {
            return Some(found.clone());
        }
    }
    models
        .iter()
        .find(|m| {
            let lower = m.to_ascii_lowercase();
            lower.contains("embed") || lower.contains("bge")
        })
        .cloned()
}

fn validate_embedding(emb: &[f32]) -> Result<()> {
    if emb.is_empty() {
        bail!("embedding vector is empty");
    }
    if !emb.iter().all(|x| x.is_finite()) {
        bail!("embedding vector contains non-finite values");
    }
    Ok(())
}

fn effective_timeout(timeout_ms: u64) -> Duration {
    Duration::from_millis(timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
}

struct ParsedUrl {
    host: String,
    host_header: String,
    port: u16,
    path: String,
}

fn parse_http_url(raw: &str, allow_remote: bool) -> Result<ParsedUrl> {
    let url = raw.trim();
    if url.is_empty() {
        bail!("endpoint URL is empty");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("endpoint URL contains invalid whitespace or control characters");
    }
    let Some(scheme_prefix) = url.get(..7) else {
        bail!("invalid endpoint URL: expected http://");
    };
    if !scheme_prefix.eq_ignore_ascii_case("http://") {
        bail!("unsupported URL scheme: only http:// endpoints are allowed");
    }

    let rest = &url[7..];
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (
            &rest[..idx],
            rest[idx..].to_string(),
        ),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() {
        bail!("endpoint URL missing host");
    }
    if authority.contains('@') {
        bail!("endpoint URL must not contain userinfo");
    }

    let (host, port, host_header) = parse_authority(authority)?;
    if !allow_remote && !is_loopback_host(&host) {
        bail!("refusing non-loopback endpoint host '{host}' with allow_remote = false");
    }

    Ok(ParsedUrl {
        host,
        host_header,
        port,
        path,
    })
}

fn parse_authority(authority: &str) -> Result<(String, u16, String)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            bail!("unclosed IPv6 bracket in endpoint URL");
        };
        let ip_str = &after_open[..close_idx];
        let ip: Ipv6Addr = ip_str
            .parse()
            .with_context(|| format!("invalid IPv6 host '{ip_str}'"))?;
        let trailing = &after_open[close_idx + 1..];
        let port = if trailing.is_empty() {
            80
        } else if let Some(port_str) = trailing.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            bail!("invalid authority suffix '{trailing}'");
        };
        let host = ip.to_string();
        let host_header = if port == 80 {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        };
        return Ok((host, port, host_header));
    }

    if authority.contains('[') || authority.contains(']') {
        bail!("malformed brackets in endpoint host");
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') {
                bail!("invalid host:port '{authority}'");
            }
            (h, parse_port(p)?)
        }
        None => (authority, 80),
    };
    if host.is_empty() {
        bail!("endpoint URL missing host");
    }
    let host_header = if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    Ok((host.to_string(), port, host_header))
}

fn parse_port(port_str: &str) -> Result<u16> {
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid port '{port_str}'"))?;
    if port == 0 {
        bail!("port 0 is not valid");
    }
    Ok(port)
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn resolve_addrs(parsed: &ParsedUrl, allow_remote: bool) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, parsed.port)]
    } else {
        (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .with_context(|| format!("failed to resolve host '{}'", parsed.host))?
            .collect()
    };

    if addrs.is_empty() {
        bail!("no socket addresses resolved for '{}'", parsed.host);
    }
    if !allow_remote && addrs.iter().any(|a| !a.ip().is_loopback()) {
        bail!(
            "resolved non-loopback address for '{}' with allow_remote = false",
            parsed.host
        );
    }
    Ok(addrs)
}

fn connect_with_timeout(addrs: &[SocketAddr], deadline: Instant) -> Result<TcpStream> {
    let mut last_err = None;
    for &addr in addrs {
        let rem = remaining_timeout(deadline).context("connecting to embedding endpoint")?;
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    match last_err {
        Some(err) => Err(err).context("failed to connect to embedding endpoint"),
        None => bail!("no socket addresses available"),
    }
}

fn http_request(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    timeout: Duration,
    allow_remote: bool,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let parsed = parse_http_url(url, allow_remote)?;
    let addrs = resolve_addrs(&parsed, allow_remote)?;
    let mut stream = connect_with_timeout(&addrs, deadline)?;

    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
        parsed.path, parsed.host_header
    );
    if let Some(payload) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");

    write_all_retry(&mut stream, head.as_bytes(), deadline)
        .context("failed to write HTTP request headers")?;
    if let Some(payload) = body {
        write_all_retry(&mut stream, payload, deadline)
            .context("failed to write HTTP request body")?;
    }

    read_http_response(stream, url, deadline)
}

fn read_http_response(mut stream: TcpStream, url: &str, deadline: Instant) -> Result<Vec<u8>> {
    let mut header_buf = Vec::with_capacity(4096);
    let mut scratch = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&header_buf) {
            break pos;
        }
        if header_buf.len() >= MAX_HEADER_BYTES {
            bail!("HTTP response headers exceed {MAX_HEADER_BYTES} bytes");
        }
        let n = read_retry(&mut stream, &mut scratch, deadline)
            .context("failed to read HTTP response")?;
        if n == 0 {
            bail!("unexpected EOF while reading HTTP response headers");
        }
        header_buf.extend_from_slice(&scratch[..n]);
        if header_buf.len() > MAX_HEADER_BYTES && find_header_end(&header_buf).is_none() {
            bail!("HTTP response headers exceed {MAX_HEADER_BYTES} bytes");
        }
    };

    let headers_raw = String::from_utf8_lossy(&header_buf[..header_end]);
    let mut lines = headers_raw.split("\r\n");
    let status_line = lines.next().context("missing HTTP status line")?;
    let status = parse_status_code(status_line)?;

    if (300..400).contains(&status) {
        bail!("HTTP redirect ({status}) from {url} is not followed");
    }

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if val
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed_len: usize = val
                .parse()
                .with_context(|| format!("invalid Content-Length '{val}'"))?;
            if let Some(prev) = content_length
                && prev != parsed_len
            {
                bail!("conflicting Content-Length headers ({prev} vs {parsed_len})");
            }
            content_length = Some(parsed_len);
        }
    }

    let initial_body = header_buf[header_end + 4..].to_vec();
    let mut reader = BufferedStream {
        stream,
        buf: initial_body,
        pos: 0,
        deadline,
    };

    let body = if is_chunked {
        reader.read_chunked()?
    } else if let Some(len) = content_length {
        if len > MAX_BODY_BYTES {
            bail!("HTTP response Content-Length ({len}) exceeds {MAX_BODY_BYTES} bytes");
        }
        reader.read_exact_len(len)?
    } else {
        reader.read_to_end_capped()?
    };

    if !(200..300).contains(&status) {
        let snippet = String::from_utf8_lossy(&body[..body.len().min(256)]);
        bail!("HTTP {status} from {url}: {snippet}");
    }

    Ok(body)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_status_code(status_line: &str) -> Result<u16> {
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or_default();
    if !proto.starts_with("HTTP/") {
        bail!("invalid HTTP status line '{status_line}'");
    }
    let code_str = parts
        .next()
        .with_context(|| format!("missing status code in '{status_line}'"))?;
    code_str
        .parse::<u16>()
        .with_context(|| format!("invalid status code '{code_str}'"))
}

struct BufferedStream {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
    deadline: Instant,
}

impl BufferedStream {
    fn read_byte(&mut self) -> Result<Option<u8>> {
        if self.pos < self.buf.len() {
            let b = self.buf[self.pos];
            self.pos += 1;
            return Ok(Some(b));
        }
        self.buf.clear();
        self.pos = 0;
        let mut tmp = [0u8; 4096];
        let n = read_retry(&mut self.stream, &mut tmp, self.deadline)?;
        if n == 0 {
            return Ok(None);
        }
        self.buf.extend_from_slice(&tmp[..n]);
        self.pos = 1;
        Ok(Some(self.buf[0]))
    }

    fn read_line_crlf(&mut self, max_len: usize) -> Result<String> {
        let mut line = Vec::new();
        loop {
            let Some(b) = self.read_byte()? else {
                bail!("unexpected EOF while reading chunked response line");
            };
            if b == b'\n' {
                break;
            }
            line.push(b);
            if line.len() > max_len {
                bail!("chunked response line exceeds {max_len} bytes");
            }
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8(line).context("non-UTF-8 chunked response header line")
    }

    fn read_exact_len(&mut self, len: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        self.read_exact_into(&mut out)?;
        Ok(out)
    }

    fn read_exact_into(&mut self, dst: &mut [u8]) -> Result<()> {
        let avail = self.buf.len() - self.pos;
        let take = avail.min(dst.len());
        if take > 0 {
            dst[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
        }
        let mut filled = take;
        while filled < dst.len() {
            let n = read_retry(&mut self.stream, &mut dst[filled..], self.deadline)?;
            if n == 0 {
                bail!("unexpected EOF while reading HTTP response body");
            }
            filled += n;
        }
        Ok(())
    }

    fn read_chunked(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let _ = remaining_timeout(self.deadline)?;
            let size_line = self.read_line_crlf(MAX_CHUNK_LINE_BYTES)?;
            let hex_part = size_line.split(';').next().unwrap_or("").trim();
            let chunk_size = usize::from_str_radix(hex_part, 16)
                .with_context(|| format!("invalid chunk size '{hex_part}'"))?;
            if chunk_size == 0 {
                let mut trailer_lines = 0usize;
                let mut trailer_bytes = 0usize;
                loop {
                    let _ = remaining_timeout(self.deadline)?;
                    let trailer = self.read_line_crlf(MAX_CHUNK_LINE_BYTES)?;
                    if trailer.is_empty() {
                        break;
                    }
                    trailer_lines += 1;
                    trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                    if trailer_lines > MAX_TRAILER_LINES || trailer_bytes > MAX_TRAILER_BYTES {
                        bail!(
                            "HTTP chunked trailers exceed limit ({MAX_TRAILER_LINES} lines / {MAX_TRAILER_BYTES} bytes)"
                        );
                    }
                }
                return Ok(out);
            }
            if chunk_size > MAX_BODY_BYTES || out.len().saturating_add(chunk_size) > MAX_BODY_BYTES {
                bail!("HTTP chunked response body exceeds {MAX_BODY_BYTES} bytes");
            }
            let start = out.len();
            out.resize(start + chunk_size, 0);
            self.read_exact_into(&mut out[start..])?;

            let mut crlf = [0u8; 2];
            self.read_exact_into(&mut crlf)?;
            if crlf != *b"\r\n" {
                bail!("invalid chunk terminator");
            }
        }
    }

    fn read_to_end_capped(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let avail = self.buf.len() - self.pos;
        if avail > MAX_BODY_BYTES {
            bail!("HTTP response body exceeds {MAX_BODY_BYTES} bytes");
        }
        if avail > 0 {
            out.extend_from_slice(&self.buf[self.pos..]);
            self.pos = self.buf.len();
        }
        let mut scratch = [0u8; 8192];
        loop {
            let n = read_retry(&mut self.stream, &mut scratch, self.deadline)?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > MAX_BODY_BYTES {
                bail!("HTTP response body exceeds {MAX_BODY_BYTES} bytes");
            }
            out.extend_from_slice(&scratch[..n]);
        }
        Ok(out)
    }
}

fn remaining_timeout(deadline: Instant) -> std::io::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(std::io::Error::new(
            ErrorKind::TimedOut,
            "HTTP request exceeded timeout deadline",
        ));
    }
    Ok((deadline - now).max(Duration::from_millis(1)))
}

fn read_retry(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
) -> std::io::Result<usize> {
    loop {
        let rem = remaining_timeout(deadline)?;
        stream.set_read_timeout(Some(rem))?;
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn write_all_retry(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Instant,
) -> std::io::Result<()> {
    while !buf.is_empty() {
        let rem = remaining_timeout(deadline)?;
        stream.set_write_timeout(Some(rem))?;
        match stream.write(buf) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_one_shot_server(response: Vec<u8>) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut req_head = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read req line");
                if n == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                req_head.push_str(&line);
            }
            let mut req_body = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut req_body).expect("read req body");
            }
            stream.write_all(&response).expect("write mock response");
            let _ = stream.flush();
            format!("{req_head}\r\n{}", String::from_utf8_lossy(&req_body))
        });
        (format!("http://{addr}/v1/embeddings"), handle)
    }

    #[test]
    fn embed_one_content_length_response() {
        let json = r#"{"data":[{"embedding":[0.25,-0.5,1.0],"index":0}]}"#;
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            json.len(),
            json
        );
        let (endpoint, handle) = spawn_one_shot_server(raw_resp.into_bytes());
        let cfg = EmbedConfig {
            endpoint,
            model: "bge-m3".to_string(),
            timeout_ms: 2_000,
            allow_remote: false,
        };
        assert!(cfg.enabled());

        let vec = embed_one(&cfg, "hello world").expect("embed_one succeeds");
        assert_eq!(vec, vec![0.25, -0.5, 1.0]);
        assert!(embed_batch(&cfg, &[]).expect("empty batch").is_empty());

        let disabled = EmbedConfig {
            endpoint: "  ".to_string(),
            model: "bge-m3".to_string(),
            timeout_ms: 0,
            allow_remote: false,
        };
        assert!(!disabled.enabled());
        assert_eq!(effective_timeout(0), Duration::from_millis(100));
        assert_eq!(effective_timeout(99_999), Duration::from_millis(30_000));

        let captured_req = handle.join().expect("server thread");
        assert!(captured_req.starts_with("POST /v1/embeddings HTTP/1.1\r\n"));
        assert!(captured_req.contains(r#""model":"bge-m3""#));
        assert!(captured_req.contains(r#""input":"hello world""#));
    }

    #[test]
    fn embed_batch_chunked_out_of_order_index() {
        let json = r#"{"data":[{"embedding":[3.0,4.0],"index":1},{"embedding":[1.0,2.0],"index":0}]}"#;
        let split = json.len() / 2;
        let c1 = &json[..split];
        let c2 = &json[split..];
        let chunked_body = format!(
            "{:x};ext=1\r\n{}\r\n{:X}\r\n{}\r\n0\r\nX-Trailer: done\r\n\r\n",
            c1.len(),
            c1,
            c2.len(),
            c2
        );
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunked_body}"
        );
        let (endpoint, handle) = spawn_one_shot_server(raw_resp.into_bytes());
        let cfg = EmbedConfig {
            endpoint,
            model: "nomic-embed-text".to_string(),
            timeout_ms: 2_000,
            allow_remote: false,
        };

        let out = embed_batch(&cfg, &["first", "second"]).expect("embed_batch succeeds");
        assert_eq!(out, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
        let _ = handle.join().expect("server thread");
    }

    #[test]
    fn rejects_non_loopback_when_allow_remote_false() {
        let remote_urls = [
            "http://example.com/v1/embeddings",
            "http://192.168.1.50:11434/v1/embeddings",
            "http://10.0.0.5:1234/v1/embeddings",
            "https://127.0.0.1:11434/v1/embeddings",
        ];
        for url in remote_urls {
            let cfg = EmbedConfig {
                endpoint: url.to_string(),
                model: "bge-m3".to_string(),
                timeout_ms: 500,
                allow_remote: false,
            };
            let err = embed_one(&cfg, "secret").expect_err("must reject remote or non-http URL");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("non-loopback") || msg.contains("http://"),
                "unexpected error for {url}: {msg}"
            );
        }

        // Loopback variants must pass URL parsing when allow_remote = false.
        assert!(parse_http_url("http://127.0.0.1:11434/v1/embeddings", false).is_ok());
        assert!(parse_http_url("http://localhost:1234/v1/embeddings", false).is_ok());
        assert!(parse_http_url("http://[::1]:11434/v1/embeddings", false).is_ok());
        assert!(parse_http_url("http://example.com/v1/embeddings", true).is_ok());
    }

    #[test]
    fn rejects_redirect_response() {
        let raw_resp = b"HTTP/1.1 302 Found\r\nLocation: http://192.168.1.1/\r\nContent-Length: 0\r\n\r\n".to_vec();
        let (endpoint, handle) = spawn_one_shot_server(raw_resp);
        let cfg = EmbedConfig {
            endpoint,
            model: "bge-m3".to_string(),
            timeout_ms: 1_000,
            allow_remote: false,
        };
        let err = embed_one(&cfg, "hello").expect_err("redirects must not be followed");
        assert!(format!("{err:#}").contains("redirect"));
        let _ = handle.join();
    }

    #[test]
    fn encode_decode_f32_and_cosine_math() {
        let v1 = vec![1.0_f32, 2.0, -3.5, 0.0];
        let bytes = encode_f32(&v1);
        assert_eq!(bytes.len(), 16);
        assert_eq!(decode_f32(&bytes), Some(v1));
        assert_eq!(decode_f32(&[]), None);
        assert_eq!(decode_f32(&[1, 2, 3]), None);

        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!((cosine(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[1.0, 2.0], &[1.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn timeout_and_connection_refused_errors() {
        // Connection refused: bind then immediately drop listener.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let closed_addr = listener.local_addr().expect("addr");
        drop(listener);

        let refused_cfg = EmbedConfig {
            endpoint: format!("http://{closed_addr}/v1/embeddings"),
            model: "bge-m3".to_string(),
            timeout_ms: 100,
            allow_remote: false,
        };
        assert!(embed_one(&refused_cfg, "hello").is_err());

        // Read timeout: accept socket and sleep longer than clamped 100ms timeout.
        let slow_listener = TcpListener::bind("127.0.0.1:0").expect("bind slow");
        let slow_addr = slow_listener.local_addr().expect("slow addr");
        let slow_handle = thread::spawn(move || {
            let (_stream, _) = slow_listener.accept().expect("accept slow");
            thread::sleep(Duration::from_millis(350));
        });

        let timeout_cfg = EmbedConfig {
            endpoint: format!("http://{slow_addr}/v1/embeddings"),
            model: "bge-m3".to_string(),
            timeout_ms: 10, // clamps to 100ms
            allow_remote: false,
        };
        let err = embed_one(&timeout_cfg, "hello").expect_err("must time out");
        let msg = format!("{err:#}");
        assert!(!msg.is_empty());
        let _ = slow_handle.join();
    }

    #[test]
    fn probe_helpers_extract_and_suggest_models() {
        let ollama_body = br#"{"models":[{"name":"llama3:8b"},{"name":"nomic-embed-text:latest"},{"name":"bge-m3:latest"}]}"#;
        let (ollama_url, h1) = spawn_one_shot_server(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            ollama_body.len(),
            String::from_utf8_lossy(ollama_body)
        ).into_bytes());
        let ollama = probe_ollama(&ollama_url, OLLAMA_EMBED_URL, Duration::from_millis(500))
            .expect("ollama detected");
        assert_eq!(ollama.kind, "ollama");
        assert_eq!(ollama.endpoint, OLLAMA_EMBED_URL);
        assert_eq!(ollama.suggested_model.as_deref(), Some("bge-m3:latest"));
        let _ = h1.join();

        let lms_body = br#"{"data":[{"id":"qwen2.5-coder"},{"id":"text-embedding-nomic-embed-text-v1.5"}]}"#;
        let (lms_url, h2) = spawn_one_shot_server(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            lms_body.len(),
            String::from_utf8_lossy(lms_body)
        ).into_bytes());
        let lms = probe_lmstudio(&lms_url, LMSTUDIO_EMBED_URL, Duration::from_millis(500))
            .expect("lmstudio detected");
        assert_eq!(lms.kind, "lmstudio");
        assert_eq!(lms.endpoint, LMSTUDIO_EMBED_URL);
        assert_eq!(
            lms.suggested_model.as_deref(),
            Some("text-embedding-nomic-embed-text-v1.5")
        );
        let _ = h2.join();
    }

    #[test]
    fn slow_drip_response_hits_wall_clock_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind drip server");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n");
            let _ = stream.flush();
            for _ in 0..20 {
                thread::sleep(Duration::from_millis(35));
                if stream.write_all(b"x").is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });

        let cfg = EmbedConfig {
            endpoint: format!("http://{addr}/v1/embeddings"),
            model: "bge-m3".to_string(),
            timeout_ms: 100,
            allow_remote: false,
        };
        let started = Instant::now();
        let err = embed_one(&cfg, "hello").expect_err("slow drip must exceed wall-clock deadline");
        assert!(started.elapsed() < Duration::from_millis(500), "took too long: {:?}", started.elapsed());
        assert!(!format!("{err:#}").is_empty());
        let _ = handle.join();
    }

    #[test]
    fn chunked_excessive_trailers_are_rejected() {
        let json = r#"{"data":[{"embedding":[1.0,2.0],"index":0}]}"#;
        let mut raw_resp = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n",
            json.len(),
            json
        );
        for i in 0..=MAX_TRAILER_LINES {
            raw_resp.push_str(&format!("X-Trailer-{i}: value\r\n"));
        }
        raw_resp.push_str("\r\n");

        let (endpoint, handle) = spawn_one_shot_server(raw_resp.into_bytes());
        let cfg = EmbedConfig {
            endpoint,
            model: "bge-m3".to_string(),
            timeout_ms: 2_000,
            allow_remote: false,
        };
        let err = embed_one(&cfg, "hello").expect_err("excessive trailers must be rejected");
        assert!(format!("{err:#}").contains("trailers"), "unexpected err: {err:#}");
        let _ = handle.join();
    }
}

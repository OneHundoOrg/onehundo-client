use crate::core::config::{redact_secrets, Credentials};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpBytesResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

const MAX_HTTP_BYTES: usize = 16 * 1024 * 1024;

pub fn http_request(
    method: &str,
    url: &str,
    bearer_token: Option<&str>,
    json_body: Option<&str>,
    creds_for_redaction: Option<&Credentials>,
) -> Result<HttpResponse, String> {
    if url.starts_with("http://") {
        tcp_http_request(method, url, bearer_token, json_body)
            .map_err(|e| redact_secrets(&e, creds_for_redaction))
    } else if url.starts_with("https://") {
        curl_https_request(method, url, bearer_token, json_body)
            .map_err(|e| redact_secrets(&e, creds_for_redaction))
    } else {
        Err(format!("unsupported URL scheme in '{}'", url))
    }
}

pub fn http_get_bytes(url: &str) -> Result<HttpBytesResponse, String> {
    if url.starts_with("http://") {
        tcp_http_get_bytes(url, "image/*,*/*;q=0.8")
    } else if url.starts_with("https://") {
        curl_https_get_bytes(url, "image/*,*/*;q=0.8", true)
    } else {
        Err(format!("unsupported URL scheme in '{}'", url))
    }
}

/// A pack archive (protocol decision 0006): no redirects, `https` only past loopback tests, and
/// at most `MAX_HTTP_BYTES`. The caller checks the URL's host and the archive itself.
pub fn http_get_pack_bytes(url: &str) -> Result<HttpBytesResponse, String> {
    if url.starts_with("http://") {
        tcp_http_get_bytes(url, "application/zip")
    } else if url.starts_with("https://") {
        curl_https_get_bytes(url, "application/zip", false)
    } else {
        Err(format!("unsupported URL scheme in '{}'", url))
    }
}

fn tcp_http_request(
    method: &str,
    url: &str,
    bearer_token: Option<&str>,
    json_body: Option<&str>,
) -> Result<HttpResponse, String> {
    let raw = send_tcp_http_request(method, url, bearer_token, json_body, "application/json")?;
    parse_http_response(&raw)
}

fn tcp_http_get_bytes(url: &str, accept: &str) -> Result<HttpBytesResponse, String> {
    let raw = send_tcp_http_request("GET", url, None, None, accept)?;
    parse_http_bytes_response(&raw)
}

fn send_tcp_http_request(
    method: &str,
    url: &str,
    bearer_token: Option<&str>,
    json_body: Option<&str>,
    accept: &str,
) -> Result<Vec<u8>, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "expected http:// URL".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{}:80", host_port)
    };

    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("TCP connect to '{}' failed: {}", addr, e))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: {}\r\n",
        method, path, host_port, accept
    );
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok));
    }
    if let Some(body) = json_body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("HTTP write header failed: {}", e))?;
    if let Some(body) = json_body {
        stream
            .write_all(body.as_bytes())
            .map_err(|e| format!("HTTP write body failed: {}", e))?;
    }
    stream
        .flush()
        .map_err(|e| format!("HTTP flush failed: {}", e))?;

    let mut raw = Vec::new();
    let mut limited = stream.take((MAX_HTTP_BYTES + 1) as u64);
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("HTTP read failed: {}", e))?;
    if raw.len() > MAX_HTTP_BYTES {
        return Err(format!("HTTP response exceeded {} byte limit", MAX_HTTP_BYTES));
    }
    Ok(raw)
}

fn split_http_head_bytes(raw: &[u8]) -> Option<(&str, &[u8])> {
    if let Some(idx) = find_subslice(raw, b"\r\n\r\n") {
        let head = std::str::from_utf8(&raw[..idx]).ok()?;
        return Some((head, &raw[idx + 4..]));
    }
    if let Some(idx) = find_subslice(raw, b"\n\n") {
        let head = std::str::from_utf8(&raw[..idx]).ok()?;
        return Some((head, &raw[idx + 2..]));
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn parse_http_bytes_response(raw: &[u8]) -> Result<HttpBytesResponse, String> {
    let (head, body_raw) = split_http_head_bytes(raw)
        .ok_or_else(|| "malformed HTTP response (missing header separator)".to_string())?;

    let mut lines = head.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid HTTP status line '{}'", status_line))?;

    let mut is_chunked = false;
    let mut content_type: Option<String> = None;
    for l in lines {
        if let Some((name, val)) = l.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if lower == "content-type" {
                let cleaned = val.trim();
                if !cleaned.is_empty() {
                    content_type = Some(cleaned.to_string());
                }
            }
        }
    }

    let body = if is_chunked {
        decode_chunked_bytes(body_raw)?
    } else {
        body_raw.to_vec()
    };

    Ok(HttpBytesResponse {
        status,
        content_type,
        body,
    })
}

fn decode_chunked_bytes(mut s: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(line_end) = find_subslice(s, b"\r\n") {
        let len_line = std::str::from_utf8(&s[..line_end])
            .map_err(|_| "invalid non-UTF-8 chunked header".to_string())?;
        let hex = len_line.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid chunked hex length '{}'", hex))?;
        if len == 0 {
            break;
        }
        let rest = &s[line_end + 2..];
        if rest.len() < len {
            out.extend_from_slice(rest);
            break;
        }
        out.extend_from_slice(&rest[..len]);
        let after = &rest[len..];
        s = after.strip_prefix(b"\r\n").unwrap_or(after);
    }
    Ok(out)
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let parsed = parse_http_bytes_response(raw)?;
    Ok(HttpResponse {
        status: parsed.status,
        body: String::from_utf8_lossy(&parsed.body).to_string(),
    })
}

/// HTTPS transport via `curl --config -` so Authorization tokens are passed via stdin
/// (never visible in process command-line arguments or logs).
fn curl_https_request(
    method: &str,
    url: &str,
    bearer_token: Option<&str>,
    json_body: Option<&str>,
) -> Result<HttpResponse, String> {
    let mut cfg = String::new();
    cfg.push_str("silent\nshow-error\n");
    cfg.push_str(&format!("request = \"{}\"\n", method));
    cfg.push_str(&format!("url = \"{}\"\n", url.replace('"', "\\\"")));
    cfg.push_str("write-out = \"\\n__OH_STATUS__:%{http_code}\"\n");
    cfg.push_str("header = \"Accept: application/json\"\n");
    if let Some(tok) = bearer_token {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            tok.replace('"', "")
        ));
    }
    if json_body.is_some() {
        cfg.push_str("header = \"Content-Type: application/json\"\n");
    }

    let mut cmd = Command::new("curl");
    cmd.args(["--config", "-"]);
    if let Some(body) = json_body {
        cmd.args(["--data-raw", body]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn curl for HTTPS sync: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(cfg.as_bytes())
            .map_err(|e| format!("failed writing curl config: {}", e))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {}", e))?;
    if !output.status.success() {
        let err_str = String::from_utf8_lossy(&output.stderr);
        return Err(format!("HTTPS request failed: {}", err_str.trim()));
    }
    let full = String::from_utf8_lossy(&output.stdout);
    let (body, marker) = full
        .rsplit_once("\n__OH_STATUS__:")
        .ok_or_else(|| "missing status marker from curl".to_string())?;
    let status: u16 = marker
        .trim()
        .parse()
        .map_err(|_| "invalid HTTP status code from curl".to_string())?;
    Ok(HttpResponse {
        status,
        body: body.to_string(),
    })
}

fn curl_https_get_bytes(url: &str, accept: &str, follow_redirects: bool) -> Result<HttpBytesResponse, String> {
    let mut cfg = String::new();
    cfg.push_str("silent\nshow-error\n");
    if follow_redirects {
        cfg.push_str("location\nmax-redirs = 5\n");
    } else {
        cfg.push_str(&format!("proto = \"=https\"\nmax-filesize = {}\n", MAX_HTTP_BYTES));
    }
    cfg.push_str("request = \"GET\"\n");
    cfg.push_str(&format!("url = \"{}\"\n", url.replace('"', "\\\"")));
    cfg.push_str(&format!("header = \"Accept: {}\"\n", accept));
    cfg.push_str(
        "write-out = \"\\n__OH_STATUS__:%{http_code}\\n__OH_CT__:%{content_type}\"\n",
    );

    let mut cmd = Command::new("curl");
    cmd.args(["-q", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn curl for HTTPS binary GET: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(cfg.as_bytes())
            .map_err(|e| format!("failed writing curl config: {}", e))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {}", e))?;
    if !output.status.success() {
        let err_str = String::from_utf8_lossy(&output.stderr);
        return Err(format!("HTTPS binary GET failed: {}", err_str.trim()));
    }

    let marker_idx = rfind_subslice(&output.stdout, b"\n__OH_STATUS__:")
        .ok_or_else(|| "missing status marker from curl".to_string())?;
    let body = output.stdout[..marker_idx].to_vec();
    let trailer = std::str::from_utf8(&output.stdout[marker_idx..])
        .map_err(|_| "invalid curl write-out trailer".to_string())?;
    let after_status = trailer
        .strip_prefix("\n__OH_STATUS__:")
        .ok_or_else(|| "malformed curl status trailer".to_string())?;
    let (status_str, ct_str) = after_status
        .split_once("\n__OH_CT__:")
        .ok_or_else(|| "missing content-type marker from curl".to_string())?;
    let status: u16 = status_str
        .trim()
        .parse()
        .map_err(|_| "invalid HTTP status code from curl".to_string())?;
    let content_type = {
        let trimmed = ct_str.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    Ok(HttpBytesResponse {
        status,
        content_type,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn http_get_bytes_preserves_binary_non_utf8_payload() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0xd8, 0xfe, 0x80, 0x00, 0x01,
        ];
        let expected = payload.clone();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
        });

        let url = format!("http://{}/icon.png", addr);
        let resp = http_get_bytes(&url).expect("binary HTTP GET succeeds");
        handle.join().unwrap();

        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type.as_deref(), Some("image/png"));
        assert_eq!(resp.body, expected);
    }

    #[test]
    fn http_get_bytes_decodes_chunked_binary_payload() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0xff, 0x00, 0xfe, 0x80];

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let mut resp = Vec::new();
            resp.extend_from_slice(
                b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg; charset=binary\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            resp.extend_from_slice(b"4\r\n");
            resp.extend_from_slice(&[0x89, b'P', b'N', b'G']);
            resp.extend_from_slice(b"\r\n4\r\n");
            resp.extend_from_slice(&[0xff, 0x00, 0xfe, 0x80]);
            resp.extend_from_slice(b"\r\n0\r\n\r\n");
            stream.write_all(&resp).unwrap();
        });

        let url = format!("http://{}/chunked.jpg", addr);
        let resp = http_get_bytes(&url).expect("chunked binary HTTP GET succeeds");
        handle.join().unwrap();

        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.content_type.as_deref(),
            Some("image/jpeg; charset=binary")
        );
        assert_eq!(resp.body, expected);
    }
}

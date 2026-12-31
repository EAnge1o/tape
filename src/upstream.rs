//! Upstream HTTP client for the recording proxy — zero C/native dependencies.
//!
//! * `http://`  → minimal HTTP/1.1 over `TcpStream` (Content-Length, chunked,
//!   close-delimited; 1xx interim responses skipped).
//! * `https://` → the system `curl` binary as a subprocess (TLS without
//!   pulling in ring/openssl, which need a C compiler; curl ships with
//!   Windows 10+, macOS and the GitHub-hosted Linux runners).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

fn is_hop_or_transport(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "keep-alive"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-connection"
            | "accept-encoding"
    )
}

/// Forward one request to the upstream URL. Error string is human-readable.
pub fn forward(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<UpstreamResponse, String> {
    if let Some(rest) = url.strip_prefix("https://") {
        curl_forward(method, url, headers, body, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        plain_forward(method, rest, headers, body)
    } else {
        Err(format!("unsupported upstream URL: {url}"))
    }
}

// ---------------------------------------------------------------------------
// http:// — minimal HTTP/1.1 client
// ---------------------------------------------------------------------------

fn read_crlf_line<R: BufRead>(r: &mut R) -> std::io::Result<String> {
    let mut s = String::new();
    r.read_line(&mut s)?;
    while s.ends_with('\n') || s.ends_with('\r') {
        s.pop();
    }
    Ok(s)
}

fn plain_forward(
    method: &str,
    rest: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<UpstreamResponse, String> {
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) => (h, port),
            Err(_) => (hostport, 80),
        },
        None => (hostport, 80),
    };
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}:{port}: {e}"))?
        .collect();
    let addr = addrs
        .first()
        .ok_or_else(|| format!("resolve {host}: no address"))?;
    let mut stream = TcpStream::connect_timeout(addr, Duration::from_secs(30))
        .map_err(|e| format!("connect {host}:{port}: {e}"))?;
    let _ = stream.set_nodelay(true);

    // ---- request head ----
    let mut head = String::new();
    head.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
    head.push_str(&format!("Host: {hostport}\r\n"));
    head.push_str("Connection: close\r\n");
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if is_hop_or_transport(&lk) {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Accept-Encoding: identity\r\n");
    let has_body = !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH");
    if has_body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("write request: {e}"))?;

    // ---- response ----
    let mut reader = BufReader::new(stream);
    loop {
        let status_line = read_crlf_line(&mut reader).map_err(|e| format!("read status: {e}"))?;
        let mut parts = status_line.split_whitespace();
        let _version = parts.next();
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("bad status line: {status_line:?}"))?;

        let mut resp_headers: Vec<(String, String)> = Vec::new();
        loop {
            let line = read_crlf_line(&mut reader).map_err(|e| format!("read headers: {e}"))?;
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                resp_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        if (100..200).contains(&status) && status != 101 {
            continue; // interim response (e.g. 100 Continue)
        }

        let header_val = |name: &str| -> Option<String> {
            resp_headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        let chunked = header_val("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        let mut body_out = Vec::new();
        if chunked {
            loop {
                let line =
                    read_crlf_line(&mut reader).map_err(|e| format!("read chunk size: {e}"))?;
                let size_str = line.split(';').next().unwrap_or("").trim();
                if size_str.is_empty() {
                    continue;
                }
                let size = usize::from_str_radix(size_str, 16)
                    .map_err(|_| format!("bad chunk size: {line:?}"))?;
                if size == 0 {
                    loop {
                        let l = read_crlf_line(&mut reader).unwrap_or_default();
                        if l.is_empty() {
                            break;
                        }
                    }
                    break;
                }
                let mut chunk = vec![0u8; size];
                reader
                    .read_exact(&mut chunk)
                    .map_err(|e| format!("read chunk: {e}"))?;
                body_out.extend_from_slice(&chunk);
                let _ = read_crlf_line(&mut reader); // trailing CRLF after chunk data
            }
        } else if let Some(len) =
            header_val("content-length").and_then(|v| v.trim().parse::<usize>().ok())
        {
            body_out.resize(len, 0);
            reader
                .read_exact(&mut body_out)
                .map_err(|e| format!("read body: {e}"))?;
        } else {
            reader
                .read_to_end(&mut body_out)
                .map_err(|e| format!("read body: {e}"))?;
        }
        return Ok(UpstreamResponse {
            status,
            headers: resp_headers,
            body: body_out,
        });
    }
}

// ---------------------------------------------------------------------------
// https:// — system curl
// ---------------------------------------------------------------------------

fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn curl_forward(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    _rest: &str,
) -> Result<UpstreamResponse, String> {
    let dir = std::env::temp_dir();
    let suffix = unique_suffix();
    let body_path = dir.join(format!("tape-up-{suffix}.body"));
    let resp_path = dir.join(format!("tape-up-{suffix}.resp"));
    let hdr_path = dir.join(format!("tape-up-{suffix}.hdr"));

    let has_body = !body.is_empty() && method != "GET" && method != "HEAD";
    if has_body {
        std::fs::write(&body_path, body).map_err(|e| format!("write temp body: {e}"))?;
    }

    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("--http1.1")
        .arg("--connect-timeout")
        .arg("30")
        .arg("--max-time")
        .arg("1800")
        .arg("-X")
        .arg(method);
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if is_hop_or_transport(&lk) {
            continue;
        }
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    cmd.arg("-H").arg("accept-encoding: identity");
    if has_body {
        cmd.arg("--data-binary")
            .arg(format!("@{}", body_path.display()));
    }
    cmd.arg("-D")
        .arg(&hdr_path)
        .arg("-o")
        .arg(&resp_path)
        .arg("-w")
        .arg("%{http_code}")
        .arg("--")
        .arg(url);

    let output = cmd
        .output()
        .map_err(|e| format!("https upstream requires `curl` on PATH (spawn failed: {e})"))?;

    let cleanup = |paths: &[&std::path::Path]| {
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        cleanup(&[&body_path, &resp_path, &hdr_path]);
        return Err(format!("curl failed ({}): {stderr}", output.status));
    }
    let status: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|_| "curl returned a non-numeric status".to_string())?;

    let header_text = std::fs::read_to_string(&hdr_path).unwrap_or_default();
    let mut headers_out: Vec<(String, String)> = Vec::new();
    // curl writes one block per response (redirects off, but interim 1xx blocks may appear);
    // take the last non-empty block.
    let mut blocks: Vec<Vec<(String, String)>> = Vec::new();
    let mut current: Vec<(String, String)> = Vec::new();
    let mut seen_status = false;
    for line in header_text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("HTTP/") {
            if seen_status && !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            seen_status = true;
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            current.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    if let Some(last) = blocks.pop() {
        headers_out = last;
    }

    let body_out = std::fs::read(&resp_path).unwrap_or_default();
    cleanup(&[&body_path, &resp_path, &hdr_path]);
    Ok(UpstreamResponse {
        status,
        headers: headers_out,
        body: body_out,
    })
}

//! A small Chrome DevTools Protocol client: plain HTTP for /json endpoints and a minimal
//! WebSocket (RFC 6455, client side, text frames) for commands. Loopback only, no TLS.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

fn connect(port: u16, timeout: Duration) -> Result<TcpStream> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let s = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(5))).with_context(|| format!("DevTools port {port} is not answering"))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// GET (or PUT) a DevTools HTTP endpoint and parse its JSON body.
pub fn http_json(port: u16, method: &str, path: &str, timeout: Duration) -> Result<Value> {
    let mut s = connect(port, timeout)?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")?;
    // Read the head, then exactly Content-Length bytes: DevTools keeps the socket open.
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    let split = loop {
        let n = s.read(&mut buf)?;
        if n == 0 {
            bail!("DevTools closed the connection before answering {path}");
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
    };
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()));
    let mut body = raw[split + 4..].to_vec();
    match len {
        Some(n) => {
            while body.len() < n {
                let k = s.read(&mut buf)?;
                if k == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..k]);
            }
            body.truncate(n);
        }
        None => {
            s.read_to_end(&mut body).ok();
        }
    }
    if !head.lines().next().unwrap_or("").contains(" 200") {
        bail!("DevTools {path}: {}", head.lines().next().unwrap_or(""));
    }
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut out = Vec::new();
        let mut rest = &body[..];
        while let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") {
            let n = usize::from_str_radix(String::from_utf8_lossy(&rest[..nl]).trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            let start = nl + 2;
            out.extend_from_slice(&rest[start..(start + n).min(rest.len())]);
            rest = &rest[(start + n + 2).min(rest.len())..];
        }
        body = out;
    }
    Ok(serde_json::from_slice(&body)?)
}

pub struct Ws {
    s: TcpStream,
    r: BufReader<TcpStream>,
    next_id: u64,
    /// How long one command may take before it fails.
    pub deadline: Duration,
}

impl Ws {
    /// Open a WebSocket to ws://127.0.0.1:port/path.
    pub fn open(url: &str, timeout: Duration) -> Result<Ws> {
        let rest = url.strip_prefix("ws://").ok_or_else(|| anyhow!("not a ws:// URL: {url}"))?;
        let (hostport, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
        let port: u16 = hostport.rsplit(':').next().and_then(|p| p.parse().ok()).ok_or_else(|| anyhow!("no port in {url}"))?;
        if !(hostport.starts_with("127.0.0.1") || hostport.starts_with("localhost") || hostport.starts_with("[::1]")) {
            bail!("refusing a non-loopback DevTools endpoint: {hostport}");
        }
        let mut s = connect(port, timeout)?;
        let key = base64::engine::general_purpose::STANDARD.encode(nonce16());
        write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")?;
        let mut r = BufReader::new(s.try_clone()?);
        let mut status = String::new();
        r.read_line(&mut status)?;
        if !status.contains(" 101") {
            bail!("DevTools refused the WebSocket: {}", status.trim());
        }
        loop {
            let mut l = String::new();
            r.read_line(&mut l)?;
            if l == "\r\n" || l.is_empty() {
                break;
            }
        }
        Ok(Ws { s, r, next_id: 1, deadline: timeout })
    }

    fn send_text(&mut self, text: &str) -> Result<()> {
        let p = text.as_bytes();
        let mut f = vec![0x81u8];
        if p.len() < 126 {
            f.push(0x80 | p.len() as u8);
        } else if p.len() < 65536 {
            f.push(0x80 | 126);
            f.extend_from_slice(&(p.len() as u16).to_be_bytes());
        } else {
            f.push(0x80 | 127);
            f.extend_from_slice(&(p.len() as u64).to_be_bytes());
        }
        let mask: [u8; 4] = nonce16()[..4].try_into().unwrap();
        f.extend_from_slice(&mask);
        f.extend(p.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.s.write_all(&f)?;
        Ok(())
    }

    /// One whole message (fragments joined). Answers pings; errors on close.
    fn read_msg(&mut self) -> Result<Vec<u8>> {
        let mut msg = Vec::new();
        loop {
            let mut h = [0u8; 2];
            self.r.read_exact(&mut h)?;
            let fin = h[0] & 0x80 != 0;
            let op = h[0] & 0x0f;
            let mut len = (h[1] & 0x7f) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                self.r.read_exact(&mut b)?;
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.r.read_exact(&mut b)?;
                len = u64::from_be_bytes(b);
            }
            let mut mask = None;
            if h[1] & 0x80 != 0 {
                let mut m = [0u8; 4];
                self.r.read_exact(&mut m)?;
                mask = Some(m);
            }
            let mut data = vec![0u8; len as usize];
            self.r.read_exact(&mut data)?;
            if let Some(m) = mask {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match op {
                0x8 => bail!("DevTools closed the connection"),
                0x9 => {
                    // pong
                    let mut f = vec![0x8Au8, 0x80 | data.len().min(125) as u8];
                    f.extend_from_slice(&[0, 0, 0, 0]);
                    f.extend_from_slice(&data[..data.len().min(125)]);
                    self.s.write_all(&f)?;
                }
                0xA => {}
                _ => {
                    msg.extend_from_slice(&data);
                    if fin {
                        return Ok(msg);
                    }
                }
            }
        }
    }

    /// Send a command and wait for its answer (events in between are dropped).
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_text(&json!({"id": id, "method": method, "params": params}).to_string())?;
        let t0 = Instant::now();
        loop {
            if t0.elapsed() > self.deadline {
                bail!("DevTools {method} did not answer within {} ms", self.deadline.as_millis());
            }
            let m = self.read_msg().map_err(|e| anyhow!("DevTools {method}: {e}"))?;
            let v: Value = match serde_json::from_slice(&m) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                if let Some(e) = v.get("error") {
                    bail!("DevTools {method} failed: {}", e.get("message").and_then(|m| m.as_str()).unwrap_or(&e.to_string()));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    /// Runtime.evaluate with the value returned as JSON; page exceptions become errors.
    pub fn eval(&mut self, expression: &str) -> Result<Value> {
        let r = self.call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true, "userGesture": true}))?;
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex.pointer("/exception/description").and_then(|d| d.as_str()).or_else(|| ex.get("text").and_then(|t| t.as_str())).unwrap_or("script error");
            bail!("{}", msg.lines().next().unwrap_or(msg));
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}

fn nonce16() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 16];
    for c in out.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        c.copy_from_slice(&h.finish().to_le_bytes());
    }
    out
}

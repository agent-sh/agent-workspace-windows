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

/// The page did not answer a command in time.
#[derive(Debug)]
pub struct NoAnswer(String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NoAnswer {}

/// A box of the page's script (alert, confirm, prompt, or "leave this page?") that waits for an
/// answer. Until it has one the page stands still and answers no command.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
}

impl std::fmt::Display for Dialog {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the page shows a box ({}) that says {:?} and waits for an answer. {}", self.kind, self.message, self.how())
    }
}

impl std::error::Error for Dialog {}

impl Dialog {
    /// How an agent answers it.
    pub fn how(&self) -> &'static str {
        match self.kind.as_str() {
            "alert" => "Press its button with workspace_ui_invoke name=OK class_contains=Chrome_WidgetWin, then go on",
            "beforeunload" => "Press Leave or Cancel with workspace_ui_invoke name=... class_contains=Chrome_WidgetWin, then go on",
            "prompt" => "Type into it with workspace_ui_set_value control_type=Edit, press OK or Cancel with workspace_ui_invoke name=... class_contains=Chrome_WidgetWin, then go on",
            _ => "Press OK or Cancel with workspace_ui_invoke name=... class_contains=Chrome_WidgetWin, then go on",
        }
    }
}

pub struct Ws {
    s: TcpStream,
    r: BufReader<TcpStream>,
    next_id: u64,
    /// How long one command may take before it fails.
    pub deadline: Duration,
    /// The box that the page opened since watch_dialogs.
    pub dialog: Option<Dialog>,
    /// Where to keep it for the next call, with the id of the page.
    pub keep: Option<(std::path::PathBuf, String)>,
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
        Ok(Ws { s, r, next_id: 1, deadline: timeout, dialog: None, keep: None })
    }

    /// Hear of the boxes the page opens from now on. Not waited for: a page that shows one already
    /// does not answer.
    pub fn watch_dialogs(&mut self) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_text(&json!({"id": id, "method": "Page.enable", "params": {}}).to_string())
    }

    fn note_event(&mut self, v: &Value) {
        let text = |k: &str| v["params"][k].as_str().unwrap_or("").to_string();
        match v["method"].as_str() {
            Some("Page.javascriptDialogOpening") => self.dialog = Some(Dialog { kind: text("type"), message: text("message") }),
            Some("Page.javascriptDialogClosed") => self.dialog = None,
            _ => return,
        }
        if let Some((file, page)) = &self.keep {
            let _ = match &self.dialog {
                Some(d) => std::fs::write(file, json!({"target_id": page, "dialog": d}).to_string()),
                None => std::fs::remove_file(file),
            };
        }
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

    /// Send a command and wait for its answer. When the page opens a box in the meantime there will
    /// be none, and the error is the Dialog.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        if let Some(d) = &self.dialog {
            return Err(d.clone().into());
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send_text(&json!({"id": id, "method": method, "params": params}).to_string())?;
        let t0 = Instant::now();
        loop {
            let left = self.deadline.saturating_sub(t0.elapsed());
            let ms = self.deadline.as_millis();
            let late = || NoAnswer(format!("the page did not answer within {ms} ms ({method}). It is busy, or it shows a box that waits for an answer: look with workspace_screenshot, and press the box's button with workspace_ui_invoke"));
            if left.is_zero() {
                return Err(late().into());
            }
            // On the end that is read: Windows keeps the time for each handle of a socket.
            self.r.get_ref().set_read_timeout(Some(left))?;
            let m = self.read_msg().map_err(|e| match e.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
                Some(std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => late().into(),
                _ => anyhow!("DevTools {method}: {e}"),
            })?;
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
            self.note_event(&v);
            if let Some(d) = &self.dialog {
                return Err(d.clone().into());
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

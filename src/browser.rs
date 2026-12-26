//! The workspace's own browser: Edge or Chrome started inside the workspace with its own
//! --user-data-dir under the workspace state folder and a loopback DevTools port. Everything
//! here goes through the Chrome DevTools Protocol, which does not need the window to paint:
//! a browser on a hidden desktop may draw nothing, but its DOM, input and screenshots work.

use crate::cdp::{self, Ws};
use crate::ws::{self, Shot};
use crate::Permissions;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A browser found in the workspace (launched with --user-data-dir and a DevTools port).
#[derive(Debug, Clone)]
pub struct BrowserRef {
    pub app_id: String,
    pub pid: u32,
    pub user_data_dir: PathBuf,
    pub port: Option<u16>,
}

/// Split a Windows command line into arguments (double quotes group, quotes removed).
pub fn split_args(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut inq = false;
    let mut any = false;
    for c in line.chars() {
        match c {
            '"' => {
                inq = !inq;
                any = true;
            }
            c if c.is_whitespace() && !inq => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn user_data_dir_of(command: &str) -> Option<PathBuf> {
    let args = split_args(command);
    if !args.iter().any(|a| a.starts_with("--remote-debugging-port")) {
        return None;
    }
    args.iter().find_map(|a| a.strip_prefix("--user-data-dir=").map(PathBuf::from))
}

fn read_port(udd: &Path) -> Option<u16> {
    std::fs::read_to_string(udd.join("DevToolsActivePort")).ok()?.lines().next()?.trim().parse().ok()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'))
}

/// Browsers launched in the workspace, newest first.
pub fn list(m: &ws::Manifest) -> Vec<BrowserRef> {
    m.apps
        .iter()
        .rev()
        .filter_map(|a| {
            let udd = user_data_dir_of(&a.command)?;
            Some(BrowserRef { app_id: a.app_id.clone(), pid: a.pid, port: read_port(&udd), user_data_dir: udd })
        })
        .collect()
}

fn alive(b: &BrowserRef) -> bool {
    b.port.map(|p| cdp::http_json(p, "GET", "/json/version", Duration::from_millis(1500)).is_ok()).unwrap_or(false)
}

/// Pick the browser: by app_id, by user_data_dir, else the newest one that answers.
pub fn resolve(id: &str, app_id: Option<&str>, user_data_dir: Option<&str>) -> Result<BrowserRef> {
    let m = ws::load(id)?;
    let all = list(&m);
    if all.is_empty() {
        bail!("no workspace browser in {id:?}; start one with workspace_open_browser");
    }
    let pick: Vec<BrowserRef> = all
        .into_iter()
        .filter(|b| app_id.map(|a| a == b.app_id || m.apps.iter().any(|x| x.app_id == b.app_id && x.name.as_deref() == Some(a))).unwrap_or(true))
        .filter(|b| user_data_dir.map(|u| same_dir(&b.user_data_dir, Path::new(u))).unwrap_or(true))
        .collect();
    pick.iter().find(|b| alive(b)).cloned().ok_or_else(|| anyhow!("the workspace browser is not running (or its DevTools port does not answer); open it again with workspace_open_browser"))
}

pub fn targets(b: &BrowserRef, timeout: Duration) -> Result<Vec<Value>> {
    let port = b.port.ok_or_else(|| anyhow!("browser has no DevTools port yet"))?;
    let v = cdp::http_json(port, "GET", "/json/list", timeout)?;
    Ok(v.as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t["type"] == "page")
        .map(|t| json!({"target_id": t["id"], "title": t["title"], "url": t["url"], "ws": t["webSocketDebuggerUrl"]}))
        .collect())
}

fn opt<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty())
}
fn num(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)).or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())))
}
fn flag(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(|x| x.as_bool())
}
fn timeout_of(step: &Value, default_ms: u64) -> Duration {
    Duration::from_millis(num(step, "timeout_ms").map(|x| x.max(500) as u64).unwrap_or(default_ms))
}

/// The page a step works on: target_id, else title_contains / url_contains, else the last one used, else the first page.
fn page(id: &str, step: &Value, last: &mut Option<String>) -> Result<(BrowserRef, Value, Ws)> {
    let b = resolve(id, opt(step, "app_id"), opt(step, "user_data_dir"))?;
    let timeout = timeout_of(step, 15_000);
    let ts = targets(&b, timeout)?;
    if ts.is_empty() {
        bail!("the workspace browser has no open page");
    }
    let lc = |s: &Value| s.as_str().unwrap_or("").to_lowercase();
    let t = if let Some(tid) = opt(step, "target_id") {
        ts.iter().find(|t| t["target_id"] == tid).cloned().ok_or_else(|| anyhow!("no browser page with target_id {tid}"))?
    } else if opt(step, "title_contains").is_some() || opt(step, "url_contains").is_some() {
        ts.iter()
            .find(|t| {
                opt(step, "title_contains").map(|q| lc(&t["title"]).contains(&q.to_lowercase())).unwrap_or(true)
                    && opt(step, "url_contains").map(|q| lc(&t["url"]).contains(&q.to_lowercase())).unwrap_or(true)
            })
            .cloned()
            .ok_or_else(|| anyhow!("no browser page matches the title/url filter"))?
    } else if let Some(t) = last.as_ref().and_then(|l| ts.iter().find(|t| &t["target_id"] == l)) {
        t.clone()
    } else {
        default_page(id, &ts)
    };
    let wsurl = t["ws"].as_str().ok_or_else(|| anyhow!("page has no DevTools WebSocket (another DevTools client may hold it)"))?.to_string();
    let w = Ws::open(&wsurl, timeout)?;
    *last = t["target_id"].as_str().map(String::from);
    if let Some(tid) = last.as_ref() {
        let _ = std::fs::write(ws::dir(id).join("browser-target"), tid);
    }
    Ok((b, t, w))
}

/// With no target given: the page in front (visible tab), preferring the page this workspace
/// used last when several are in front; else the page used last; else the first page.
fn default_page(id: &str, ts: &[Value]) -> Value {
    if ts.len() == 1 {
        return ts[0].clone();
    }
    let stored = std::fs::read_to_string(ws::dir(id).join("browser-target")).ok().map(|s| s.trim().to_string());
    let visible: Vec<&Value> = ts
        .iter()
        .filter(|t| {
            t["ws"].as_str().and_then(|u| Ws::open(u, Duration::from_millis(2000)).ok()).and_then(|mut w| w.eval("document.visibilityState").ok()).map(|v| v == "visible").unwrap_or(false)
        })
        .collect();
    let is_stored = |t: &Value| stored.as_deref().map(|s| t["target_id"] == s).unwrap_or(false);
    if let Some(t) = visible.iter().find(|t| is_stored(t)).or(visible.first()) {
        return (*t).clone();
    }
    ts.iter().find(|t| is_stored(t)).cloned().unwrap_or_else(|| ts[0].clone())
}

fn validate_url(url: &str) -> Result<()> {
    let l = url.trim().to_ascii_lowercase();
    if l.starts_with("http://") || l.starts_with("https://") || l.starts_with("data:") || l == "about:blank" {
        Ok(())
    } else {
        bail!("browser URL must start with http://, https:// or data:, or be about:blank")
    }
}

fn find_exe(kind: Option<&str>) -> Result<(String, &'static str)> {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let chrome = [
        format!(r"{}\Google\Chrome\Application\chrome.exe", env("ProgramFiles")),
        format!(r"{}\Google\Chrome\Application\chrome.exe", env("ProgramFiles(x86)")),
        format!(r"{}\Google\Chrome\Application\chrome.exe", env("LOCALAPPDATA")),
    ];
    let edge = [
        format!(r"{}\Microsoft\Edge\Application\msedge.exe", env("ProgramFiles(x86)")),
        format!(r"{}\Microsoft\Edge\Application\msedge.exe", env("ProgramFiles")),
    ];
    let first = |v: &[String]| v.iter().find(|p| Path::new(p).is_file()).cloned();
    match kind.map(|k| k.to_ascii_lowercase()) {
        Some(k) if k == "chrome" => first(&chrome).map(|p| (p, "chrome")).ok_or_else(|| anyhow!("Google Chrome is not installed here; use browser=\"edge\"")),
        Some(k) if k == "edge" => first(&edge).map(|p| (p, "edge")).ok_or_else(|| anyhow!("Microsoft Edge was not found")),
        Some(k) => bail!("browser must be \"chrome\" or \"edge\", not {k:?}"),
        None => first(&chrome).map(|p| (p, "chrome")).or_else(|| first(&edge).map(|p| (p, "edge"))).ok_or_else(|| anyhow!("neither Chrome nor Edge was found; pass browser_path")),
    }
}

/// Command-line flags for a workspace-owned browser.
pub fn flags(user_data_dir: &Path, width: i32, height: i32) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", user_data_dir.display()),
        "--remote-debugging-address=127.0.0.1".into(),
        "--remote-debugging-port=0".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-sync".into(),
        // keep a browser that nobody looks at running at full speed
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-renderer-backgrounding".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-features=CalculateNativeWinOcclusion".into(),
        "--window-position=0,0".into(),
        format!("--window-size={width},{height}"),
    ]
}

pub fn open(id: &str, step: &Value, perms: &Permissions, last: &mut Option<String>) -> Result<Value> {
    let (m, _d) = ws::open(id)?;
    let url = opt(step, "url").unwrap_or("about:blank").to_string();
    validate_url(&url)?;
    let udd = opt(step, "user_data_dir").map(PathBuf::from).unwrap_or_else(|| ws::dir(id).join("browser-profile"));
    let timeout = timeout_of(step, 20_000);
    if let Some(b) = list(&m).into_iter().find(|b| same_dir(&b.user_data_dir, &udd)) {
        if alive(&b) {
            let ts = targets(&b, timeout)?;
            *last = ts.first().and_then(|t| t["target_id"].as_str()).map(String::from);
            return Ok(json!({"reused": true, "app_id": b.app_id, "pid": b.pid, "user_data_dir": b.user_data_dir, "port": b.port, "browser_target_id": last.clone(), "targets": strip_ws(&ts)}));
        }
    }
    let (exe, kind) = match opt(step, "browser_path") {
        Some(p) => (p.to_string(), "custom"),
        None => find_exe(opt(step, "browser"))?,
    };
    std::fs::create_dir_all(&udd)?;
    let port_file = udd.join("DevToolsActivePort");
    if port_file.exists() {
        std::fs::remove_file(&port_file)?;
    }
    let mut args = flags(&udd, m.width, m.height);
    args.push(url.clone());
    let app = ws::launch(id, &exe, &args, None, Some(opt(step, "name").unwrap_or("browser").to_string()), false, perms, &[])?;
    let t0 = Instant::now();
    let port = loop {
        if let Some(p) = read_port(&udd) {
            break p;
        }
        if t0.elapsed() > timeout {
            bail!("the browser (pid {}) did not open its DevTools port within {} ms", app.pid, timeout.as_millis());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let b = BrowserRef { app_id: app.app_id.clone(), pid: app.pid, user_data_dir: udd.clone(), port: Some(port) };
    let mut ts = vec![];
    while t0.elapsed() < timeout {
        ts = targets(&b, timeout).unwrap_or_default();
        if !ts.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    // Wait for the first page to load the URL, so the next call sees it rather than about:blank.
    if url != "about:blank" {
        if let Some(wsurl) = ts.first().and_then(|t| t["ws"].as_str()) {
            if let Ok(mut w) = Ws::open(wsurl, timeout) {
                while t0.elapsed() < timeout {
                    match w.eval("({h: location.href, s: document.readyState})") {
                        Ok(v) if v["h"] != "about:blank" && v["s"] == "complete" => break,
                        _ => std::thread::sleep(Duration::from_millis(120)),
                    }
                }
            }
        }
        ts = targets(&b, timeout).unwrap_or(ts);
    }
    let window = if flag(step, "wait_window").unwrap_or(true) {
        let wm = ws::WindowMatch { pid: Some(app.pid), ..Default::default() };
        match ws::wait_window(id, &wm, num(step, "window_timeout_ms").unwrap_or(10_000).max(0) as u64) {
            Ok(w) => json!(w),
            Err(_) => json!(null),
        }
    } else {
        Value::Null
    };
    *last = ts.first().and_then(|t| t["target_id"].as_str()).map(String::from);
    ws::event(id, "browser_open", json!({"app_id": app.app_id, "browser": kind, "port": port}));
    Ok(json!({"reused": false, "browser": kind, "exe": exe, "app_id": app.app_id, "pid": app.pid, "user_data_dir": udd, "port": port, "ms": t0.elapsed().as_millis() as u64, "browser_target_id": last.clone(), "targets": strip_ws(&ts), "window": window}))
}

fn strip_ws(ts: &[Value]) -> Vec<Value> {
    ts.iter().map(|t| json!({"target_id": t["target_id"], "title": t["title"], "url": t["url"]})).collect()
}

const SNAPSHOT_JS: &str = r##"(() => {
  const maxText = __MAX_TEXT__;
  const clean = (v) => String(v || "").replace(/\s+/g, " ").trim();
  const shown = (e) => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e); return r.width > 0 && r.height > 0 && s.visibility !== "hidden" && s.display !== "none"; };
  const raw = document.body ? String(document.body.innerText || "") : "";
  const labelOf = (e) => {
    if (e.labels && e.labels.length) return clean(e.labels[0].innerText);
    const l = e.getAttribute("aria-label") || e.getAttribute("placeholder") || e.title || "";
    if (l) return clean(l);
    const by = e.getAttribute("aria-labelledby");
    return by ? clean((document.getElementById(by) || {}).innerText) : "";
  };
  // A selector that matches this element and only it: its id or name when unique, else a
  // child path from the nearest ancestor with a unique id (or from the root).
  const unique = (sel, e) => { try { const m = document.querySelectorAll(sel); return m.length === 1 && m[0] === e; } catch (_) { return false; } };
  const cssOf = (e) => {
    if (e.id && unique("#" + CSS.escape(e.id), e)) return "#" + CSS.escape(e.id);
    const tag = e.tagName.toLowerCase();
    if (e.name) { const s = tag + "[name=" + JSON.stringify(e.name) + "]"; if (unique(s, e)) return s; }
    const parts = [];
    let cur = e;
    while (cur && cur.nodeType === 1 && cur !== document.documentElement) {
      if (cur !== e && cur.id && unique("#" + CSS.escape(cur.id), cur)) { parts.unshift("#" + CSS.escape(cur.id)); break; }
      const p = cur.parentElement;
      const t = cur.tagName.toLowerCase();
      const same = p ? Array.from(p.children).filter(c => c.tagName === cur.tagName) : [cur];
      parts.unshift(same.length > 1 ? t + ":nth-of-type(" + (same.indexOf(cur) + 1) + ")" : t);
      cur = p;
    }
    if (cur === document.documentElement) parts.unshift("html");
    const sel = parts.join(" > ");
    return unique(sel, e) ? sel : null;
  };
  return {
    title: String(document.title || ""),
    url: String(location.href || ""),
    text: raw.slice(0, maxText),
    text_chars: raw.length,
    text_truncated: raw.length > maxText,
    headings: Array.from(document.querySelectorAll("h1,h2,h3")).map(e => clean(e.innerText || e.textContent)).filter(Boolean).slice(0, 40),
    links: Array.from(document.querySelectorAll("a[href]")).filter(shown)
      .map(a => ({ text: clean(a.innerText || a.getAttribute("aria-label") || a.title || ""), href: String(a.href || "") }))
      .filter(l => l.text || l.href).slice(0, 80),
    inputs: Array.from(document.querySelectorAll("input,textarea,select,button,[contenteditable=''],[contenteditable='true']")).filter(shown)
      .filter(e => !(e.tagName === "INPUT" && e.type === "hidden"))
      .map(e => ({
        tag: e.tagName.toLowerCase(),
        type: e.type || null,
        name: e.name || null,
        id: e.id || null,
        label: labelOf(e) || (e.tagName === "BUTTON" ? clean(e.innerText) : ""),
        value: e.type === "password" ? (e.value ? "(set)" : "") : String(e.value !== undefined ? e.value : (e.innerText || "")).slice(0, 200),
        selector: cssOf(e),
        focused: document.activeElement === e
      })).slice(0, 60)
  };
})()"##;

const LOCATE_JS: &str = r##"(() => {
  const selector = __SELECTOR__;
  const textQuery = __TEXT__;
  const vx = __VX__, vy = __VY__;
  const clean = (v) => String(v || "").replace(/\s+/g, " ").trim();
  const visible = (e) => {
    if (!e || !(e instanceof Element)) return false;
    const s = getComputedStyle(e);
    if (s.visibility === "hidden" || s.display === "none" || Number(s.opacity) === 0) return false;
    const r = e.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };
  const clickable = "button,a,input,select,textarea,label,summary,[role='button'],[role='link'],[role='tab'],[role='menuitem'],[onclick],[tabindex]";
  let el = null, kind = null;
  if (selector !== null) {
    el = document.querySelector(selector);
    if (!el) throw new Error("no element matched selector " + selector);
    if (!visible(el)) throw new Error("element matched selector " + selector + " but is not visible");
    kind = "selector";
  } else if (textQuery !== null) {
    const needle = clean(textQuery).toLowerCase();
    if (!needle) throw new Error("text cannot be empty");
    const c = [...document.querySelectorAll(clickable), ...document.querySelectorAll("body *")]
      .filter(visible)
      .map(e => ({ e, t: clean(e.innerText || e.textContent || e.value || e.getAttribute("aria-label") || e.title || "") }))
      .filter(x => x.t.toLowerCase().includes(needle))
      .sort((a, b) => a.t.length - b.t.length);
    if (!c.length) throw new Error("no visible element contains text " + textQuery);
    el = c[0].e; kind = "text";
  } else if (vx !== null && vy !== null) {
    if (vx < 0 || vy < 0 || vx >= innerWidth || vy >= innerHeight) throw new Error("viewport point " + vx + "," + vy + " is outside the page viewport " + innerWidth + "x" + innerHeight);
    el = document.elementFromPoint(vx, vy);
    if (!el) throw new Error("no element at viewport point " + vx + "," + vy);
    kind = "viewport";
  } else if (__ALLOW_FOCUSED__) {
    el = document.activeElement; kind = "focused";
    if (!el || el === document.body) throw new Error("nothing has focus on the page; give selector or text");
  } else {
    throw new Error("give selector, text, or viewport_x + viewport_y");
  }
  if (kind !== "viewport" && kind !== "focused") {
    el = el.closest(clickable) || el;
    el.scrollIntoView({ block: "center", inline: "center" });
  }
  if (el.disabled || el.getAttribute("aria-disabled") === "true") throw new Error("the element is disabled");
  const r = el.getBoundingClientRect();
  const x = kind === "viewport" ? vx : r.left + Math.max(1, r.width / 2);
  const y = kind === "viewport" ? vy : r.top + Math.max(1, r.height / 2);
  window.__awTarget = el;
  window.__awClicked = false;
  document.addEventListener("click", () => { window.__awClicked = true; }, { capture: true, once: true });
  const a = el.closest("a[href]");
  return {
    match_kind: kind, x, y,
    tag_name: el.tagName.toLowerCase(),
    role: el.getAttribute("role"),
    text: clean(el.innerText || el.textContent || el.value || el.getAttribute("aria-label") || el.title || "").slice(0, 200),
    href: a ? a.href : null,
    rect: { x: r.x, y: r.y, width: r.width, height: r.height },
    viewport: [innerWidth, innerHeight],
    origin: performance.timeOrigin
  };
})()"##;

const DOM_CLICK_JS: &str = r##"(() => {
  const el = window.__awTarget;
  if (!el || !el.isConnected) throw new Error("the element went away before the click");
  const r = el.getBoundingClientRect();
  const x = r.left + Math.max(1, r.width / 2), y = r.top + Math.max(1, r.height / 2);
  for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) {
    const ev = type.startsWith("pointer")
      ? new PointerEvent(type, { bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0, pointerId: 1, pointerType: "mouse", isPrimary: true })
      : new MouseEvent(type, { bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 });
    el.dispatchEvent(ev);
  }
  return true;
})()"##;

const SEARCH_JS: &str = r##"(() => {
  const maxResults = __MAX_RESULTS__;
  const minVramGb = __MIN_VRAM__;
  const clean = (value) => String(value || "").replace(/\s+/g, " ").trim();
  const linesOf = (element) => Array.from(new Set(
    String(element.innerText || "")
      .split(/\n+/)
      .map(clean)
      .filter(Boolean)
  ));
  const visible = (element) => {
    const rect = element.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0 && clean(element.innerText).length > 12;
  };
  const firstText = (root, selectors) => {
    for (const selector of selectors) {
      const element = root.querySelector(selector);
      const text = clean(element && (element.innerText || element.textContent || element.getAttribute("aria-label")));
      if (text) return text;
    }
    return "";
  };
  const firstAttr = (root, selectors, attr) => {
    for (const selector of selectors) {
      const element = root.querySelector(selector);
      const value = element && element.getAttribute(attr);
      if (value) return value;
    }
    return "";
  };
  const absolutize = (href) => {
    if (!href) return null;
    try { return new URL(href, location.href).href; } catch (_) { return href; }
  };
  const findLine = (lines, patterns) => {
    for (const line of lines) {
      const lower = line.toLowerCase();
      if (patterns.some((pattern) => lower.includes(pattern))) return line;
    }
    return null;
  };
  const priceFrom = (root, lines) => {
    const direct = firstText(root, [
      ".a-price .a-offscreen",
      "[data-testid*=price i]",
      "[class*=price i] .a-offscreen",
      "[class*=price i]"
    ]);
    if (direct && /\$\s*\d/.test(direct)) return direct;
    const joined = lines.join(" ");
    const match = joined.match(/\$\s*\d[\d,]*(?:\.\d{2})?/);
    return match ? match[0].replace(/\s+/g, "") : null;
  };
  const ratingFrom = (root, lines) => {
    const aria = firstAttr(root, [
      "[aria-label*='out of 5 stars']",
      ".a-icon-alt"
    ], "aria-label") || firstText(root, [".a-icon-alt"]);
    if (aria) return clean(aria);
    const line = lines.find((line) => /out of 5 stars/i.test(line));
    return line || null;
  };
  const reviewsFrom = (root, lines) => {
    const reviewLink = firstText(root, [
      "a[href*='#customerReviews']",
      "a[href*='customerReviews']",
      "[aria-label*='ratings']"
    ]);
    if (reviewLink && !/^\d{1,2}$/.test(reviewLink)) return reviewLink;
    const parenthesized = lines.find((line) =>
      /^\([\d,]+\)$/.test(line) || /\([\d,]+\s*(?:ratings?|reviews?)?\)/i.test(line)
    );
    if (parenthesized) return parenthesized;
    const labeled = lines.find((line) => /[\d,]+\s+(?:ratings?|reviews?)/i.test(line));
    return labeled || null;
  };
  const vramFrom = (lines) => {
    const joined = lines.join(" | ");
    const matches = Array.from(joined.matchAll(/\b(\d{2,3})\s*(?:gb|g)\b/ig))
      .map((match) => Number(match[1]))
      .filter((value) => Number.isFinite(value) && value > 0 && value <= 256);
    return matches.length ? Math.max(...matches) : null;
  };
  const titleFrom = (root, lines) => {
    const title = firstText(root, [
      "h2 a span",
      "h2",
      "h3",
      "[data-testid*=title i]",
      "[class*=title i]",
      "a[aria-label]"
    ]);
    if (title && title.length > 8) return title;
    return lines
      .filter((line) => line.length > 18 && !/\$\s*\d/.test(line) && !/delivery|stars|cart/i.test(line))
      .sort((a, b) => b.length - a.length)[0] || "";
  };
  const hrefFrom = (root) => absolutize(firstAttr(root, [
    "h2 a[href]",
    "a[href*='/dp/']",
    "a[href*='/gp/product/']",
    "a[href]"
  ], "href"));
  const resultFrom = (root, index) => {
    const lines = linesOf(root);
    const title = titleFrom(root, lines);
    const href = hrefFrom(root);
    const price = priceFrom(root, lines);
    const vramGb = vramFrom(lines);
    if (!title || (!href && !price)) return null;
    const availability = findLine(lines, [
      "in stock",
      "left in stock",
      "out of stock",
      "temporarily unavailable",
      "no featured offers",
      "see options"
    ]);
    const delivery = findLine(lines, [
      "free delivery",
      "fastest delivery",
      "delivery",
      "pickup",
      "ships"
    ]);
    const badge = findLine(lines, [
      "overall pick",
      "amazon's choice",
      "best seller",
      "top brand",
      "limited time deal",
      "new on amazon"
    ]);
    const sellerOrBrand = lines.find((line) =>
      line.length <= 40 &&
      line !== title &&
      /[A-Za-z]/.test(line) &&
      !/\$\s*\d|price|stars|rating|delivery|stock|ships|pickup|cart|sponsored|options/i.test(line) &&
      !/^\d(?:\.\d)?$/.test(line)
    ) || null;
    return {
      index,
      title,
      href,
      price,
      vram_gb: vramGb,
      rating: ratingFrom(root, lines),
      review_count: reviewsFrom(root, lines),
      availability,
      delivery,
      badge,
      seller_or_brand: sellerOrBrand,
      text_excerpt: lines.slice(0, 14).join(" | ").slice(0, 1200)
    };
  };
  const selectors = [
    "[data-component-type='s-search-result']",
    "[data-testid*=product i]",
    "[data-qa*=product i]",
    "article",
    "li[role='listitem']",
    "div[role='listitem']"
  ];
  let cards = [];
  for (const selector of selectors) {
    cards = Array.from(document.querySelectorAll(selector)).filter(visible);
    if (cards.length >= 2) break;
  }
  if (cards.length === 0) {
    cards = Array.from(document.querySelectorAll("h2,h3"))
      .map((heading) => heading.closest("div,li,article"))
      .filter(Boolean)
      .filter(visible);
  }
  const seen = new Set();
  const results = [];
  for (const card of cards) {
    if (seen.has(card)) continue;
    seen.add(card);
    const result = resultFrom(card, results.length + 1);
    if (result && minVramGb !== null && (result.vram_gb === null || result.vram_gb < minVramGb)) continue;
    if (result) results.push(result);
    if (results.length >= maxResults) break;
  }
  return {
    title: String(document.title || ""),
    url: String(location.href || ""),
    result_count: results.length,
    results
  };
})()"##;

fn js_str(v: Option<&str>) -> String {
    v.map(|s| serde_json::to_string(s).unwrap_or_else(|_| "null".into())).unwrap_or_else(|| "null".into())
}

fn snapshot_with(w: &mut Ws, max_text: usize) -> Result<Value> {
    w.eval(&SNAPSHOT_JS.replace("__MAX_TEXT__", &max_text.to_string()))
}

fn max_text(step: &Value) -> usize {
    num(step, "max_text_chars").map(|x| x.clamp(0, 200_000) as usize).unwrap_or(6000)
}

/// Wait until a new document finished loading (or the time is up).
fn wait_load(w: &mut Ws, origin_before: f64, timeout: Duration) -> bool {
    wait_load_begun(w, origin_before, timeout, timeout)
}

/// As wait_load, but give up when no new page has begun within `begin`.
fn wait_load_begun(w: &mut Ws, origin_before: f64, begin: Duration, timeout: Duration) -> bool {
    let t0 = Instant::now();
    let mut begun = false;
    while t0.elapsed() < if begun { timeout } else { begin.min(timeout) } {
        if let Ok(v) = w.eval("({o: performance.timeOrigin, s: document.readyState})") {
            begun = v["o"].as_f64().unwrap_or(origin_before) != origin_before;
            if begun && v["s"] == "complete" {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    false
}

fn origin(w: &mut Ws) -> f64 {
    w.eval("performance.timeOrigin").ok().and_then(|v| v.as_f64()).unwrap_or(0.0)
}

pub fn snapshot(id: &str, step: &Value, last: &mut Option<String>) -> Result<Value> {
    let (_b, t, mut w) = page(id, step, last)?;
    let mut s = snapshot_with(&mut w, max_text(step))?;
    s["target_id"] = t["target_id"].clone();
    Ok(s)
}

pub fn navigate(id: &str, step: &Value, last: &mut Option<String>) -> Result<Value> {
    let url = opt(step, "url").ok_or_else(|| anyhow!("browser_navigate needs \"url\""))?;
    validate_url(url)?;
    let (_b, t, mut w) = page(id, step, last)?;
    let t0 = Instant::now();
    let before = origin(&mut w);
    let r = w.call("Page.navigate", json!({"url": url}))?;
    if let Some(e) = r.get("errorText").and_then(|e| e.as_str()) {
        bail!("navigation to {url} failed: {e}");
    }
    let loaded = if r.get("loaderId").is_some() { wait_load(&mut w, before, timeout_of(step, 20_000)) } else { true };
    if let Some(ms) = num(step, "wait_ms") {
        std::thread::sleep(Duration::from_millis(ms.clamp(0, 30_000) as u64));
    }
    let mut out = json!({"navigated": url, "loaded": loaded, "ms": t0.elapsed().as_millis() as u64, "target_id": t["target_id"]});
    if flag(step, "snapshot").unwrap_or(true) {
        out["snapshot"] = snapshot_with(&mut w, max_text(step))?;
    } else {
        out["title"] = w.eval("document.title").unwrap_or(Value::Null);
        out["url"] = w.eval("location.href").unwrap_or(Value::Null);
    }
    Ok(out)
}

fn locate(w: &mut Ws, step: &Value, allow_focused: bool) -> Result<Value> {
    let js = LOCATE_JS
        .replace("__SELECTOR__", &js_str(opt(step, "selector")))
        .replace("__TEXT__", &js_str(opt(step, "text").filter(|_| !allow_focused)))
        .replace("__VX__", &num(step, "viewport_x").map(|v| v.to_string()).unwrap_or("null".into()))
        .replace("__VY__", &num(step, "viewport_y").map(|v| v.to_string()).unwrap_or("null".into()))
        .replace("__ALLOW_FOCUSED__", if allow_focused { "true" } else { "false" });
    w.eval(&js)
}

pub fn click(id: &str, step: &Value, last: &mut Option<String>) -> Result<Value> {
    let (_b, t, mut w) = page(id, step, last)?;
    let t0 = Instant::now();
    let found = locate(&mut w, step, false)?;
    let (x, y) = (found["x"].as_f64().unwrap_or(0.0), found["y"].as_f64().unwrap_or(0.0));
    let before = found["origin"].as_f64().unwrap_or(0.0);
    // Trusted input through DevTools first; it needs no painted window.
    let keep = w.deadline;
    w.deadline = Duration::from_millis(3000);
    let input = (|| -> Result<()> {
        w.call("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y}))?;
        w.call("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}))?;
        w.call("Input.dispatchMouseEvent", json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?;
        Ok(())
    })();
    w.deadline = keep;
    std::thread::sleep(Duration::from_millis(80));
    let after = w.eval("({c: window.__awClicked === true, o: performance.timeOrigin})").unwrap_or(json!({"c": false, "o": -1.0}));
    let landed = after["c"] == true || after["o"].as_f64().unwrap_or(before) != before;
    let method = if input.is_ok() && landed {
        "cdp_input"
    } else {
        w.eval(DOM_CLICK_JS)?;
        "dom_event"
    };
    let navigated = if found["href"].is_string() || method == "cdp_input" {
        std::thread::sleep(Duration::from_millis(150));
        let o = w.eval("performance.timeOrigin").ok().and_then(|v| v.as_f64());
        match o {
            Some(o) if o != before => {
                wait_load(&mut w, before, timeout_of(step, 15_000));
                true
            }
            None => {
                wait_load(&mut w, before, timeout_of(step, 15_000));
                true
            }
            _ => false,
        }
    } else {
        false
    };
    if let Some(ms) = num(step, "wait_ms") {
        std::thread::sleep(Duration::from_millis(ms.clamp(0, 30_000) as u64));
    }
    let mut clicked = found.clone();
    if let Value::Object(o) = &mut clicked {
        o.remove("origin");
    }
    let mut out = json!({"clicked": clicked, "method": method, "navigated": navigated, "ms": t0.elapsed().as_millis() as u64, "target_id": t["target_id"]});
    if flag(step, "snapshot").unwrap_or(true) {
        out["snapshot"] = snapshot_with(&mut w, max_text(step))?;
    }
    Ok(out)
}

/// Before Enter: note the events it causes. Whether a script of the page takes one shows only
/// after all its handlers ran, so the events themselves are kept.
const WATCH_ENTER_JS: &str = r##"(() => {
  const seen = window.__awEnter = { submit: null, keys: [] };
  const once = { capture: true, once: true };
  addEventListener("submit", (e) => { seen.submit = e; }, once);
  for (const type of ["keydown", "keypress"]) addEventListener(type, (e) => { seen.keys.push(e); }, once);
  return true;
})()"##;

const ENTER_TAKEN_JS: &str = r##"(() => {
  const seen = window.__awEnter;
  if (!seen) return "browser";
  if (seen.submit) return seen.submit.defaultPrevented ? "script" : "browser";
  return seen.keys.some((e) => e.defaultPrevented) ? "script" : null;
})()"##;

/// Who took the Enter that was sent: the browser, which sends the form and loads the answer as a
/// new page, a script of the page, or no one.
#[derive(PartialEq)]
enum Taken {
    Browser,
    Script,
    NoOne,
}

fn enter_taken(w: &mut Ws) -> Taken {
    match w.eval(ENTER_TAKEN_JS) {
        Ok(v) if v == "browser" => Taken::Browser,
        Ok(Value::Null | Value::Bool(false)) => Taken::NoOne,
        Ok(_) => Taken::Script,
        // No answer: the page is changing.
        Err(_) => Taken::Browser,
    }
}

pub fn type_text(id: &str, step: &Value, last: &mut Option<String>) -> Result<Value> {
    let text = step.get("text").and_then(|x| x.as_str()).ok_or_else(|| anyhow!("browser_type needs \"text\""))?;
    let (_b, t, mut w) = page(id, step, last)?;
    let t0 = Instant::now();
    let found = locate(&mut w, step, true)?;
    let _ = w.call("Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
    let clear = flag(step, "clear").unwrap_or(false);
    w.eval(&format!(
        r#"(() => {{ const e = window.__awTarget; e.focus(); if ({clear}) {{ if ("value" in e) {{ e.value = ""; e.dispatchEvent(new Event("input", {{bubbles: true}})); }} else {{ document.execCommand("selectAll"); document.execCommand("delete"); }} }} else if ("value" in e && typeof e.setSelectionRange === "function") {{ try {{ e.setSelectionRange(e.value.length, e.value.length); }} catch (_) {{}} }} return true; }})()"#
    ))?;
    let before: String = w.eval(r#"(() => { const e = window.__awTarget; return String("value" in e ? e.value : e.innerText); })()"#)?.as_str().unwrap_or("").to_string();
    w.call("Input.insertText", json!({"text": text}))?;
    let now: String = w.eval(r#"(() => { const e = window.__awTarget; return String("value" in e ? e.value : e.innerText); })()"#)?.as_str().unwrap_or("").to_string();
    let mut method = "cdp_insert_text";
    if !text.is_empty() && now == before {
        // Fallback: set the value the way frameworks expect and fire input/change.
        w.eval(&format!(
            r#"(() => {{ const e = window.__awTarget; const t = {}; if ("value" in e) {{ const p = Object.getPrototypeOf(e); const d = Object.getOwnPropertyDescriptor(p, "value"); const v = e.value + t; d && d.set ? d.set.call(e, v) : (e.value = v); e.dispatchEvent(new Event("input", {{bubbles: true}})); e.dispatchEvent(new Event("change", {{bubbles: true}})); }} else {{ document.execCommand("insertText", false, t); }} return true; }})()"#,
            js_str(Some(text))
        ))?;
        method = "dom_value";
    }
    let mut submitted = false;
    let mut script = false;
    if flag(step, "submit").unwrap_or(false) {
        let before_o = origin(&mut w);
        w.eval(WATCH_ENTER_JS)?;
        for (ty, extra) in [("rawKeyDown", json!({})), ("char", json!({"text": "\r"})), ("keyUp", json!({}))] {
            let mut p = json!({"type": ty, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13});
            if let (Value::Object(a), Value::Object(b)) = (&mut p, extra) {
                a.extend(b);
            }
            w.call("Input.dispatchKeyEvent", p)?;
        }
        std::thread::sleep(Duration::from_millis(250));
        let mut taken = enter_taken(&mut w);
        if taken == Taken::NoOne {
            let _ = w.eval(r#"(() => { const f = window.__awTarget && window.__awTarget.form; if (f) { f.requestSubmit ? f.requestSubmit() : f.submit(); return true; } return false; })()"#);
            taken = enter_taken(&mut w);
        }
        script = taken == Taken::Script;
        // A script may show the answer in the same page, or open a new one when it has it.
        let timeout = timeout_of(step, 15_000);
        wait_load_begun(&mut w, before_o, if taken == Taken::Browser { timeout } else { Duration::from_secs(2) }, timeout);
        submitted = true;
    }
    let mut target = found.clone();
    if let Value::Object(o) = &mut target {
        o.remove("origin");
    }
    let mut out = json!({"typed_chars": text.chars().count(), "method": method, "into": target, "submitted": submitted, "ms": t0.elapsed().as_millis() as u64, "target_id": t["target_id"]});
    if script {
        out["note"] = json!("a script of the page took Enter, and the form was not sent a second time: see in the page what it did");
    }
    if flag(step, "snapshot").unwrap_or(submitted) {
        out["snapshot"] = snapshot_with(&mut w, max_text(step))?;
    }
    Ok(out)
}

pub fn search_results(id: &str, step: &Value, last: &mut Option<String>) -> Result<Value> {
    let (_b, t, mut w) = page(id, step, last)?;
    let js = SEARCH_JS
        .replace("__MAX_RESULTS__", &num(step, "max_results").unwrap_or(20).clamp(1, 100).to_string())
        .replace("__MIN_VRAM__", &num(step, "min_vram_gb").map(|v| v.to_string()).unwrap_or("null".into()));
    let mut v = w.eval(&js)?;
    v["target_id"] = t["target_id"].clone();
    Ok(v)
}

pub fn screenshot(id: &str, step: &Value, last: &mut Option<String>) -> Result<(Value, Shot)> {
    let (_b, t, mut w) = page(id, step, last)?;
    let t0 = Instant::now();
    let full = flag(step, "full_page").unwrap_or(false);
    let mut params = json!({"format": "png", "captureBeyondViewport": full, "fromSurface": true});
    if full {
        // The whole layout, not only the viewport: clip to the content size.
        let m = w.call("Page.getLayoutMetrics", json!({}))?;
        let size = m.get("cssContentSize").or_else(|| m.get("contentSize")).cloned().unwrap_or(Value::Null);
        let (cw, ch) = (size["width"].as_f64().unwrap_or(0.0), size["height"].as_f64().unwrap_or(0.0));
        if cw > 0.0 && ch > 0.0 {
            params["clip"] = json!({"x": 0, "y": 0, "width": cw.ceil(), "height": ch.min(16384.0).ceil(), "scale": 1});
        }
    }
    let r = w.call("Page.captureScreenshot", params)?;
    let data = r["data"].as_str().ok_or_else(|| anyhow!("no image data from Page.captureScreenshot"))?;
    use base64::Engine;
    let png = base64::engine::general_purpose::STANDARD.decode(data)?;
    let mut img = image::load_from_memory(&png)?;
    let mut scale = 1.0;
    let mut png = png;
    if let Some(mw) = num(step, "max_width").map(|v| v as u32) {
        if img.width() > mw && mw >= 200 {
            scale = mw as f64 / img.width() as f64;
            img = img.resize_exact(mw, ((img.height() as f64 * scale).round() as u32).max(1), image::imageops::FilterType::Triangle);
            png.clear();
            img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        }
    }
    let path = match opt(step, "output_path") {
        Some(p) => PathBuf::from(p),
        None => ws::next_shot(id, "-browser")?,
    };
    std::fs::write(&path, &png)?;
    let title = w.eval("document.title").unwrap_or(Value::Null);
    let url = w.eval("location.href").unwrap_or(Value::Null);
    let detail = json!({"path": path, "width": img.width(), "height": img.height(), "scale": scale, "title": title, "url": url, "target_id": t["target_id"], "ms": t0.elapsed().as_millis() as u64, "note": "viewport pixels of the page: pass them (divided by scale) to workspace_browser_click viewport_x/viewport_y"});
    Ok((detail, Shot { width: img.width(), height: img.height(), png, path, scale, origin: (0, 0), notes: vec![] }))
}

pub fn targets_report(id: &str, step: &Value) -> Result<Value> {
    let m = ws::load(id)?;
    let mut out = vec![];
    for b in list(&m) {
        if opt(step, "app_id").map(|a| a != b.app_id).unwrap_or(false) {
            continue;
        }
        if opt(step, "user_data_dir").map(|u| !same_dir(&b.user_data_dir, Path::new(u))).unwrap_or(false) {
            continue;
        }
        let live = alive(&b);
        let ts = if live { targets(&b, timeout_of(step, 5_000)).map(|t| strip_ws(&t)).unwrap_or_default() } else { vec![] };
        out.push(json!({"app_id": b.app_id, "pid": b.pid, "user_data_dir": b.user_data_dir, "port": b.port, "running": live, "targets": ts}));
    }
    Ok(json!({"browsers": out}))
}

/// Insert text into the focused field of the page in front in this browser (used by paste).
pub fn insert_text(id: &str, app_id: &str, text: &str) -> Result<Value> {
    let mut last = None;
    let (_b, t, mut w) = page(id, &json!({"app_id": app_id}), &mut last)?;
    w.call("Input.insertText", json!({"text": text}))?;
    Ok(json!({"target_id": t["target_id"]}))
}

const SELECTION_JS: &str = r##"(() => {
  const cut = __CUT__;
  const fits = (t) => t.length > 0 && new TextEncoder().encode(t).length <= __MAX__;
  const e = document.activeElement;
  if (e && (e.tagName === "INPUT" || e.tagName === "TEXTAREA") && typeof e.selectionStart === "number") {
    if (e.type === "password") throw new Error("copying from a password field is blocked");
    const a = e.selectionStart, b = e.selectionEnd;
    const t = e.value.slice(a, b);
    let deleted = false;
    if (cut && fits(t) && !e.readOnly && !e.disabled) {
      e.setRangeText("", a, b, "end");
      e.dispatchEvent(new Event("input", { bubbles: true }));
      deleted = true;
    }
    return { text: t, deleted };
  }
  const s = window.getSelection();
  const t = s ? s.toString() : "";
  let deleted = false;
  if (cut && fits(t) && e && e.isContentEditable) {
    document.execCommand("delete");
    deleted = true;
  }
  return { text: t, deleted };
})()"##;

/// The selected text of the page in front in this browser (the focused field's selection, else the page
/// selection), read through DevTools; with cut, an editable selection that fits in max_bytes is deleted.
pub fn selection(id: &str, app_id: &str, cut: bool, max_bytes: usize) -> Result<(String, bool)> {
    let mut last = None;
    let (_b, _t, mut w) = page(id, &json!({"app_id": app_id}), &mut last)?;
    let v = w.eval(&SELECTION_JS.replace("__CUT__", if cut { "true" } else { "false" }).replace("__MAX__", &max_bytes.to_string()))?;
    Ok((v["text"].as_str().unwrap_or("").to_string(), v["deleted"] == true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{value, Browser, Folder, FormPage, Workspace};
    use std::sync::atomic::Ordering;

    #[test]
    fn a_form_that_a_script_sends_is_sent_once() {
        // The first page does nothing on Enter, and there the form still has to be sent.
        for (enter_sends, name) in [(false, "enteroff"), (true, "enteron")] {
            let (page, browser) = FormPage::open(enter_sends);
            let dir = Folder::new(name);
            let ws = Workspace::on_paper(name, false, vec![browser.app("app-1", 4, &dir.0)]);
            let step = json!({"action": "browser_type", "selector": "#m", "text": "hello", "submit": true, "snapshot": false});
            let r = type_text(&ws.id, &step, &mut None).unwrap();
            assert_eq!(r["submitted"], true, "{r}");
            assert_eq!(page.sent.load(Ordering::SeqCst), 1, "times the form was sent, when Enter in the field sends it: {enter_sends}");
            assert!(r["ms"].as_u64().unwrap() < 8000, "waited for a new page that never comes: {r}");
        }
    }

    #[test]
    fn every_page_picture_keeps_its_own_file() {
        use base64::Engine;
        let n = std::sync::atomic::AtomicU32::new(0);
        let browser = Browser::start(move |method, _| match method {
            "Page.captureScreenshot" => {
                let shade = n.fetch_add(60, Ordering::SeqCst) as u8;
                let mut png = std::io::Cursor::new(vec![]);
                image::RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255])).write_to(&mut png, image::ImageFormat::Png).unwrap();
                json!({"data": base64::engine::general_purpose::STANDARD.encode(png.into_inner())})
            }
            _ => value(json!("test")),
        });
        let dir = Folder::new("pageshots");
        let ws = Workspace::on_paper("pageshots", false, vec![browser.app("app-1", 4, &dir.0)]);
        let shots: Vec<Shot> = (0..4).map(|_| screenshot(&ws.id, &json!({}), &mut None).unwrap().1).collect();
        let lost = shots.iter().filter(|s| std::fs::read(&s.path).unwrap() != s.png).count();
        assert_eq!(lost, 0, "pictures of 4 overwritten by a later one: {:?}", shots.iter().map(|s| s.path.file_name().unwrap()).collect::<Vec<_>>());
    }
}

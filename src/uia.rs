//! UI Automation inside a workspace. Every call runs on a fresh thread that is first moved
//! onto the workspace desktop: UIA only reaches windows on the calling thread's desktop.

use crate::win;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITogglePattern, UIValuePattern};
use uiautomation::types::Handle;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Selector {
    /// Exact accessible name (case-insensitive).
    pub name: Option<String>,
    /// Part of the accessible name (case-insensitive).
    pub name_contains: Option<String>,
    pub automation_id: Option<String>,
    /// UIA control type, for example Button, Edit, MenuItem, TabItem, ComboBox, ListItem.
    pub control_type: Option<String>,
    pub class_name: Option<String>,
    /// Which match to use when several match (0 = first, in tree order).
    pub index: Option<usize>,
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.name_contains.is_none() && self.automation_id.is_none() && self.control_type.is_none() && self.class_name.is_none()
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Node {
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    pub class_name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub enabled: bool,
    pub depth: usize,
}

/// Run f on a thread attached to the workspace desktop, with UIA ready.
pub fn on_desktop<R: Send + 'static>(desktop: &str, f: impl FnOnce(&UIAutomation) -> Result<R> + Send + 'static) -> Result<R> {
    let name = desktop.to_string();
    std::thread::spawn(move || -> Result<R> {
        let d = win::open_desktop(&name)?;
        win::set_thread_desktop(&d)?;
        let auto = {
            use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
            use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation};
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            match unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) } {
                Ok(a) => UIAutomation::from(a),
                Err(_) => UIAutomation::new().map_err(|e| anyhow!("UI Automation unavailable: {e}"))?,
            }
        };
        tune(&auto);
        f(&auto)
    })
    .join()
    .map_err(|_| anyhow!("UI Automation thread panicked"))?
}

/// UIA waits its whole connection timeout (2 s by default) on some calls into another desktop
/// before returning success. A short timeout keeps each action fast; override with
/// AGENT_WORKSPACE_UIA_TIMEOUT_MS.
fn tune(auto: &UIAutomation) {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomation2};
    let ms: u32 = std::env::var("AGENT_WORKSPACE_UIA_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let a: &IUIAutomation = auto.as_ref();
    if let Ok(a2) = a.cast::<IUIAutomation2>() {
        unsafe {
            let _ = a2.SetConnectionTimeout(ms);
            let _ = a2.SetTransactionTimeout(10_000);
        }
    }
}

/// Like on_desktop, but returns after wait_ms even if the call has not returned yet. Pattern
/// calls into a hidden desktop apply at once but often take 2 s to return; the thread finishes
/// on its own. Ok(None) means "sent, still returning".
pub fn on_desktop_quick<R: Send + 'static>(desktop: &str, wait_ms: u64, f: impl FnOnce(&UIAutomation) -> Result<R> + Send + 'static) -> Result<Option<R>> {
    let name = desktop.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = (|| -> Result<R> {
            let d = win::open_desktop(&name)?;
            win::set_thread_desktop(&d)?;
            let auto = {
            use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
            use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation};
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            match unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) } {
                Ok(a) => UIAutomation::from(a),
                Err(_) => UIAutomation::new().map_err(|e| anyhow!("UI Automation unavailable: {e}"))?,
            }
        };
            f(&auto)
        })();
        let _ = tx.send(r);
    });
    match rx.recv_timeout(std::time::Duration::from_millis(wait_ms)) {
        Ok(r) => r.map(Some),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(_) => Err(anyhow!("UI Automation thread ended without a result")),
    }
}

fn node(e: &UIElement, depth: usize) -> Node {
    let r = e.get_bounding_rectangle().ok();
    let (l, t, rr, b) = r.map(|r| (r.get_left(), r.get_top(), r.get_right(), r.get_bottom())).unwrap_or((0, 0, 0, 0));
    Node {
        name: e.get_name().unwrap_or_default(),
        control_type: e.get_control_type().map(|c| format!("{c:?}")).unwrap_or_default(),
        automation_id: e.get_automation_id().unwrap_or_default(),
        class_name: e.get_classname().unwrap_or_default(),
        x: l,
        y: t,
        width: rr - l,
        height: b - t,
        enabled: e.is_enabled().unwrap_or(false),
        depth,
    }
}

fn matches(n: &Node, s: &Selector) -> bool {
    let lc = |a: &str| a.to_lowercase();
    s.name.as_ref().map(|v| lc(&n.name) == lc(v)).unwrap_or(true)
        && s.name_contains.as_ref().map(|v| lc(&n.name).contains(&lc(v))).unwrap_or(true)
        && s.automation_id.as_ref().map(|v| &n.automation_id == v).unwrap_or(true)
        && s.control_type.as_ref().map(|v| lc(&n.control_type) == lc(v) || lc(&n.control_type) == format!("{}control", lc(v))).unwrap_or(true)
        && s.class_name.as_ref().map(|v| lc(&n.class_name) == lc(v)).unwrap_or(true)
}

/// Breadth-first walk of the control view under a window, bounded by depth and node count.
fn walk(auto: &UIAutomation, root: &UIElement, max_depth: usize, max_nodes: usize, mut visit: impl FnMut(&UIElement, &Node) -> bool) -> Result<usize> {
    let walker: UITreeWalker = auto.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
    let mut q: VecDeque<(UIElement, usize)> = VecDeque::new();
    q.push_back((root.clone(), 0));
    let mut seen = 0usize;
    while let Some((e, depth)) = q.pop_front() {
        let n = node(&e, depth);
        seen += 1;
        if !visit(&e, &n) || seen >= max_nodes {
            break;
        }
        if depth < max_depth {
            if let Ok(mut c) = walker.get_first_child(&e) {
                loop {
                    q.push_back((c.clone(), depth + 1));
                    match walker.get_next_sibling(&c) {
                        Ok(n) => c = n,
                        Err(_) => break,
                    }
                }
            }
        }
    }
    Ok(seen)
}

fn root_of(auto: &UIAutomation, hwnd: i64) -> Result<UIElement> {
    auto.element_from_handle(Handle::from(hwnd as isize)).map_err(|e| anyhow!("window {hwnd} not reachable by UI Automation: {e}"))
}

pub fn tree(desktop: &str, hwnd: i64, max_depth: usize, max_nodes: usize, interactive_only: bool) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let root = root_of(auto, hwnd)?;
        let mut out = vec![];
        let seen = walk(auto, &root, max_depth, max_nodes, |_, n| {
            let interesting = !interactive_only
                || matches!(n.control_type.as_str(), "Button" | "Edit" | "MenuItem" | "TabItem" | "ComboBox" | "ListItem" | "CheckBox" | "RadioButton" | "Hyperlink" | "TreeItem" | "SplitButton" | "MenuBar" | "Menu" | "DataItem" | "Document")
                || n.depth == 0;
            if interesting && (n.width > 0 || n.depth == 0) {
                out.push(n.clone());
            }
            true
        })?;
        Ok(json!({"nodes": out, "visited": seen, "truncated": seen >= max_nodes}))
    })
}

fn find_in(auto: &UIAutomation, root: &UIElement, sel: &Selector, max_depth: usize, max_nodes: usize) -> Result<Vec<(UIElement, Node)>> {
    let mut found = vec![];
    let want = sel.index.unwrap_or(0) + 1;
    walk(auto, root, max_depth, max_nodes, |e, n| {
        if matches(n, sel) {
            found.push((e.clone(), n.clone()));
        }
        found.len() < want.max(25)
    })?;
    Ok(found)
}

pub fn find(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, max_nodes: usize) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let root = root_of(auto, hwnd)?;
        let found = find_in(auto, &root, &sel, max_depth, max_nodes)?;
        Ok(json!({"matches": found.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>()}))
    })
}

fn pick(auto: &UIAutomation, hwnd: i64, sel: &Selector, max_depth: usize) -> Result<(UIElement, Node)> {
    if sel.is_empty() {
        bail!("give at least one of name, name_contains, automation_id, control_type, class_name");
    }
    let root = root_of(auto, hwnd)?;
    let found = find_in(auto, &root, sel, max_depth, 6000)?;
    let i = sel.index.unwrap_or(0);
    let n = found.len();
    found.into_iter().nth(i).ok_or_else(|| anyhow!("no element matches {} (found {n})", serde_json::to_string(sel).unwrap_or_default()))
}

/// Press an element the way its control expects: Invoke, Toggle, Select or Expand.
pub fn invoke(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let t0 = std::time::Instant::now();
        let (e, n) = pick(auto, hwnd, &sel, max_depth)?;
        let find_ms = t0.elapsed().as_millis() as u64;
        // Classic Win32 buttons: a posted BM_CLICK is instant; UIA Invoke waits on the dialog.
        if n.class_name == "Button" {
            if let Ok(h) = e.get_native_window_handle() {
                let raw: isize = h.into();
                if raw != 0 && win::press_button(raw as _) {
                    return Ok(json!({"done": "bm_click", "element": n}));
                }
            }
        }
        let how = if let Ok(p) = e.get_pattern::<UIInvokePattern>() {
            p.invoke().map(|_| "invoke")
        } else if let Ok(p) = e.get_pattern::<UITogglePattern>() {
            p.toggle().map(|_| "toggle")
        } else if let Ok(p) = e.get_pattern::<UISelectionItemPattern>() {
            p.select().map(|_| "select")
        } else if let Ok(p) = e.get_pattern::<UIExpandCollapsePattern>() {
            p.expand().map(|_| "expand")
        } else {
            return Err(anyhow!("element {:?} ({}) has no invoke, toggle, select or expand pattern; click its centre instead ({}, {})", n.name, n.control_type, n.x + n.width / 2, n.y + n.height / 2));
        };
        let how = how.map_err(|err| anyhow!("{err}"))?;
        Ok(json!({"done": how, "element": n, "find_ms": find_ms, "total_ms": t0.elapsed().as_millis() as u64}))
    })
}

pub fn set_value(desktop: &str, hwnd: i64, sel: Selector, value: String, max_depth: usize) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth)?;
        // Classic Win32 edit boxes: WM_SETTEXT is instant; UIA SetValue waits on the dialog.
        if n.class_name.to_ascii_lowercase().contains("edit") {
            if let Ok(h) = e.get_native_window_handle() {
                let raw: isize = h.into();
                if raw != 0 && win::set_text(raw as _, &value) {
                    return Ok(json!({"done": "settext", "element": n, "value_now": win::get_text(raw as _)}));
                }
            }
        }
        if let Ok(p) = e.get_pattern::<UIValuePattern>() {
            p.set_value(&value).map_err(|err| anyhow!("{err}"))?;
            let now = p.get_value().unwrap_or_default();
            return Ok(json!({"done": "value", "element": n, "value_now": now}));
        }
        if let Ok(h) = e.get_native_window_handle() {
            let raw: isize = h.into();
            if raw != 0 && win::set_text(raw as _, &value) {
                return Ok(json!({"done": "settext", "element": n}));
            }
        }
        Err(anyhow!("element {:?} ({}) takes no value; focus it and use workspace_type_text", n.name, n.control_type))
    })
}

pub fn read(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth)?;
        let value = e.get_pattern::<UIValuePattern>().ok().and_then(|p| p.get_value().ok());
        let toggled = e.get_pattern::<UITogglePattern>().ok().and_then(|p| p.get_toggle_state().ok()).map(|s| format!("{s:?}"));
        Ok(json!({"element": n, "value": value, "toggle_state": toggled, "help": e.get_help_text().unwrap_or_default()}))
    })
}

pub fn focus(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth)?;
        e.set_focus().map_err(|err| anyhow!("{err}"))?;
        Ok(json!({"focused": n}))
    })
}

/// Run an action that finds an element and then calls a pattern on it: errors from finding come
/// back normally (they happen fast); a pattern call that is slow to return is reported as sent.
fn quick(desktop: &str, f: impl FnOnce(&UIAutomation) -> Result<Value> + Send + 'static) -> Result<Value> {
    let wait: u64 = std::env::var("AGENT_WORKSPACE_UIA_WAIT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    match on_desktop_quick(desktop, wait, f)? {
        Some(v) => Ok(v),
        None => Ok(json!({"done": "sent", "note": "applied; the control is still answering (normal on a hidden desktop). Check the result with ui_read or a screenshot."})),
    }
}

//! One step executor shared by single tools, workspace_batch and recipe_run.
//! Every executed step is written to the workspace event log, so a run that worked can be
//! saved as a recipe without retyping it.

use crate::uia::{self, Selector};
use crate::win;
use crate::ws::{self, Shot, WindowMatch};
use crate::Permissions;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Ctx {
    pub last_window: Option<i64>,
    /// Last control clicked, used as the keyboard target when nothing inside the window has focus.
    pub last_control: Option<i64>,
    pub shots: Vec<Shot>,
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}
fn i(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())))
}
fn b(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(|x| x.as_bool())
}

pub fn window_match(step: &Value) -> WindowMatch {
    let mut wm: WindowMatch = step.get("window").filter(|w| w.is_object()).and_then(|w| serde_json::from_value(w.clone()).ok()).unwrap_or_default();
    if wm.window_id.is_none() {
        wm.window_id = i(step, "window_id");
    }
    if wm.title_contains.is_none() {
        wm.title_contains = s(step, "title_contains").map(String::from);
    }
    if wm.app.is_none() {
        wm.app = s(step, "app").map(String::from);
    }
    wm
}

fn selector(step: &Value) -> Selector {
    Selector {
        name: s(step, "name").map(String::from),
        name_contains: s(step, "name_contains").map(String::from),
        automation_id: s(step, "automation_id").map(String::from),
        control_type: s(step, "control_type").map(String::from),
        class_name: s(step, "class_name").map(String::from),
        index: i(step, "index").map(|x| x as usize),
    }
}

fn modifiers(step: &Value) -> Result<Vec<u16>> {
    let raw: Vec<String> = match step.get("modifiers") {
        Some(Value::String(s)) => s.split(|c| c == '+' || c == ',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    raw.iter().map(|m| win::vk(m).ok_or_else(|| anyhow!("unknown modifier {m:?}"))).collect()
}

/// Target window for keyboard and UIA steps: explicit match, else the last one used, else the top window.
fn target(id: &str, step: &Value, ctx: &Ctx) -> Result<(ws::Manifest, win::Desktop, win::WinInfo)> {
    let (m, d) = ws::open(id)?;
    let mut wm = window_match(step);
    if wm.is_empty() {
        if let Some(last) = ctx.last_window {
            if win::is_window(win::hwnd(last)) {
                wm.window_id = Some(last);
            }
        }
    }
    let w = ws::resolve(&m, &d, &wm)?;
    Ok((m, d, w))
}

/// Where keys go: the focused control of the window; if nothing inside has focus, the control
/// clicked last in that window.
fn keyboard_target(m: &ws::Manifest, w: &win::WinInfo, ctx: &Ctx) -> Result<windows_sys::Win32::Foundation::HWND> {
    let top = win::hwnd(w.window_id);
    let f = win::focus_of(top);
    if f == top {
        if let Some(c) = ctx.last_control.map(win::hwnd) {
            if win::is_window(c) && win::root_of(c) == top {
                let raw = c as isize;
                win::on_desktop(&m.desktop, move || win::focus_control(raw as _))?;
                return Ok(c);
            }
        }
    }
    Ok(f)
}

/// Execute one step. Returns a small JSON detail on success.
pub fn run(id: &str, step: &Value, ctx: &mut Ctx, perms: &Permissions) -> Result<Value> {
    let action = s(step, "action").ok_or_else(|| anyhow!("step needs an \"action\""))?.to_ascii_lowercase();
    let out = match action.as_str() {
        "click" | "double_click" | "right_click" | "move" => {
            let (m, d) = ws::open(id)?;
            let (mut x, mut y) = (i(step, "x").ok_or_else(|| anyhow!("click needs x"))? as i32, i(step, "y").ok_or_else(|| anyhow!("click needs y"))? as i32);
            let wm = window_match(step);
            if !wm.is_empty() {
                let w = ws::resolve(&m, &d, &wm)?;
                x += w.x;
                y += w.y;
                ctx.last_window = Some(w.window_id);
            }
            if action == "move" {
                win::post_move(&d, x, y)?;
                json!({"moved": [x, y]})
            } else {
                let button = match (action.as_str(), s(step, "button")) {
                    ("right_click", _) | (_, Some("right")) => win::Button::Right,
                    (_, Some("middle")) => win::Button::Middle,
                    _ => win::Button::Left,
                };
                let count = if action == "double_click" || b(step, "double").unwrap_or(false) { 2 } else { 1 };
                let t = win::post_click(&d, x, y, button, count)?;
                if let Some(top) = win::top_window_at(&d, x, y) {
                    ctx.last_window = Some(top as isize as i64);
                }
                ctx.last_control = Some(t as isize as i64);
                if win::is_text_input(t) {
                    std::thread::sleep(Duration::from_millis(30));
                    let raw = t as isize;
                    win::on_desktop(&m.desktop, move || win::focus_control(raw as _))?;
                }
                json!({"clicked": [x, y], "target_class": win::class(t)})
            }
        }
        "drag" => {
            let (_m, d) = ws::open(id)?;
            let g = |k: &str| i(step, k).map(|v| v as i32).ok_or_else(|| anyhow!("drag needs {k}"));
            win::post_drag(&d, (g("x")?, g("y")?), (g("to_x")?, g("to_y")?), i(step, "steps").unwrap_or(12) as u32)?;
            json!({"dragged": true})
        }
        "scroll" => {
            let (_m, d) = ws::open(id)?;
            win::post_scroll(&d, i(step, "x").unwrap_or(0) as i32, i(step, "y").unwrap_or(0) as i32, i(step, "clicks").unwrap_or(-3) as i32)?;
            json!({"scrolled": true})
        }
        "key" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            let key = s(step, "key").ok_or_else(|| anyhow!("key needs \"key\""))?;
            let code = win::vk(key).ok_or_else(|| anyhow!("unknown key {key:?}"))?;
            let mods = modifiers(step)?;
            let tgt = keyboard_target(&_m, &w, ctx)? as isize;
            let rep = i(step, "repeat").unwrap_or(1) as u32;
            let t = win::on_desktop(&_m.desktop, move || win::post_key(tgt as _, code, &mods, rep).map(|h| h as isize))?? as i64;
            let t = win::hwnd(t);
            ctx.last_window = Some(w.window_id);
            json!({"key": key, "to_class": win::class(t), "window": w.title})
        }
        "keys" => {
            // A run of plain keys, such as a Revit shortcut "VG" or "ZF".
            let (_m, _d, w) = target(id, step, ctx)?;
            let tgt = keyboard_target(&_m, &w, ctx)?;
            let seq = s(step, "keys").ok_or_else(|| anyhow!("keys needs \"keys\""))?;
            for c in seq.chars() {
                let code = win::vk(&c.to_string()).ok_or_else(|| anyhow!("cannot press {c:?} as a key; use type"))?;
                win::post_key(tgt, code, &[], 1)?;
                std::thread::sleep(Duration::from_millis(30));
            }
            ctx.last_window = Some(w.window_id);
            json!({"keys": seq, "window": w.title})
        }
        "type" | "type_text" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            let text = s(step, "text").ok_or_else(|| anyhow!("type needs \"text\""))?;
            let t = win::focus_of(keyboard_target(&_m, &w, ctx)?);
            win::post_chars(t, text);
            ctx.last_window = Some(w.window_id);
            json!({"typed_chars": text.chars().count(), "to_class": win::class(t)})
        }
        "set_text" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            let text = s(step, "text").ok_or_else(|| anyhow!("set_text needs \"text\""))?;
            let t = win::focus_of(keyboard_target(&_m, &w, ctx)?);
            if !win::set_text(t, text) {
                bail!("the focused control ({}) did not take WM_SETTEXT; use ui_set_value or type", win::class(t));
            }
            json!({"set_text": true, "now": win::get_text(t)})
        }
        "wait" => {
            let ms = i(step, "ms").unwrap_or(500).clamp(0, 60_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            json!({"waited_ms": ms})
        }
        "wait_window" => {
            let w = ws::wait_window(id, &window_match(step), i(step, "timeout_ms").unwrap_or(10_000) as u64)?;
            ctx.last_window = Some(w.window_id);
            json!({"window": w})
        }
        "wait_window_gone" => {
            let wm = window_match(step);
            let t0 = Instant::now();
            let timeout = i(step, "timeout_ms").unwrap_or(10_000) as u64;
            loop {
                let (m, d) = ws::open(id)?;
                if ws::find_windows(&m, &d, &wm).is_empty() {
                    break;
                }
                if t0.elapsed() > Duration::from_millis(timeout) {
                    bail!("window still there after {timeout} ms");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            json!({"gone": true})
        }
        "focus_window" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            win::activate(win::hwnd(w.window_id));
            ctx.last_window = Some(w.window_id);
            json!({"focused": w.title})
        }
        "move_window" | "resize_window" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            let ok = win::move_window(
                win::hwnd(w.window_id),
                i(step, "x").unwrap_or(w.x as i64) as i32,
                i(step, "y").unwrap_or(w.y as i64) as i32,
                i(step, "width").unwrap_or(w.width as i64) as i32,
                i(step, "height").unwrap_or(w.height as i64) as i32,
            );
            json!({"moved": ok})
        }
        "maximize_window" => {
            let (m, _d, w) = target(id, step, ctx)?;
            let ok = win::move_window(win::hwnd(w.window_id), 0, 0, m.width, m.height);
            json!({"maximized": ok})
        }
        "close_window" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            json!({"close_requested": win::close_window(win::hwnd(w.window_id)), "window": w.title})
        }
        "launch" => {
            let cmd = s(step, "command").ok_or_else(|| anyhow!("launch needs \"command\""))?;
            let args: Vec<String> = step.get("args").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let app = ws::launch(id, cmd, &args, s(step, "cwd"), s(step, "name").map(String::from), b(step, "software_render").unwrap_or(false), perms)?;
            json!({"app": app})
        }
        "ui_invoke" | "ui_set_value" | "ui_read" | "ui_focus" | "ui_find" => {
            let _t_ui = Instant::now();
            let (m, _d, w) = target(id, step, ctx)?;
            let depth = i(step, "max_depth").unwrap_or(30) as usize;
            ctx.last_window = Some(w.window_id);
            match action.as_str() {
                "ui_invoke" => uia::invoke(&m.desktop, w.window_id, selector(step), depth)?,
                "ui_set_value" => uia::set_value(&m.desktop, w.window_id, selector(step), s(step, "value").unwrap_or("").to_string(), depth)?,
                "ui_read" => uia::read(&m.desktop, w.window_id, selector(step), depth)?,
                "ui_focus" => uia::focus(&m.desktop, w.window_id, selector(step), depth)?,
                _ => uia::find(&m.desktop, w.window_id, selector(step), depth, i(step, "max_nodes").unwrap_or(4000) as usize)?,
            }
        }
        "ui_wait" => {
            let timeout = i(step, "timeout_ms").unwrap_or(10_000) as u64;
            let t0 = Instant::now();
            loop {
                let (m, _d, w) = target(id, step, ctx)?;
                let r = uia::find(&m.desktop, w.window_id, selector(step), i(step, "max_depth").unwrap_or(30) as usize, 4000)?;
                if r["matches"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                    break r;
                }
                if t0.elapsed() > Duration::from_millis(timeout) {
                    bail!("element did not appear within {timeout} ms");
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        "screenshot" => {
            let wm = window_match(step);
            let shot = ws::screenshot(id, if wm.is_empty() { None } else { Some(&wm) }, i(step, "max_width").map(|v| v as u32), None)?;
            let d = json!({"path": shot.path, "width": shot.width, "height": shot.height, "scale": shot.scale, "notes": shot.notes});
            ctx.shots.push(shot);
            d
        }
        other => bail!("unknown action {other:?}"),
    };
    Ok(out)
}

/// Run a step in the workspace's own daemon (inside the hidden desktop).
fn via_daemon(id: &str, step: &Value) -> Result<Value> {
    let (m, _d) = ws::open(id)?;
    crate::daemon::ensure(&m)?;
    let r = crate::daemon::call(id, &json!({"step": step}), Duration::from_secs(2))?;
    if r["ok"] == true {
        Ok(r["detail"].clone())
    } else {
        Err(anyhow!("{}", r["error"].as_str().unwrap_or("daemon error")))
    }
}

/// Run a step and log it as given (typed text included; the log is a local file) to the
/// workspace event log, so a run that worked can be saved as a recipe.
pub fn run_logged(id: &str, step: &Value, ctx: &mut Ctx, perms: &Permissions) -> Result<Value> {
    let t0 = Instant::now();
    let action = s(step, "action").unwrap_or("").to_ascii_lowercase();
    let r = if crate::daemon::routed(&action) && std::env::var("AGENT_WORKSPACE_NO_DAEMON").is_err() {
        via_daemon(id, step)
    } else {
        run(id, step, ctx, perms)
    };
    let ms = t0.elapsed().as_millis() as u64;
    let ok = r.is_ok();
    let logged = if step.get("action").and_then(|a| a.as_str()) == Some("screenshot") { false } else { true };
    if logged {
        ws::event(id, "step", json!({"ok": ok, "ms": ms, "step": step, "error": r.as_ref().err().map(|e| e.to_string())}));
    }
    r
}

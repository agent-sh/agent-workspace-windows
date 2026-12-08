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
    /// Browser page (DevTools target id) used last, for browser steps without a target.
    pub browser_target: Option<String>,
    /// Keep typed, pasted and set text in the event log (batches and recipes with recordable=true).
    pub recordable: bool,
}

/// Step fields that carry text the user may not want stored: left out of the event log unless
/// the batch is recordable, and turned into {{text_N}} parameters by recipe_save.
pub fn private_field(action: &str) -> Option<&'static str> {
    match action {
        "type" | "type_text" | "set_text" | "paste" | "paste_text" | "set_clipboard" | "browser_type" | "terminal_input" => Some("text"),
        "keys" => Some("keys"),
        "ui_set_value" => Some("value"),
        _ => None,
    }
}

/// Origin of the step's window (for window-relative coordinates), waiting up to timeout_ms
/// for it; (0, 0) when the step names no window.
fn window_origin(id: &str, step: &Value, ctx: &mut Ctx) -> Result<(i32, i32)> {
    let wm = window_match(step);
    if wm.is_empty() {
        return Ok((0, 0));
    }
    let w = ws::wait_window(id, &wm, i(step, "timeout_ms").unwrap_or(0).max(0) as u64)?;
    ctx.last_window = Some(w.window_id);
    Ok((w.x, w.y))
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
            let (ox, oy) = window_origin(id, step, ctx)?;
            x += ox;
            y += oy;
            ws::set_pointer(id, x, y);
            if action == "move" {
                // The agent's pointer can rest anywhere; a window under it gets WM_MOUSEMOVE.
                let hit = win::post_move(&d, x, y).is_ok();
                json!({"moved": [x, y], "over_window": hit})
            } else {
                // "left"/"middle"/"right", or X11 numbers 1/2/3 as on Linux
                let button = match (action.as_str(), s(step, "button"), i(step, "button")) {
                    ("right_click", _, _) | (_, Some("right"), _) | (_, _, Some(3)) => win::Button::Right,
                    (_, Some("middle"), _) | (_, _, Some(2)) => win::Button::Middle,
                    _ => win::Button::Left,
                };
                let count = if action == "double_click" || b(step, "double").unwrap_or(false) { 2 } else { i(step, "count").unwrap_or(1).clamp(1, 3) as u32 };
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
            let g = |k: &str, alt: &str| i(step, k).or_else(|| i(step, alt)).map(|v| v as i32).ok_or_else(|| anyhow!("drag needs {k}"));
            let (ox, oy) = window_origin(id, step, ctx)?;
            let (from, to) = ((g("x", "from_x")? + ox, g("y", "from_y")? + oy), (g("to_x", "to_x")? + ox, g("to_y", "to_y")? + oy));
            win::post_drag(&d, from, to, i(step, "steps").unwrap_or(12) as u32)?;
            ws::set_pointer(id, to.0, to.1);
            json!({"dragged": [from, to]})
        }
        "scroll" => {
            let (_m, d) = ws::open(id)?;
            let (ox, oy) = window_origin(id, step, ctx)?;
            let (x, y) = (i(step, "x").unwrap_or(0) as i32 + ox, i(step, "y").unwrap_or(0) as i32 + oy);
            // clicks (negative = down), or direction up/down/left/right with amount (as on Linux)
            let amount = i(step, "amount").unwrap_or(3).clamp(1, 50) as i32;
            let (clicks, horizontal) = match s(step, "direction") {
                Some("up") => (amount, false),
                Some("down") => (-amount, false),
                Some("left") => (-amount, true),
                Some("right") => (amount, true),
                Some(other) => bail!("direction must be up, down, left or right, not {other:?}"),
                None => (i(step, "clicks").unwrap_or(-3) as i32, false),
            };
            win::post_scroll(&d, x, y, clicks, horizontal)?;
            ws::set_pointer(id, x, y);
            json!({"scrolled": clicks, "horizontal": horizontal, "at": [x, y]})
        }
        "run_in_terminal" | "terminal_run" => crate::term::run(id, step)?,
        "terminal_read" => crate::term::read(id, step)?,
        "terminal_input" => crate::term::input(id, step)?,
        "key" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            let raw = s(step, "key").ok_or_else(|| anyhow!("key needs \"key\""))?;
            // A chord such as "ctrl+shift+s" (as on Linux) or a key with separate modifiers.
            let (key, mut mods) = match raw.rsplit_once('+') {
                Some((m, k)) if !k.is_empty() && raw.len() > 1 => (k, m.split('+').map(|x| win::vk(x).ok_or_else(|| anyhow!("unknown modifier {x:?}"))).collect::<Result<Vec<u16>>>()?),
                _ => (raw, vec![]),
            };
            let code = win::vk(key).ok_or_else(|| anyhow!("unknown key {key:?}"))?;
            mods.extend(modifiers(step)?);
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
            json!({"moved": ok, "window": win::info(win::hwnd(w.window_id), 0)})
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
            let app = ws::launch(id, cmd, &args, s(step, "cwd"), s(step, "name").map(String::from), b(step, "software_render").unwrap_or(false), perms, &env_of(step))?;
            json!({"app": app})
        }
        "run_app" => {
            let cmd = s(step, "command").ok_or_else(|| anyhow!("run_app needs \"command\""))?;
            let args: Vec<String> = step.get("args").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            ws::run_app(
                id,
                cmd,
                &args,
                s(step, "cwd"),
                &env_of(step),
                s(step, "name").map(String::from),
                i(step, "timeout_ms").unwrap_or(30_000).clamp(0, 3_600_000) as u64,
                i(step, "tail_bytes").unwrap_or(ws::TAIL_DEFAULT as i64).clamp(256, 1 << 20) as u64,
                b(step, "kill_on_timeout").unwrap_or(false),
                perms,
            )?
        }
        "raise_window" | "minimize_window" | "show_window" => {
            let (m, d) = ws::open(id)?;
            let mut wm = window_match(step);
            if wm.is_empty() {
                wm.window_id = ctx.last_window;
            }
            let include_hidden = action == "show_window";
            let t0 = Instant::now();
            let timeout = i(step, "timeout_ms").unwrap_or(0).max(0) as u64;
            let w = loop {
                if let Some(w) = ws::find_windows_ext(&m, &d, &wm, include_hidden).into_iter().next() {
                    break w;
                }
                if t0.elapsed() >= Duration::from_millis(timeout) {
                    bail!("no window in the workspace matches {}", serde_json::to_string(&wm).unwrap_or_default());
                }
                std::thread::sleep(Duration::from_millis(200));
            };
            let h = win::hwnd(w.window_id);
            let ok = match action.as_str() {
                "raise_window" => win::raise(h),
                "minimize_window" => win::minimize(h),
                _ => win::restore(h),
            };
            std::thread::sleep(Duration::from_millis(80));
            ctx.last_window = Some(w.window_id);
            json!({"ok": ok, "window": win::info(h, 0)})
        }
        "active_window" => active_window(id)?,
        "set_clipboard" => {
            let text = s(step, "text").ok_or_else(|| anyhow!("set_clipboard needs \"text\""))?;
            ws::set_clipboard(id, text)?
        }
        "paste" | "paste_text" => paste(id, step, ctx)?,
        "browser_open" => crate::browser::open(id, step, perms, &mut ctx.browser_target)?,
        "browser_targets" => crate::browser::targets_report(id, step)?,
        "browser_snapshot" => crate::browser::snapshot(id, step, &mut ctx.browser_target)?,
        "browser_navigate" => crate::browser::navigate(id, step, &mut ctx.browser_target)?,
        "browser_click" => crate::browser::click(id, step, &mut ctx.browser_target)?,
        "browser_type" => crate::browser::type_text(id, step, &mut ctx.browser_target)?,
        "browser_search_results" => crate::browser::search_results(id, step, &mut ctx.browser_target)?,
        "browser_screenshot" => {
            let (d, shot) = crate::browser::screenshot(id, step, &mut ctx.browser_target)?;
            ctx.shots.push(shot);
            d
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

/// Environment overrides from a step: [{"name","value"}] or {"NAME": "value"}.
fn env_of(step: &Value) -> Vec<(String, String)> {
    match step.get("env") {
        Some(Value::Array(a)) => a.iter().filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("value")?.as_str()?.to_string()))).collect(),
        Some(Value::Object(o)) => o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect(),
        _ => vec![],
    }
}

/// The window that has activation inside the workspace (each thread keeps its own on a
/// desktop nobody looks at), its focused control, and the top of the stack.
pub fn active_window(id: &str) -> Result<Value> {
    let (_m, d) = ws::open(id)?;
    let wins = win::list_windows(&d, false);
    let top = wins.first().cloned();
    let mut active = None;
    for w in &wins {
        if let Some((a, f)) = win::thread_active(win::hwnd(w.window_id)) {
            if let Some(aw) = wins.iter().find(|x| x.window_id == a as isize as i64) {
                active = Some((aw.clone(), f));
                break;
            }
        }
    }
    Ok(match active {
        Some((w, f)) => json!({"active_window": w, "focus": if f.is_null() { Value::Null } else { json!({"control_id": f as isize as i64, "class": win::class(f)}) }, "top_window": top}),
        None => {
            let f = top.as_ref().map(|t| win::focus_of(win::hwnd(t.window_id)));
            let focus = match (f, &top) {
                (Some(f), Some(t)) if f as isize as i64 != t.window_id => json!({"control_id": f as isize as i64, "class": win::class(f)}),
                _ => Value::Null,
            };
            json!({"active_window": top, "focus": focus, "top_window": top, "note": "no window holds activation on this desktop; keys go to the top window"})
        }
    })
}

/// Insert text at the focus of a workspace window without the shared clipboard: a workspace
/// browser page gets DevTools Input.insertText, Edit/RichEdit controls EM_REPLACESEL, anything
/// else Unicode WM_CHAR. With no text, the workspace's private clipboard is pasted.
fn paste(id: &str, step: &Value, ctx: &mut Ctx) -> Result<Value> {
    let given = s(step, "text");
    let text = match given {
        Some(t) => t.to_string(),
        None => ws::get_clipboard(id)?,
    };
    if text.len() > ws::CLIPBOARD_MAX {
        bail!("paste text is capped at 64 KiB");
    }
    if text.is_empty() {
        bail!("nothing to paste: give text or set the workspace clipboard first");
    }
    if given.is_some() {
        std::fs::write(ws::clipboard_path(id), &text)?;
    }
    let (m, _d, w) = target(id, step, ctx)?;
    ctx.last_window = Some(w.window_id);
    let wanted = s(step, "method").unwrap_or("auto");
    let is_browser = w.class.starts_with("Chrome_WidgetWin") && crate::browser::list(&m).iter().any(|b| b.pid == w.pid || win::process_image(w.pid).eq_ignore_ascii_case(&win::process_image(b.pid)));
    if wanted == "browser" || (wanted == "auto" && is_browser) {
        let r = crate::browser::insert_text(id, &text)?;
        return Ok(json!({"pasted_chars": text.chars().count(), "method": "browser_insert_text", "detail": r, "window": w.title}));
    }
    let t = win::focus_of(keyboard_target(&m, &w, ctx)?);
    let cls = win::class(t).to_ascii_lowercase();
    // Edit, RichEdit and their superclasses (WinForms TextBox is WindowsForms10.EDIT.*).
    let edit_like = cls == "edit" || cls.starts_with("richedit") || cls.contains(".edit.") || cls.contains(".richedit");
    let method = if (wanted == "auto" || wanted == "replace_sel") && edit_like {
        win::replace_sel(t, &text);
        "em_replacesel"
    } else if wanted == "auto" || wanted == "chars" {
        win::post_chars(t, &text);
        "wm_char"
    } else {
        bail!("method must be auto, browser, replace_sel or chars");
    };
    Ok(json!({"pasted_chars": text.chars().count(), "method": method, "to_class": win::class(t), "window": w.title}))
}

/// Run a step in the workspace's own daemon (inside the hidden desktop).
pub fn via_daemon(id: &str, step: &Value) -> Result<Value> {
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
    // The daemon runs with no allowlist of its own: check terminal programs here.
    if matches!(action.as_str(), "run_in_terminal" | "terminal_run") {
        let exe = step.get("command").and_then(|c| c.as_array()).and_then(|a| a.first()).and_then(|x| x.as_str()).or_else(|| s(step, "terminal_program")).unwrap_or("cmd.exe");
        perms.check_app(exe)?;
    }
    let r = if crate::daemon::routed(&action) && std::env::var("AGENT_WORKSPACE_NO_DAEMON").is_err() {
        via_daemon(id, step)
    } else {
        run(id, step, ctx, perms)
    };
    let ms = t0.elapsed().as_millis() as u64;
    let ok = r.is_ok();
    let logged = !matches!(action.as_str(), "screenshot" | "browser_screenshot" | "browser_snapshot" | "browser_targets" | "browser_search_results" | "active_window" | "terminal_read");
    if logged {
        // Typed, pasted and set text stays out of the log unless the batch is recordable;
        // the step keeps only its size, and recipe_save turns it into a {{text_N}} parameter.
        let mut shown = step.clone();
        if !ctx.recordable {
            if let Some(f) = private_field(&action) {
                if let Some(t) = step.get(f).and_then(|t| t.as_str()) {
                    shown[f] = json!({"redacted": true, "chars": t.chars().count()});
                }
            }
        }
        ws::event(id, "step", json!({"ok": ok, "ms": ms, "step": shown, "recordable": ctx.recordable, "error": r.as_ref().err().map(|e| e.to_string())}));
    }
    r
}

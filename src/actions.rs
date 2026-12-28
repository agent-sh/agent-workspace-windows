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
use windows_sys::Win32::Foundation::HWND;

#[derive(Default)]
pub struct Ctx {
    pub last_window: Option<i64>,
    /// Last control clicked, used as the keyboard target when nothing inside the window has focus.
    pub last_control: Option<i64>,
    /// last_window is what this batch knows, also when it is None. A fresh context knows nothing
    /// and leaves the daemon its own memory.
    pub window_known: bool,
    /// Programs started in the workspace up to the step before (see forget_after_launch).
    pub launches: Option<usize>,
    /// Program started last in this batch, until a step names a window: what wait_ready waits for.
    pub launched: Option<u32>,
    pub shots: Vec<Shot>,
    /// The last step was a look: its picture already shows how things stand.
    pub looked: bool,
    /// Browser page (DevTools target id) used last, for browser steps without a target.
    pub browser_target: Option<String>,
    /// Keep typed, pasted and set text in the event log (batches and recipes with recordable=true).
    pub recordable: bool,
    /// Windows that steps of this batch named by session ids, so a step after the window
    /// closed (wait_window_gone) is still logged with a lasting target.
    pub named_windows: Vec<win::WinInfo>,
}

/// A window class without the parts that change from run to run: WinForms classes carry an
/// app-domain hash (WindowsForms10.Window.8.app.0.2157fa0_r13_ad1), WPF classes a GUID
/// (HwndWrapper[App.exe;;guid]), MFC/ATL classes addresses (Afx:00400000:8:...).
pub fn stable_class(class: &str) -> String {
    if let Some(rest) = class.strip_prefix("WindowsForms10.") {
        return format!("WindowsForms10.{}", rest.split('.').next().unwrap_or(""));
    }
    if class.starts_with("HwndWrapper[") {
        return class.split(';').next().unwrap_or(class).to_string();
    }
    for p in ["Afx:", "ATL:"] {
        if class.starts_with(p) {
            return p.to_string();
        }
    }
    class.to_string()
}

/// A window title without volatile marks: unsaved stars and dots, "(Not Responding)", "Modified".
pub fn stable_title(title: &str) -> String {
    let mut t = title.trim().to_string();
    loop {
        let before = t.clone();
        for p in ["*", "\u{25cf}", "\u{2022}"] {
            if let Some(r) = t.strip_prefix(p) {
                t = r.trim_start().to_string();
            }
        }
        for s in ["*", "\u{25cf}", "\u{2022}", "(Not Responding)", "[Modified]", "- Modified", "(Modified)"] {
            if let Some(r) = t.strip_suffix(s) {
                t = r.trim_end().to_string();
            }
        }
        if t == before {
            return t;
        }
    }
}

/// The lasting target for a window: its stable class, plus title_contains (the stable title)
/// when other windows of the workspace share that class and class + title is unique.
pub fn lasting_target(w: &win::WinInfo, others: &[win::WinInfo]) -> Vec<(&'static str, String)> {
    let class = stable_class(&w.class);
    let lc = class.to_lowercase();
    let same_class = |x: &win::WinInfo| !lc.is_empty() && x.class.to_lowercase().contains(&lc);
    let mut all: Vec<&win::WinInfo> = others.iter().filter(|x| x.window_id != w.window_id).collect();
    all.push(w);
    let mut out = vec![];
    if !class.is_empty() {
        out.push(("class_contains", class.clone()));
    }
    if class.is_empty() || all.iter().filter(|x| same_class(x)).count() > 1 {
        let title = stable_title(&w.title);
        let lt = title.to_lowercase();
        let unique = !title.is_empty() && all.iter().filter(|x| (class.is_empty() || same_class(x)) && x.title.to_lowercase().contains(&lt)).count() == 1;
        if unique {
            out.push(("title_contains", title));
        }
    }
    out
}

/// The window a step names only by session ids (window_id, pid, generated app id), found
/// before the step runs (close_window removes it), with the other windows of the workspace.
fn session_named_window(id: &str, step: &Value, ctx: &mut Ctx) -> Option<(win::WinInfo, Vec<win::WinInfo>)> {
    if !crate::recipes::session_only_target(step) {
        return None;
    }
    let wm = window_match(step).ok()?;
    let (m, d) = ws::open(id).ok()?;
    let visible = win::list_windows(&d, false);
    if let Some(w) = ws::meant(&wm, ws::find_windows_ext(&m, &d, &wm, true).ok()?) {
        ctx.named_windows.retain(|x| x.window_id != w.window_id);
        ctx.named_windows.push(w.clone());
        return Some((w, visible));
    }
    ws::fitting(&m, &wm, ctx.named_windows.clone()).ok()?.pop().map(|w| (w, visible))
}

fn add_lasting_target(step: &mut Value, fields: &[(&'static str, String)]) {
    for (k, v) in fields {
        match step.get_mut("window").and_then(|w| w.as_object_mut()) {
            Some(o) => {
                if o.get(*k).map(|x| x.is_null()).unwrap_or(true) {
                    o.insert(k.to_string(), json!(v));
                }
            }
            None => {
                if step.get(*k).map(|x| x.is_null()).unwrap_or(true) {
                    step[*k] = json!(v);
                }
            }
        }
    }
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

/// The window a pointer step names (its coordinates count from there), waiting up to timeout_ms for it.
fn named_window(id: &str, step: &Value, ctx: &mut Ctx) -> Result<Option<win::WinInfo>> {
    let wm = window_match(step)?;
    if wm.is_empty() {
        return Ok(None);
    }
    let w = ws::wait_window(id, &wm, timeout_ms(step, 0))?;
    ctx.last_window = Some(w.window_id);
    Ok(Some(w))
}

/// Make sure that a pointer step at x, y reaches the window it names, and a program that takes it
/// now. Another program's window may lie over the place, and would get the click.
fn reach(id: &str, d: &win::Desktop, named: Option<&win::WinInfo>, x: i32, y: i32) -> Result<()> {
    let Some(w) = named else {
        let Some(top) = win::top_window_at(d, x, y) else { return Ok(()) };
        if ready(id, top)? && win::top_window_at(d, x, y) != Some(top) {
            bail!("another window came over {x}, {y} while the step waited for {:?}, so nothing was sent; take a screenshot", win::title(top));
        }
        return Ok(());
    };
    let own = win::hwnd(w.window_id);
    // Its menus and drop-down lists are windows of their own, and may reach beyond it.
    let takes = || win::top_window_at(d, x, y).filter(|top| *top == own || (!win::has_caption(*top) && win::belongs_to(*top, own)));
    if takes().is_none() {
        let r = win::rect(own);
        if x < r.left || y < r.top || x >= r.right || y >= r.bottom {
            bail!("{}, {} is outside {:?}, which is {} x {}; with a window named, coordinates count from its top left corner", x - w.x, y - w.y, w.title, w.width, w.height);
        }
        ready(id, own)?;
        win::raise(own);
    }
    // What lies there may change while the step waits.
    let mut top = takes();
    if let Some(h) = top {
        if ready(id, h)? {
            top = takes().filter(|now| *now == h);
        }
    }
    if top.is_none() {
        let over = win::top_window_at(d, x, y).map(win::title).unwrap_or_default();
        bail!("{over:?} covers {:?} at {}, {}, so nothing was sent; answer, move or close it first", w.title, x - w.x, y - w.y);
    }
    Ok(())
}

/// How long a step waits for a program that does not answer.
const BUSY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// How long it waits for a window that is switched off with no dialog to answer. Programs do that
/// while they are at work, and for a moment before a dialog shows (Revit takes up to 0.4 s).
const FREE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// A step that waits must not go on when its window has closed, or when the user has paused the
/// agent or stopped the workspace meanwhile.
fn still_wanted(id: &str, h: HWND, title: &str) -> Result<()> {
    if !win::is_window(h) {
        bail!("{title:?} closed while the step waited for it, so nothing was done; take a screenshot");
    }
    crate::recipes::halted(id).map_or(Ok(()), |why| Err(anyhow!("nothing was done: {why}")))
}

/// Wait until the window's program takes input. What is sent to one that hangs is lost, or comes
/// late and in the wrong place. True when that took a while. A step that only looks goes on while the
/// user has paused the agent.
fn awake(id: &str, h: HWND, looks: bool) -> Result<bool> {
    let (title, t0) = (win::title(win::root_of(h)), Instant::now());
    while !win::wait_answer(h, Duration::ZERO) {
        if !looks || !win::is_window(h) {
            still_wanted(id, h, &title)?;
        }
        if t0.elapsed() >= BUSY {
            bail!("{title:?} does not answer, so nothing was sent. If it is working, use wait_ready with a long timeout_ms and try again; if it hangs, workspace_kill_app ends it");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(t0.elapsed() > Duration::from_millis(100))
}

/// Wait until the window that a step means takes input, and refuse one that a dialog holds:
/// messages reach that too, and would do what no user can. The only wait for a switched-off window,
/// done once for a step. True when it took a while: things may have changed, so choose again.
fn ready(id: &str, h: HWND) -> Result<bool> {
    let top = win::root_of(h);
    let title = win::title(top);
    let (mut waited, t0) = (awake(id, h, false)?, Instant::now());
    while !win::enabled(top) && win::dialog_of(top).is_none() && t0.elapsed() < FREE {
        still_wanted(id, top, &title)?;
        waited = true;
        std::thread::sleep(Duration::from_millis(50));
    }
    if waited {
        still_wanted(id, top, &title)?;
    }
    win::held(top).map_or(Ok(waited), |why| Err(anyhow!(why)))
}

/// Give a control that was clicked the keyboard, or say that it did not take it: the next keys
/// would go to the field that had it before. Never an error, as the click has been sent.
fn give_focus(desktop: &str, control: isize) -> Result<Option<&'static str>> {
    let h = control as HWND;
    if !win::wait_answer(h, BUSY) && win::is_window(h) {
        return Ok(Some("the click was sent, and the program is busy since: use wait_ready before you type, and do not click again"));
    }
    win::on_desktop(desktop, move || win::focus_control(control as _))?;
    let now = win::focus_of(h);
    // Closed by the click, or behind the dialog that the click opened.
    if !win::is_window(h) || !win::enabled(win::root_of(h)) || now == h || win::children(h).contains(&now) {
        return Ok(None);
    }
    Ok(Some("the click was sent, but the keyboard is with another control of the window: take a screenshot before you type"))
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}
fn i(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(whole)
}
fn whole(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}
/// A negative time is none. As an unsigned number it would be a wait without end.
fn timeout_ms(step: &Value, default: i64) -> u64 {
    i(step, "timeout_ms").unwrap_or(default).max(0) as u64
}
/// A program's queue holds 10,000 messages, and a key press is two: Windows drops the rest.
fn repeat_of(step: &Value) -> Result<u32> {
    match step.get("repeat").filter(|r| !r.is_null()) {
        Some(r) => whole(r).and_then(|n| u32::try_from(n).ok()).filter(|n| (1..=4000).contains(n)).ok_or_else(|| anyhow!("repeat must be a whole number from 1 to 4000, not {r}")),
        None => Ok(1),
    }
}
fn b(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(|x| x.as_bool())
}

/// The fields an action reads, besides those of every step. None for an action that run() does not
/// know. A browser step that names its browser by app_id is logged with a class_contains too.
fn fields_of(action: &str) -> Option<Vec<&'static str>> {
    const WINDOW: &[&str] = &["window", "window_id", "title_contains", "class_contains", "pid", "app", "app_id"];
    const CONTROL: &[&str] = &["name", "name_contains", "automation_id", "control_type", "class_name", "index", "max_depth"];
    const PAGE: &[&str] = &["app_id", "user_data_dir", "target_id", "title_contains", "url_contains", "class_contains", "timeout_ms"];
    const SNAPSHOT: &[&str] = &["snapshot", "max_text_chars"];
    let groups: &[&[&str]] = match action {
        "click" | "double_click" | "right_click" | "move" => &[&["x", "y", "button", "double", "count", "timeout_ms"], WINDOW],
        "drag" => &[&["x", "y", "to_x", "to_y", "from_x", "from_y", "x1", "y1", "x2", "y2", "steps", "timeout_ms"], WINDOW],
        "scroll" => &[&["x", "y", "clicks", "direction", "amount", "timeout_ms"], WINDOW],
        "run_in_terminal" | "terminal_run" => &[&["terminal_id", "command", "terminal_program", "cwd", "env", "cols", "rows", "title", "wait_ms"]],
        "terminal_read" => &[&["terminal_id", "wait_ms", "preserve_trailing_spaces", "attributes"]],
        "terminal_input" => &[&["terminal_id", "text", "keys", "delay_ms"]],
        "key" => &[&["key", "modifiers", "repeat", "method"], WINDOW],
        "keys" => &[&["keys", "modifiers", "repeat", "method"], WINDOW],
        "type" | "type_text" | "set_text" => &[&["text"], WINDOW],
        "wait" => &[&["ms"]],
        "wait_ready" => &[&["quiet_ms", "timeout_ms"], WINDOW],
        "command" => &[&["name", "id"], WINDOW],
        "wait_window" | "wait_window_gone" | "raise_window" | "minimize_window" | "show_window" => &[&["timeout_ms"], WINDOW],
        "focus_window" | "maximize_window" | "close_window" => &[WINDOW],
        "move_window" | "resize_window" => &[&["x", "y", "width", "height"], WINDOW],
        "launch" => &[&["command", "args", "cwd", "name", "software_render", "env"]],
        "run_app" => &[&["command", "args", "cwd", "env", "name", "timeout_ms", "tail_bytes", "kill_on_timeout"]],
        "active_window" => &[],
        "set_clipboard" => &[&["text"]],
        "paste" | "paste_text" => &[&["text", "method"], WINDOW],
        "browser_open" => &[&["url", "browser", "browser_path", "user_data_dir", "name", "wait_window", "window_timeout_ms", "timeout_ms"]],
        "browser_targets" => &[&["app_id", "user_data_dir", "timeout_ms"]],
        "browser_snapshot" => &[&["max_text_chars"], PAGE],
        "browser_navigate" => &[&["url", "wait_ms"], SNAPSHOT, PAGE],
        "browser_click" => &[&["selector", "text", "viewport_x", "viewport_y", "wait_ms"], SNAPSHOT, PAGE],
        "browser_type" => &[&["selector", "viewport_x", "viewport_y", "text", "clear", "submit", "wait_ms"], SNAPSHOT, PAGE],
        "browser_search_results" => &[&["max_results", "min_vram_gb"], PAGE],
        "browser_screenshot" => &[&["full_page", "max_width", "output_path"], PAGE],
        "ui_invoke" | "ui_read" | "ui_focus" => &[CONTROL, WINDOW],
        "ui_set_value" => &[&["value"], CONTROL, WINDOW],
        "ui_find" => &[CONTROL, &["max_nodes"], WINDOW],
        "ui_wait" => &[CONTROL, &["timeout_ms"], WINDOW],
        "look" => &[&["x", "y", "width", "height", "max_width", "output_path"], WINDOW],
        "screenshot" => &[&["max_width"], WINDOW],
        _ => return None,
    };
    Some(groups.concat())
}

const ACTIONS: &str = "click, double_click, right_click, move, drag, scroll, key, keys, type, set_text, paste, set_clipboard, command, wait, wait_ready, wait_window, wait_window_gone, focus_window, raise_window, minimize_window, show_window, move_window, resize_window, maximize_window, close_window, active_window, launch, run_app, run_in_terminal, terminal_input, terminal_read, ui_invoke, ui_set_value, ui_read, ui_focus, ui_find, ui_wait, look, screenshot, browser_open, browser_targets, browser_snapshot, browser_navigate, browser_click, browser_type, browser_search_results, browser_screenshot";

/// Refuse an action that there is not, before the steps ahead of it have run, and a field that the action does not read. Passed over without a word, it changes what the
/// step does: {"action": "close_window", "title": "Options"} would close the window on top.
pub fn check_fields(step: &Value) -> Result<()> {
    let given = step.as_object().ok_or_else(|| anyhow!("a step is an object such as {{\"action\": \"key\", \"key\": \"enter\"}}, not {step}"))?;
    let action = s(step, "action").map(str::to_ascii_lowercase).ok_or_else(|| anyhow!("the step needs an \"action\": {ACTIONS}"))?;
    let own = fields_of(&action).ok_or_else(|| anyhow!("there is no action {action:?}; there are {ACTIONS}"))?;
    let known = |k: &str| matches!(k, "action" | "optional" | "unless_window") || own.contains(&k);
    if let Some((k, _)) = given.iter().find(|(k, v)| !v.is_null() && !known(k)) {
        bail!("{action} has no field {k:?}; it takes {}", if own.is_empty() { "none".to_string() } else { own.join(", ") });
    }
    // Only the names: a value may still be a recipe's placeholder.
    if let Some(w) = given.get("window").filter(|w| !w.is_null()) {
        ws::plain_window(&mut w.clone())?;
    }
    Ok(())
}

/// Refuse values that no run could take, once a recipe's placeholders are filled in.
pub fn check_values(step: &Value) -> Result<()> {
    let action = s(step, "action").unwrap_or("").to_ascii_lowercase();
    let own = fields_of(&action).unwrap_or_default();
    if own.contains(&"window") {
        window_match(step)?;
    }
    if action == "keys" && !s(step, "keys").is_some_and(is_chord) {
        plain_run(step)?;
    } else if own.contains(&"repeat") {
        repeat_of(step)?;
    }
    Ok(())
}

/// A run of single keys takes no repeat and no modifiers.
fn plain_run(step: &Value) -> Result<()> {
    if repeat_of(step)? != 1 || !modifiers(step)?.is_empty() {
        bail!("the letters in keys are pressed one after the other, once each: repeat and modifiers need \"key\", or a chord such as \"ctrl+z\"");
    }
    Ok(())
}

/// The window a step names, in "window" or in fields of its own. Numbers may come as text. A value
/// that cannot be read is an error: left out, the step would act on whatever window is on top.
pub fn window_match(step: &Value) -> Result<WindowMatch> {
    let mut nested = step.get("window").filter(|w| !w.is_null()).cloned().unwrap_or(json!({}));
    ws::plain_window(&mut nested)?;
    let given = |v: &Value, k: &str| v.get(k).filter(|x| !x.is_null()).cloned();
    let get = |k: &str| given(&nested, k).or_else(|| given(step, k));
    let text = |k: &str, v: Option<Value>| v.map(|v| v.as_str().map(String::from).ok_or_else(|| anyhow!("{k} must be text, not {v}"))).transpose();
    let number = |k: &str| get(k).map(|v| whole(&v).ok_or_else(|| anyhow!("{k} must be a whole number, not {v}"))).transpose();
    let app = [&nested, step].into_iter().find_map(|v| given(v, "app").or_else(|| given(v, "app_id")));
    Ok(WindowMatch {
        window_id: number("window_id")?,
        title_contains: text("title_contains", get("title_contains"))?,
        class_contains: text("class_contains", get("class_contains"))?,
        pid: number("pid")?.map(|p| u32::try_from(p).map_err(|_| anyhow!("{p} is no pid"))).transpose()?,
        app: text("app", app)?,
    })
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
        Some(Value::String(s)) => s.split(['+', ',']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    raw.iter().map(|m| win::vk(m).ok_or_else(|| anyhow!("unknown modifier {m:?}"))).collect()
}

/// Target window for keyboard and UIA steps: explicit match, else the last one used, else the top window.
fn target(id: &str, step: &Value, ctx: &Ctx) -> Result<(ws::Manifest, win::Desktop, win::WinInfo)> {
    let (m, d) = ws::open(id)?;
    let mut wm = window_match(step)?;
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

/// The window that keys and text are for, ready for them, and with the keyboard when the step names
/// it: keys follow the thread, not the name.
fn keyboard_window(id: &str, step: &Value, ctx: &Ctx, clipboard: bool) -> Result<(ws::Manifest, win::Desktop, win::WinInfo)> {
    let (mut m, mut d, mut w) = keyboard_choice(id, step, ctx, None)?;
    if ready(id, win::hwnd(w.window_id))? {
        (m, d, w) = keyboard_choice(id, step, ctx, Some(w.window_id))?;
        ready(id, win::hwnd(w.window_id))?;
    }
    // Text goes into and comes out of a page of a workspace browser without the keyboard.
    if !clipboard || browser_of(&m, &w).is_none() {
        give_keyboard(&m, &w, step)?;
    }
    Ok((m, d, w))
}

/// A window that fits what a step names, as `choose` sees it.
#[derive(Clone, Debug)]
struct Fit {
    window: i64,
    thread: u32,
    enabled: bool,
    /// A menu, a tooltip or a window outside the screen: meant only when nothing else fits.
    aside: bool,
    /// The dialog that it waits for, when it is switched off and there is one.
    dialog: Option<i64>,
}

/// Where the keyboard of a thread is: each thread has its own.
#[derive(Clone, Debug)]
struct Keyboard {
    thread: u32,
    /// The window that has it. When that is a box without a title bar, then its owners too, up to
    /// the first one with a title bar.
    windows: Vec<i64>,
    /// Whether the last of them has a title bar.
    captioned: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Choice {
    This(i64),
    /// Switched off while its program is at work.
    Wait(i64),
    /// Switched off for a dialog, which is the second one.
    Held(i64, i64),
    Several,
    Nothing,
}

/// Which of the windows that fit gets the keys and the text. `fits` is in the order on the screen,
/// top first. `waited_for` is the one that this step has just waited for.
///
/// - The one used last is meant when it is switched off: its program is at work on what was asked.
/// - Otherwise the thread comes first, that of the window on top: a new program or a message box
///   lies there. Within the thread it is the window that has the keyboard, else the one used last,
///   as a program's palettes always lie above its main window. Else it is the only one, or the one
///   on top when no window with a title bar has the keyboard.
/// - A dialog takes the place of the window that it holds when it fits too and has the keyboard. A
///   palette that stays switched on looks like a dialog, but the keyboard is not there.
fn choose(fits: &[Fit], keyboards: &[Keyboard], used_last: Option<i64>, waited_for: Option<i64>) -> Choice {
    let plain = fits.iter().any(|f| !f.aside);
    let candidates: Vec<&Fit> = fits.iter().filter(|f| !f.aside || !plain).collect();
    let named = |w: Option<i64>| candidates.iter().copied().find(|f| Some(f.window) == w);
    let (last, waited) = (named(used_last), named(waited_for));
    let keyboard_in = |thread: u32| keyboards.iter().find(|k| k.thread == thread);
    let meant = if let Some(busy) = last.filter(|f| !f.enabled) {
        busy
    } else {
        let Some(first) = waited.or(candidates.first().copied()) else { return Choice::Nothing };
        let here: Vec<&Fit> = candidates.iter().copied().filter(|f| f.thread == first.thread).collect();
        let keyboard = keyboard_in(first.thread);
        let has_it = keyboard.and_then(|k| k.windows.iter().find_map(|w| here.iter().copied().find(|f| f.window == *w)));
        match has_it.or(waited).or(last.filter(|f| f.thread == first.thread)) {
            Some(f) => f,
            None if here.len() == 1 || !keyboard.is_some_and(|k| k.captioned) => here[0],
            None => return Choice::Several,
        }
    };
    match meant.dialog {
        _ if meant.enabled => Choice::This(meant.window),
        None => Choice::Wait(meant.window),
        Some(dialog) => match fits.iter().find(|f| f.window == dialog) {
            Some(f) if keyboard_in(f.thread).is_some_and(|k| k.windows.contains(&dialog)) => Choice::This(dialog),
            _ => Choice::Held(meant.window, dialog),
        },
    }
}

/// Collect what `choose` needs, and take its choice. One that is switched off is returned as it is:
/// `ready` waits for it, or names its dialog. When the step names no window it is the one used last,
/// or the dialog that this one waits for, as it is for a user.
fn keyboard_choice(id: &str, step: &Value, ctx: &Ctx, waited_for: Option<i64>) -> Result<(ws::Manifest, win::Desktop, win::WinInfo)> {
    let wm = window_match(step)?;
    if wm.is_empty() {
        let (m, d, mut w) = target(id, step, ctx)?;
        let h = win::hwnd(w.window_id);
        if let Some(dialog) = Some(h).filter(|h| !win::enabled(*h)).and_then(win::dialog_of) {
            w = win::info(dialog, 0);
        }
        return Ok((m, d, w));
    }
    let (m, d) = ws::open(id)?;
    let found = ws::find_windows(&m, &d, &wm)?;
    let (mut fits, mut keyboards): (Vec<Fit>, Vec<Keyboard>) = (vec![], vec![]);
    for w in &found {
        let h = win::hwnd(w.window_id);
        let (thread, enabled) = (win::window_pid(h).1, win::enabled(h));
        let aside = win::off_screen(h) || (wm.class_contains.is_none() && win::is_popup(h));
        fits.push(Fit { window: w.window_id, thread, enabled, aside, dialog: if enabled { None } else { win::dialog_of(h).map(|d| d as i64) } });
        if keyboards.iter().all(|k| k.thread != thread) {
            let up = |h: &HWND| if win::has_caption(*h) { None } else { win::owner(*h).map(win::root_of) };
            let windows: Vec<HWND> = std::iter::successors(win::focused(h).map(win::root_of), up).take(8).collect();
            if let Some(last) = windows.last() {
                keyboards.push(Keyboard { thread, captioned: win::has_caption(*last), windows: windows.iter().map(|h| *h as i64).collect() });
            }
        }
    }
    let chosen = match choose(&fits, &keyboards, ctx.last_window, waited_for) {
        Choice::This(w) | Choice::Wait(w) | Choice::Held(w, _) => w,
        Choice::Several => bail!("several windows fit, and none of them has the keyboard, so nothing was sent; name one by window_id or title_contains, or click into it first"),
        Choice::Nothing => return ws::resolve(&m, &d, &wm).map(|w| (m, d, w)),
    };
    let w = found.into_iter().find(|w| w.window_id == chosen).ok_or_else(|| anyhow!("no window"))?;
    Ok((m, d, w))
}

/// The title of the window that keys or text for this control go to, for the step's reply: a wrong
/// choice must be seen. A palette may have no title of its own.
fn receiver(control: HWND) -> String {
    let (top, main) = (win::root_of(control), win::main_of(control));
    match win::title(top) {
        t if !t.is_empty() => t,
        _ if main != top => format!("(no title) of {:?}", win::title(main)),
        _ => format!("(no title) {}", win::class(top)),
    }
}

/// The windows to look for a control in, best first: an open menu, the window that the step means,
/// then the program's other windows without a title bar (drop-downs and pop-ups). One that the
/// step names by its id or class is the only one.
fn ui_windows(d: &win::Desktop, step: &Value, w: &win::WinInfo) -> Result<Vec<i64>> {
    let wm = window_match(step)?;
    if wm.window_id.is_some() || wm.class_contains.is_some() {
        return Ok(vec![w.window_id]);
    }
    // A menu that a search opened is no part of the program, and one that is stuck may still show.
    let ours = win::search_menu(win::hwnd(w.window_id));
    let popups = win::list_windows(d, false).into_iter().filter(|p| p.pid == w.pid && p.window_id != w.window_id && !win::has_caption(win::hwnd(p.window_id)) && !(ours && p.class == "#32768"));
    let (menus, others): (Vec<_>, Vec<_>) = popups.map(|p| (p.class == "#32768", p.window_id)).partition(|(menu, _)| *menu);
    Ok(menus.into_iter().map(|(_, h)| h).chain([w.window_id]).chain(others.into_iter().map(|(_, h)| h)).collect())
}

/// Do something with a control in the first of these windows that has it.
fn in_first(windows: &[i64], own: i64, mut f: impl FnMut(i64) -> Result<Value>) -> Result<Value> {
    let mut not_there = None;
    for h in windows {
        match f(*h) {
            // A menu or a tooltip may have closed before the control was found. One that closed
            // after that may have been pressed, and the next window must not be pressed too.
            Err(e) if e.is::<uia::NotFound>() && (e.to_string().starts_with("no element matches") || (*h != own && !win::is_window(win::hwnd(*h)))) => {
                if *h == own || not_there.is_none() {
                    not_there = Some(e);
                }
            }
            r => return r,
        }
    }
    Err(not_there.unwrap_or_else(|| anyhow!("the window is gone")))
}

/// find in the first of these windows that has a match.
fn find_first(desktop: &str, windows: &[i64], own: i64, step: &Value, max_nodes: usize, search: &uia::Search) -> Result<Value> {
    let mut none = Value::Null;
    for h in windows {
        let r = match uia::find(desktop, *h, selector(step), i(step, "max_depth").unwrap_or(30) as usize, max_nodes, search) {
            Err(_) if *h != own && !win::is_window(win::hwnd(*h)) => continue,
            r => r?,
        };
        if r["matches"].as_array().is_some_and(|a| !a.is_empty()) {
            return Ok(r);
        }
        none = r;
    }
    Ok(none)
}

/// Give a window that the step names the keyboard when another window of the same thread has it. A
/// box without a title bar that the window opened keeps it.
fn give_keyboard(m: &ws::Manifest, w: &win::WinInfo, step: &Value) -> Result<()> {
    let top = win::hwnd(w.window_id);
    let elsewhere = || Some(win::root_of(win::focus_of(top))).filter(|r| *r != top && win::has_caption(*r) && win::has_caption(top));
    if window_match(step)?.is_empty() || elsewhere().is_none() {
        return Ok(());
    }
    // Revit's main window hands the keyboard on to its drawing.
    let raw = crate::look::canvases(top).first().copied().filter(|_| crate::look::is_revit(w)).unwrap_or(top) as isize;
    win::on_desktop(&m.desktop, move || win::focus_control(raw as _))?;
    match elsewhere() {
        Some(other) => bail!("{:?} did not take the keyboard from {:?}, so nothing was sent; click into it first", w.title, win::title(other)),
        None => Ok(()),
    }
}

/// Where keys go: the focused control of the window; if nothing inside has focus, the control
/// clicked last in that window.
fn keyboard_target(m: &ws::Manifest, w: &win::WinInfo, ctx: &Ctx) -> Result<HWND> {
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
            let named = named_window(id, step, ctx)?;
            if let Some(w) = &named {
                x += w.x;
                y += w.y;
            }
            if action != "move" {
                reach(id, &d, named.as_ref(), x, y)?;
            }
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
                if matches!(button, win::Button::Left) && count == 1 {
                    if let Some(top) = win::top_window_at(&d, x, y) {
                        if win::class(win::target_at(top, x, y)).starts_with("HwndWrapper[") {
                            let h = top as isize as i64;
                            ctx.last_window = Some(h);
                            return uia::click_at(&m.desktop, h, x, y).map_err(|e| anyhow!("{e}; this is a WPF window, which takes no posted clicks"));
                        }
                    }
                }
                let t = win::post_click(&d, x, y, button, count)?;
                if let Some(top) = win::top_window_at(&d, x, y) {
                    ctx.last_window = Some(top as isize as i64);
                }
                ctx.last_control = Some(t as isize as i64);
                // A real click gives the drawing the keyboard; a posted one leaves it where it was,
                // in Properties or the Project Browser, and the next keys would go there.
                let mut note = None;
                if win::is_text_input(t) || win::class(t).starts_with("AfxFrameOrView") {
                    std::thread::sleep(Duration::from_millis(30));
                    // It may have opened a dialog or closed its window instead.
                    if win::is_window(t) && win::enabled(win::root_of(t)) {
                        note = give_focus(&m.desktop, t as isize)?;
                    }
                }
                let mut out = json!({"clicked": [x, y], "target_class": win::class(t), "window": win::title(win::root_of(t))});
                if let Some(note) = note {
                    out["note"] = json!(note);
                }
                out
            }
        }
        "drag" => {
            let (m, d) = ws::open(id)?;
            let g = |k: &str, alt: &str, short: &str| i(step, k).or_else(|| i(step, alt)).or_else(|| i(step, short)).map(|v| v as i32).ok_or_else(|| anyhow!("drag needs {k}"));
            let named = named_window(id, step, ctx)?;
            let (ox, oy) = named.as_ref().map_or((0, 0), |w| (w.x, w.y));
            let (from, to) = ((g("x", "from_x", "x1")? + ox, g("y", "from_y", "y1")? + oy), (g("to_x", "to_x", "x2")? + ox, g("to_y", "to_y", "y2")? + oy));
            reach(id, &d, named.as_ref(), from.0, from.1)?;
            let (wid, steps) = (id.to_string(), i(step, "steps").unwrap_or(12).clamp(1, 200) as u32);
            let (top, t) = win::on_desktop(&m.desktop, move || ws::open(&wid).and_then(|(_, d)| win::post_drag(&d, from, to, steps)))??;
            // as after a click: the keys that follow a box selection belong to the drawing
            // of the window that took the drag, unless it closed itself
            let open = win::is_window(t as _);
            ctx.last_window = win::is_window(top as _).then_some(top as i64);
            ctx.last_control = open.then_some(t as i64);
            if open && win::class(t as _).starts_with("AfxFrameOrView") {
                win::on_desktop(&m.desktop, move || win::focus_control(t as _))?;
            }
            ws::set_pointer(id, to.0, to.1);
            json!({"dragged": [from, to]})
        }
        "scroll" => {
            let (_m, d) = ws::open(id)?;
            let named = named_window(id, step, ctx)?;
            let (ox, oy) = named.as_ref().map_or((0, 0), |w| (w.x, w.y));
            let (x, y) = (i(step, "x").unwrap_or(0) as i32 + ox, i(step, "y").unwrap_or(0) as i32 + oy);
            // clicks (negative = down), or direction up/down/left/right with amount (as on Linux)
            let amount = i(step, "amount").unwrap_or(3).clamp(1, 50) as i32;
            let (clicks, horizontal) = match s(step, "direction") {
                Some("up") => (amount, false),
                Some("down") => (-amount, false),
                Some("left") => (-amount, true),
                Some("right") => (amount, true),
                Some(other) => bail!("direction must be up, down, left or right, not {other:?}"),
                None => (i(step, "clicks").unwrap_or(-3).clamp(-300, 300) as i32, false),
            };
            reach(id, &d, named.as_ref(), x, y)?;
            win::post_scroll(&d, x, y, clicks, horizontal)?;
            ws::set_pointer(id, x, y);
            json!({"scrolled": clicks, "horizontal": horizontal, "at": [x, y]})
        }
        "run_in_terminal" | "terminal_run" => crate::term::run(id, step)?,
        "terminal_read" => crate::term::read(id, step)?,
        "terminal_input" => crate::term::input(id, step)?,
        // "keys" with a chord such as "ctrl+w" is one key press, not a run of letters.
        act @ ("key" | "keys") if act == "key" || s(step, "keys").is_some_and(is_chord) => {
            let raw = s(step, act).ok_or_else(|| anyhow!("key needs \"key\""))?;
            let (key, code, mut mods) = chord(raw)?;
            mods.extend(modifiers(step)?);
            // Copy, cut and paste chords never reach the app: they would use the user's clipboard.
            if let Some(op) = clipboard_chord(key, &mods) {
                return clipboard_shortcut(id, step, ctx, op);
            }
            let (_m, _d, w) = keyboard_window(id, step, ctx, false)?;
            let mut tgt = keyboard_target(&_m, &w, ctx)? as isize;
            // A chord such as Ctrl+S is lost without a word when nothing inside Revit's main window
            // has the keyboard, or its "export complete" notice has it: give it to the drawing.
            // Its ribbon fields have no window of their own and look the same from here, so plain
            // keys and the chords of text editing stay where they are.
            let top = win::hwnd(w.window_id);
            let outside = tgt == top as isize || (win::root_of(tgt as _) != top && !win::is_text_input(tgt as _));
            if outside && program_chord(key, &mods) && crate::look::is_revit(&w) {
                // a schedule takes chords as well as a drawing does
                if let Some(raw) = drawing_of(top).or_else(|| crate::look::canvases(top).first().map(|h| *h as isize)) {
                    win::on_desktop(&_m.desktop, move || win::focus_control(raw as _))?;
                    tgt = raw;
                }
            }
            let (rep, window) = (repeat_of(step)?, receiver(win::focus_of(tgt as _)));
            let t = win::on_desktop(&_m.desktop, move || win::post_key(tgt as _, code, &mods, rep).map(|h| h as isize))?? as i64;
            let t = win::hwnd(t);
            ctx.last_window = Some(w.window_id);
            json!({"key": key, "to_class": win::class(t), "window": window})
        }
        "keys" => {
            // A run of plain keys, such as a Revit shortcut "VG" or "ZF".
            let (_m, _d, mut w) = keyboard_window(id, step, ctx, false)?;
            let seq = s(step, "keys").ok_or_else(|| anyhow!("keys needs \"keys\""))?;
            plain_run(step)?;
            if seq.chars().all(|c| c.is_ascii_alphabetic()) {
                w = main_of_panel(step, &_d, w);
            }
            let mut tgt = keyboard_target(&_m, &w, ctx)?;
            let revit = crate::look::is_revit(&w);
            // One to three letters for Revit's main window are a command: they go to the drawing,
            // whatever has the keyboard, and may be logged. Text for a field goes in with "type".
            let drawing = drawing_of(win::hwnd(w.window_id));
            let short = revit && seq.len() <= 3;
            if short && drawing.is_none() && seq.len() > 1 && seq.chars().all(|c| c.is_ascii_uppercase()) && !crate::look::canvases(win::hwnd(w.window_id)).is_empty() && !win::is_text_input(win::focus_of(tgt)) {
                bail!("a schedule is open, and Revit loses shortcuts there: open a drawing view first");
            }
            let shortcut = short && drawing.is_some() && seq.chars().all(|c| c.is_ascii_alphanumeric());
            if let (true, Some(raw)) = (shortcut, drawing) {
                if win::has_caret(raw as _) {
                    bail!("a text note is open for typing: click an empty place in the drawing first, or add to the text with \"type\"");
                }
                win::on_desktop(&_m.desktop, move || win::focus_control(raw as _))?;
                tgt = raw as _;
            }
            let window = receiver(win::focus_of(tgt));
            press_letters(tgt, seq, revit)?;
            ctx.last_window = Some(w.window_id);
            json!({"keys": seq, "window": window, "shortcut": shortcut})
        }
        "type" | "type_text" => {
            let text = s(step, "text").ok_or_else(|| anyhow!("type needs \"text\""))?;
            let (_m, _d, w) = keyboard_window(id, step, ctx, false)?;
            let t = win::focus_of(keyboard_target(&_m, &w, ctx)?);
            let window = receiver(t);
            // The first digit typed over Revit's drawing opens a small box for the length, and the
            // rest belongs in that box.
            let first = text.chars().next().filter(|c| c.is_ascii_digit() && text.len() > 1 && win::class(t).starts_with("AfxFrameOrView"));
            if let Some(c) = first {
                win::post_chars(t, &c.to_string());
                let t0 = Instant::now();
                while win::focus_of(t) == t && t0.elapsed() < Duration::from_millis(1_000) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                win::post_chars(win::focus_of(t), &text[1..]);
            } else {
                win::post_chars(t, text);
            }
            ctx.last_window = Some(w.window_id);
            json!({"typed_chars": text.chars().count(), "to_class": win::class(t), "window": window})
        }
        "set_text" => {
            let text = s(step, "text").ok_or_else(|| anyhow!("set_text needs \"text\""))?;
            let (_m, _d, w) = keyboard_window(id, step, ctx, false)?;
            let t = win::focus_of(keyboard_target(&_m, &w, ctx)?);
            let window = receiver(t);
            if !win::enter_text(t, text) {
                bail!("the focused control ({}) did not take WM_SETTEXT; use ui_set_value or type", win::class(t));
            }
            json!({"set_text": true, "now": win::get_text(t), "window": window})
        }
        "wait" => {
            let ms = i(step, "ms").unwrap_or(500).clamp(0, 60_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            json!({"waited_ms": ms})
        }
        "wait_ready" => {
            let quiet = i(step, "quiet_ms").unwrap_or(400).clamp(100, 10_000) as u64;
            let timeout = i(step, "timeout_ms").unwrap_or(30_000).clamp(0, 600_000) as u64;
            let named = window_match(step)?;
            let (last, launched) = (ctx.last_window, ctx.launched);
            let mut found: Option<win::WinInfo> = None;
            // A program that is starting may have no window yet, or only one that closes again.
            let ms = win::wait_ready(quiet, timeout, || {
                let (m, d) = ws::open(id)?;
                if !found.as_ref().is_some_and(|w| win::is_window(win::hwnd(w.window_id))) {
                    let mut wm = named.clone();
                    if wm.is_empty() {
                        match last.filter(|w| win::is_window(win::hwnd(*w))) {
                            Some(w) => wm.window_id = Some(w),
                            // a starter that has handed over and ended owns no window
                            None => wm.pid = launched.filter(|p| matches!(win::wait_pid(*p, 0), Ok(None))),
                        }
                    }
                    found = ws::find_windows(&m, &d, &wm)?.into_iter().next();
                }
                Ok(found.as_ref().map(|w| win::hwnd(w.window_id)))
            })?;
            let w = found.ok_or_else(|| anyhow!("no window"))?;
            ctx.last_window = Some(w.window_id);
            let mut out = json!({"ready_after_ms": ms, "window": w.title});
            let h = win::hwnd(w.window_id);
            if !win::enabled(h) {
                match win::dialog_of(h) {
                    Some(dialog) => (out["dialog_open"], out["dialog"]) = (json!(true), json!(win::title(dialog))),
                    None => out["switched_off"] = json!(true),
                }
            }
            out
        }
        "command" => {
            let (m, d, w) = target(id, step, ctx)?;
            let w = main_of_panel(step, &d, w);
            let (what, exact) = match (s(step, "id"), s(step, "name")) {
                (Some(cmd), _) => (cmd, true),
                (None, Some(name)) => (name, false),
                _ => bail!("command needs \"name\", for example \"Project Information\", or \"id\", for example \"ID_EXPORT_PDF\""),
            };
            if crate::look::is_revit(&w) {
                ready(id, win::hwnd(w.window_id))?;
            }
            run_command(&m, &w, what, exact, ctx)?
        }
        "wait_window" => {
            let w = ws::wait_window(id, &window_match(step)?, timeout_ms(step, 10_000))?;
            ctx.last_window = Some(w.window_id);
            json!({"window": w})
        }
        "wait_window_gone" => {
            let wm = window_match(step)?;
            let t0 = Instant::now();
            let timeout = timeout_ms(step, 10_000);
            loop {
                let (m, d) = ws::open(id)?;
                if ws::find_windows(&m, &d, &wm)?.is_empty() {
                    break;
                }
                if t0.elapsed() > Duration::from_millis(timeout) {
                    bail!("the window is still there after {timeout} ms; {}", ws::there_are(&d));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            json!({"gone": true})
        }
        "focus_window" => {
            let (_m, _d, w) = target(id, step, ctx)?;
            awake(id, win::hwnd(w.window_id), false)?;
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
            let args = words(step, "args")?;
            let app = ws::launch(id, cmd, &args, s(step, "cwd"), s(step, "name").map(String::from), b(step, "software_render").unwrap_or(false), perms, &env_of(step))?;
            ctx.last_window = None;
            ctx.window_known = true;
            ctx.launched = Some(app.pid);
            json!({"app": app})
        }
        "run_app" => {
            let cmd = s(step, "command").ok_or_else(|| anyhow!("run_app needs \"command\""))?;
            let args = words(step, "args")?;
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
            let mut wm = window_match(step)?;
            if wm.is_empty() {
                wm.window_id = ctx.last_window;
            }
            let include_hidden = action == "show_window";
            let t0 = Instant::now();
            let timeout = timeout_ms(step, 0);
            let w = loop {
                // Among a program's hidden windows most are helpers that nobody should see.
                let rank = |w: &win::WinInfo| match (w.minimized, w.visible) {
                    _ if !include_hidden => 0,
                    (true, _) => 0,
                    (_, true) => 1,
                    _ if win::has_caption(win::hwnd(w.window_id)) => 2,
                    _ => 3,
                };
                if let Some(w) = ws::find_windows_ext(&m, &d, &wm, include_hidden)?.into_iter().min_by_key(rank) {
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
        "browser_open" => {
            let before = launches(id);
            let out = crate::browser::open(id, step, perms, &mut ctx.browser_target);
            if launches(id) != before {
                (ctx.last_window, ctx.window_known) = (None, true);
            }
            out?
        }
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
            let (m, d, mut w) = target(id, step, ctx)?;
            let depth = i(step, "max_depth").unwrap_or(30) as usize;
            let h = win::hwnd(w.window_id);
            let mut windows = ui_windows(&d, step, &w)?;
            // A box without a title bar that holds the window is searched with it.
            let own_box = || !win::enabled(h) && win::dialog_of(h).is_some_and(|b| windows.contains(&(b as i64)));
            if !matches!(action.as_str(), "ui_invoke" | "ui_set_value") || own_box() {
                awake(id, h, matches!(action.as_str(), "ui_read" | "ui_find"))?;
            } else if ready(id, h)? {
                w = target(id, step, ctx)?.2;
                windows = ui_windows(&d, step, &w)?;
            }
            ctx.last_window = Some(w.window_id);
            // Finding a ribbon button by its id takes seconds, or half a minute, in a large project.
            // The same command by the user's own shortcut takes none. Shortcuts need a drawing view.
            let cmd = s(step, "automation_id").filter(|a| action == "ui_invoke" && a.starts_with("ID_") && crate::look::is_revit(&w));
            let known = cmd.map(|c| crate::look::command(&w.title, c, true));
            if let (Some(c), Some(Ok(k))) = (cmd, &known) {
                // Keys that also start another command are no way to press exactly this button.
                if k.also.is_empty() && drawing_of(win::hwnd(w.window_id)).is_some() {
                    return run_command(&m, &w, c, true, ctx);
                }
            }
            let search = uia::Search::new(id);
            match action.as_str() {
                "ui_invoke" => in_first(&windows, w.window_id, |h| uia::invoke(&m.desktop, h, selector(step), depth, &search)).map_err(|e| match known {
                    Some(Err(hint)) => anyhow!("{e}. {hint}"),
                    _ => e,
                })?,
                "ui_set_value" => in_first(&windows, w.window_id, |h| uia::set_value(&m.desktop, h, selector(step), s(step, "value").unwrap_or("").to_string(), depth, &search))?,
                "ui_read" => in_first(&windows, w.window_id, |h| uia::read(&m.desktop, h, selector(step), depth, &search))?,
                "ui_focus" => {
                    let out = in_first(&windows, w.window_id, |h| uia::focus(&m.desktop, h, selector(step), depth, &search))?;
                    ctx.last_control = out["control_id"].as_i64();
                    out
                }
                _ => find_first(&m.desktop, &windows, w.window_id, step, i(step, "max_nodes").unwrap_or(4000) as usize, &search)?,
            }
        }
        "ui_wait" => {
            let timeout = timeout_ms(step, 10_000);
            let t0 = Instant::now();
            loop {
                let (m, d, w) = target(id, step, ctx)?;
                let search = uia::Search::within(id, Duration::from_millis(timeout).saturating_sub(t0.elapsed()));
                let (r, busy) = match find_first(&m.desktop, &ui_windows(&d, step, &w)?, w.window_id, step, 4000, &search) {
                    // Its program is at work, which this waits for too.
                    Err(e) if e.is::<uia::NotFound>() => (Value::Null, format!(": {e}")),
                    r => (r?, String::new()),
                };
                if r["matches"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                    break r;
                }
                if t0.elapsed() > Duration::from_millis(timeout) {
                    bail!("element did not appear within {timeout} ms{busy}");
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        "look" => {
            let region = match (i(step, "x"), i(step, "y"), i(step, "width"), i(step, "height")) {
                (Some(x), Some(y), Some(w), Some(h)) => Some(crate::look::Region { x: x as i32, y: y as i32, width: w as i32, height: h as i32 }),
                (None, None, None, None) => None,
                _ => bail!("to enlarge a part give x, y, width and height"),
            };
            let l = crate::look::look(id, &window_match(step)?, region, i(step, "max_width").map(|v| v as u32), s(step, "output_path").map(String::from))?;
            let mut d = l.detail;
            d["path"] = json!(l.shot.path);
            d["scale"] = json!(l.shot.scale);
            ctx.shots.push(l.shot);
            // An enlarged part does not show the workspace; the closing screenshot still does.
            ctx.looked = region.is_none();
            d
        }
        "screenshot" => {
            let wm = window_match(step)?;
            let shot = ws::screenshot(id, if wm.is_empty() { None } else { Some(&wm) }, i(step, "max_width").map(|v| v as u32), None)?;
            let d = json!({"path": shot.path, "width": shot.width, "height": shot.height, "scale": shot.scale, "notes": shot.notes});
            ctx.shots.push(shot);
            d
        }
        other => bail!("unknown action {other:?}"),
    };
    Ok(out)
}

/// A chord such as "ctrl+shift+s" as its key, key code and modifiers.
fn chord(raw: &str) -> Result<(&str, u16, Vec<u16>)> {
    let (key, mods) = match raw.rsplit_once('+') {
        Some((m, k)) if !k.is_empty() && raw.len() > 1 => (k, m.split('+').map(|x| win::vk(x).filter(|_| is_modifier(x)).ok_or_else(|| anyhow!("unknown modifier {x:?}"))).collect::<Result<Vec<u16>>>()?),
        _ => (raw, vec![]),
    };
    Ok((key, win::vk(key).ok_or_else(|| anyhow!("unknown key {key:?}"))?, mods))
}

fn is_modifier(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "ctrl" | "control" | "shift" | "alt" | "menu" | "win" | "meta")
}

/// "keys" that are one chord, such as "ctrl+w", and not a run of letters.
fn is_chord(keys: &str) -> bool {
    keys.len() > 1 && keys.contains('+') && chord(keys).is_ok()
}

/// The items of "args" or of a terminal's "command". Numbers and true/false count as text; anything
/// else is refused, because a dropped argument changes the command.
pub fn words(step: &Value, field: &str) -> Result<Vec<String>> {
    let a = match step.get(field) {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::String(t)) if t.trim().is_empty() => return Ok(vec![]),
        Some(Value::Array(a)) => a,
        Some(_) => bail!("{field} must be an array, with one item for each argument"),
    };
    a.iter()
        .map(|x| match x {
            Value::String(t) => Ok(t.clone()),
            Value::Number(_) | Value::Bool(_) => Ok(x.to_string()),
            _ => bail!("every item of {field} must be text, and {x} is not"),
        })
        .collect()
}

/// A chord or function key that is a command of the program, also while a text field has the
/// keyboard. Undo and the like belong to the field.
fn program_chord(key: &str, mods: &[u16]) -> bool {
    let k = key.trim().to_ascii_lowercase();
    if k.len() > 1 && k.strip_prefix('f').is_some_and(|n| n.parse::<u8>().is_ok()) {
        return true;
    }
    let ctrl = win::vk("ctrl").is_some_and(|v| mods.contains(&v));
    ctrl && k.len() == 1 && !matches!(k.as_str(), "z" | "y" | "a" | "b" | "i" | "u" | "c" | "x" | "v")
}

/// Revit's drawing area: the one with the keyboard when several views are tiled, else the largest.
/// A schedule sits in the same kind of window with a grid in it, and letters sent there are lost.
fn drawing_of(top: windows_sys::Win32::Foundation::HWND) -> Option<isize> {
    let mut all = crate::look::canvases(top);
    all.retain(|h| !win::children(*h).iter().any(|c| win::class(*c) == "GXWND"));
    all.iter().find(|h| in_drawing(**h)).or(all.first()).map(|h| *h as isize)
}

fn in_drawing(canvas: windows_sys::Win32::Foundation::HWND) -> bool {
    let focus = win::focus_of(win::root_of(canvas));
    focus == canvas || win::children(canvas).contains(&focus)
}

/// Press plain keys one after another.
fn press_letters(tgt: windows_sys::Win32::Foundation::HWND, seq: &str, revit: bool) -> Result<()> {
    // all or nothing: the first letters of "ctrl+/" would start commands
    if let Some(c) = seq.chars().find(|c| win::vk(&c.to_string()).is_none()) {
        bail!("cannot press {c:?} as a key; use type, or key with modifiers for a chord");
    }
    for c in seq.chars() {
        let code = win::vk(&c.to_string()).ok_or_else(|| anyhow!("cannot press {c:?} as a key; use type"))?;
        // Revit reads its shortcuts as characters and would miss them without a word
        // where the key does not become this letter: send it the letter itself.
        if !revit || win::key_types(win::focus_of(tgt), c) {
            win::post_key(tgt, code, &[], 1)?;
        } else {
            win::post_chars(win::focus_of(tgt), &c.to_string());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

/// After a click in a floating panel (Revit's Project Browser) a shortcut is still meant for the
/// program itself. Not from a list, a menu or a field, and not while a dialog has the main
/// window locked.
fn main_of_panel(step: &Value, d: &win::Desktop, w: win::WinInfo) -> win::WinInfo {
    let panel = w.title.is_empty() && w.class.starts_with("HwndWrapper[") && !win::is_text_input(win::focus_of(win::hwnd(w.window_id)));
    if !panel || window_match(step).map_or(true, |wm| !wm.is_empty()) {
        return w;
    }
    let main = win::list_windows(d, false).into_iter().find(|o| o.pid == w.pid && crate::look::is_revit(o));
    main.filter(|o| win::enabled(win::hwnd(o.window_id))).unwrap_or(w)
}

/// Start a command of Revit by the shortcut the user's own keyboard settings give it. The keys
/// go to the drawing: anywhere else they could end up as text in a field.
fn run_command(m: &ws::Manifest, w: &win::WinInfo, what: &str, exact: bool, ctx: &mut Ctx) -> Result<Value> {
    if !crate::look::is_revit(w) {
        bail!("command works on Revit's main window, and this is {:?}", w.title);
    }
    if !win::enabled(win::hwnd(w.window_id)) {
        bail!("a dialog is open in Revit; answer it first");
    }
    let c = crate::look::command(&w.title, what, exact)?;
    let keys = c.keys.ok_or_else(|| anyhow!("no keyboard shortcut is set for {}", c.name))?;
    let canvas = drawing_of(win::hwnd(w.window_id)).ok_or_else(|| anyhow!("Revit shows no drawing now (a schedule, or its Home page), and shortcuts go to the drawing: open a drawing view first, or press the button with ui_invoke"))?;
    win::on_desktop(&m.desktop, move || win::focus_control(canvas as _))?;
    if !in_drawing(canvas as _) {
        bail!("the drawing did not take the keyboard, so nothing was sent; click an empty place in it and try again");
    }
    if win::has_caret(canvas as _) {
        bail!("a text note is open for typing, and the letters of {} would go into it: click an empty place in the drawing first", c.name);
    }
    if keys.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
        press_letters(canvas as _, &keys, true)?;
    } else {
        let (key, code, mods) = chord(&keys)?;
        if clipboard_chord(key, &mods).is_some() {
            bail!("{} is on {keys}, which would use the user's clipboard", c.name);
        }
        win::on_desktop(&m.desktop, move || win::post_key(canvas as _, code, &mods, 1).map(|_| ()))??;
    }
    ctx.last_window = Some(w.window_id);
    let mut out = json!({"command": c.name, "command_id": c.id, "keys": keys, "window": w.title});
    if !c.also.is_empty() {
        out["same_keys"] = json!(c.also);
        out["note"] = json!("other commands have the same keys, and Revit chooses by the situation: check what started");
    }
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

/// Which clipboard operation a key chord is: ctrl+c / ctrl+insert copy, ctrl+x / shift+delete
/// cut, ctrl+v / shift+insert paste. Other chords (with alt, or other keys) are not.
pub fn clipboard_chord(key: &str, mods: &[u16]) -> Option<&'static str> {
    let has = |name: &str| win::vk(name).map(|v| mods.contains(&v)).unwrap_or(false);
    let (ctrl, shift, alt) = (has("ctrl"), has("shift"), has("alt") || has("win"));
    if alt {
        return None;
    }
    match (ctrl, shift, key.trim().to_ascii_lowercase().as_str()) {
        (true, false, "c") | (true, false, "insert") | (true, false, "ins") => Some("copy"),
        (true, false, "x") | (false, true, "delete") | (false, true, "del") => Some("cut"),
        (true, false, "v") | (false, true, "insert") | (false, true, "ins") => Some("paste"),
        _ => None,
    }
}

/// The selection of the focused control in a workspace window, read without the clipboard:
/// a workspace browser page through DevTools, an Edit control with EM_GETSEL + WM_GETTEXT, any
/// other control through UI Automation's TextPattern. With cut, the selection is also deleted.
/// Returns the text and the route taken.
fn read_selection(id: &str, ctx: &mut Ctx, m: &ws::Manifest, w: &win::WinInfo, cut: bool) -> Result<(String, &'static str, Option<String>)> {
    // A cut deletes only a selection the private clipboard can hold: not empty, at most 64 KiB.
    let fits = |t: &str| !t.is_empty() && t.len() <= ws::CLIPBOARD_MAX;
    if let Some(browser) = browser_of(m, w) {
        let (t, deleted) = crate::browser::selection(id, &browser, cut, ws::CLIPBOARD_MAX)?;
        return Ok((t, if cut && deleted { "browser_selection+delete" } else { "browser_selection" }, None));
    }
    awake(id, win::hwnd(w.window_id), false)?;
    let t = win::focus_of(keyboard_target(m, w, ctx)?);
    let cls = win::class(t);
    let lc = cls.to_ascii_lowercase();
    // Plain Edit controls (WinForms TextBox included); RichEdit counts line breaks differently, so it goes through UIA.
    if lc == "edit" || lc.contains(".edit.") {
        if let Some((a, b)) = win::edit_selection(t)? {
            let all = win::get_text_utf16(t)?;
            let (a, b) = (a.min(all.len()), b.min(all.len()));
            let text = String::from_utf16_lossy(&all[a..b]);
            if cut && fits(&text) && !win::replace_sel(t, "") {
                std::fs::write(ws::clipboard_path(id), &text)?;
                bail!("the program does not answer. It may still delete the selection when it goes on; the text is in the workspace clipboard");
            }
            return Ok((text, if cut { "edit_em_getsel+em_replacesel" } else { "edit_em_getsel" }, Some(cls)));
        }
    }
    // Rich text controls end lines with a bare \r; keep the usual \n.
    let text = crate::uia::selection_text(&m.desktop, t as isize as i64)?.replace("\r\n", "\n").replace('\r', "\n");
    if cut && fits(&text) {
        let raw = t as isize;
        let del = win::vk("delete").unwrap_or(0x2E);
        win::on_desktop(&m.desktop, move || win::post_key(raw as _, del, &[], 1).map(|_| ()))??;
    }
    Ok((text, if cut { "uia_text_selection+delete_key" } else { "uia_text_selection" }, Some(cls)))
}

/// Ctrl+C / Ctrl+X / Ctrl+V and their Insert/Delete forms, handled with the workspace's private
/// clipboard: copy and cut store the selection there, paste inserts it. If the selection cannot
/// be read, nothing is sent and the step fails.
fn clipboard_shortcut(id: &str, step: &Value, ctx: &mut Ctx, op: &str) -> Result<Value> {
    if op == "paste" {
        let mut r = paste(id, step, ctx)?;
        r["shortcut"] = json!("paste");
        r["route"] = r["method"].clone();
        r["clipboard"] = json!("workspace (private); the user's clipboard was not used");
        return Ok(r);
    }
    // Text can be copied from a window that a dialog holds.
    let (m, _d, w) = match keyboard_choice(id, step, ctx, None)? {
        (m, d, w) if op == "copy" && !win::enabled(win::hwnd(w.window_id)) => (m, d, w),
        _ => keyboard_window(id, step, ctx, true)?,
    };
    ctx.last_window = Some(w.window_id);
    let window = if browser_of(&m, &w).is_some() { w.title.clone() } else { receiver(win::focus_of(win::hwnd(w.window_id))) };
    let (text, route, class) = read_selection(id, ctx, &m, &w, op == "cut").map_err(|e| anyhow!("{op} was not sent: the selection could not be read without the user's clipboard ({e})"))?;
    if text.is_empty() {
        bail!("{op} was not sent: nothing is selected in the focused control (the workspace clipboard is unchanged)");
    }
    if text.len() > ws::CLIPBOARD_MAX {
        bail!("{op} was not sent: the selection is larger than the 64 KiB workspace clipboard");
    }
    std::fs::write(ws::clipboard_path(id), &text)?;
    Ok(json!({"shortcut": op, "route": route, "chars": text.chars().count(), "to_class": class, "window": window, "clipboard": "workspace (private); the user's clipboard was not used"}))
}

/// The app_id of the workspace browser that a window belongs to. A window of another process of
/// the same program is one of another browser: its text must not go to or come from this one.
fn browser_of(m: &ws::Manifest, w: &win::WinInfo) -> Option<String> {
    w.class.starts_with("Chrome_WidgetWin").then(|| crate::browser::list(m).into_iter().find(|b| b.pid == w.pid))?.map(|b| b.app_id)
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
    let (m, _d, w) = keyboard_window(id, step, ctx, !matches!(s(step, "method"), Some("chars" | "replace_sel")))?;
    ctx.last_window = Some(w.window_id);
    let wanted = s(step, "method").unwrap_or("auto");
    let browser = browser_of(&m, &w);
    if wanted == "browser" && browser.is_none() {
        bail!("nothing was pasted: {:?} is no window of a workspace browser; name one with a window filter, or use browser_type", w.title);
    }
    if let Some(browser) = browser.filter(|_| wanted == "browser" || wanted == "auto") {
        let r = crate::browser::insert_text(id, &browser, &text)?;
        return Ok(json!({"pasted_chars": text.chars().count(), "method": "browser_insert_text", "detail": r, "window": w.title}));
    }
    let t = win::focus_of(keyboard_target(&m, &w, ctx)?);
    let window = receiver(t);
    let cls = win::class(t).to_ascii_lowercase();
    // Edit, RichEdit and their superclasses (WinForms TextBox is WindowsForms10.EDIT.*).
    let edit_like = cls == "edit" || cls.starts_with("richedit") || cls.contains(".edit.") || cls.contains(".richedit");
    let method = if (wanted == "auto" || wanted == "replace_sel") && edit_like {
        if !win::replace_sel(t, &text) {
            bail!("{:?} did not take the text: its program does not answer. It may still take it when it goes on, so look before you paste again", w.title);
        }
        "em_replacesel"
    } else if wanted == "auto" || wanted == "chars" {
        win::post_chars(t, &text);
        "wm_char"
    } else {
        bail!("method must be auto, browser, replace_sel or chars");
    };
    Ok(json!({"pasted_chars": text.chars().count(), "method": method, "to_class": win::class(t), "window": window}))
}

/// Run a step in the workspace's own daemon (inside the hidden desktop).
pub fn via_daemon(id: &str, step: &Value) -> Result<Value> {
    in_daemon(id, step, &mut Ctx::default())
}

/// How many programs were started in a workspace. Terminals and commands that only print have no
/// window here.
fn launches(id: &str) -> usize {
    ws::load(id).map_or(0, |m| m.apps.iter().filter(|a| !matches!(a.kind.as_str(), "terminal" | "run")).count())
}

impl Ctx {
    /// Forget the window used last when a program was started since: the next step means that one.
    /// The daemon asks before each step, as most programs are started by the server, not by it.
    pub fn forget_after_launch(&mut self, id: &str) {
        let now = launches(id);
        if self.launches.replace(now).is_some_and(|before| before != now) {
            self.last_window = None;
        }
    }
}

/// The daemon and the server each run a part of a batch: both must mean the same window by "the
/// window of the previous step".
fn in_daemon(id: &str, step: &Value, ctx: &mut Ctx) -> Result<Value> {
    let (m, _d) = ws::open(id)?;
    crate::daemon::ensure(&m)?;
    let mut req = json!({"step": step});
    if ctx.window_known || ctx.last_window.is_some() {
        req["last_window"] = json!(ctx.last_window);
    }
    let r = crate::daemon::call(id, &req, Duration::from_secs(2))?;
    if let Some(w) = r.get("last_window") {
        ctx.last_window = w.as_i64();
        ctx.window_known = true;
    }
    detail(r)
}

/// Look with a tool that is no step of a job, in turn with the steps: a search can hold a menu open,
/// which would take the keys of a step (see win::SystemMenu).
pub fn look_in_daemon(id: &str, step: &Value) -> Result<Value> {
    if std::env::var("AGENT_WORKSPACE_NO_DAEMON").is_ok() {
        return run(id, step, &mut Ctx::default(), &Permissions::default());
    }
    let (m, _d) = ws::open(id)?;
    crate::daemon::ensure(&m)?;
    detail(crate::daemon::call(id, &json!({"step": step, "apart": true}), Duration::from_secs(2))?)
}

fn detail(r: Value) -> Result<Value> {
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
    let mut step = step.clone();
    match step.get_mut("window") {
        Some(w) if w.is_null() => {}
        Some(w) => ws::plain_window(w)?,
        None => {}
    }
    let step = &step;
    let action = s(step, "action").unwrap_or("").to_ascii_lowercase();
    // The daemon runs with no allowlist of its own: check terminal programs here.
    if matches!(action.as_str(), "run_in_terminal" | "terminal_run") {
        perms.check_app(&crate::term::program_of(step)?.0)?;
    }
    // A window named only by session ids is resolved before the step runs (close_window and
    // wait_window_gone remove it), so the logged step carries a lasting target for recipes.
    let named_before = session_named_window(id, step, ctx);
    let r = if crate::daemon::routed(&action) && std::env::var("AGENT_WORKSPACE_NO_DAEMON").is_err() {
        in_daemon(id, step, ctx)
    } else {
        run(id, step, ctx, perms)
    };
    let ms = t0.elapsed().as_millis() as u64;
    let ok = r.is_ok();
    let logged = !matches!(action.as_str(), "screenshot" | "browser_screenshot" | "browser_snapshot" | "browser_targets" | "browser_search_results" | "active_window" | "terminal_read");
    if logged {
        // An optional step that failed is part of the job (it may repeat a dropped key), so a
        // recipe made from these events keeps it. A refusal is not.
        let passed_over = !ok && step["optional"] == true && !r.as_ref().err().map(|e| e.is::<crate::Refused>()).unwrap_or(false);
        // Typed, pasted and set text stays out of the log unless the batch is recordable;
        // the step keeps only its size, and recipe_save turns it into a {{text_N}} parameter.
        let mut shown = step.clone();
        if ok {
            // A window that appears during the step (wait_window) is found after it.
            if let Some((w, others)) = named_before.or_else(|| session_named_window(id, step, ctx)) {
                add_lasting_target(&mut shown, &lasting_target(&w, &others));
            }
        }
        let mut error = r.as_ref().err().map(|e| e.to_string());
        let shortcut = action == "keys" && (r.as_ref().map(|d| d["shortcut"] == true).unwrap_or(false) || s(step, "keys").is_some_and(is_chord));
        if !shortcut {
            if let (Some(e), Some(text), false) = (&mut error, private_field(&action).and_then(|f| s(step, f)), ctx.recordable) {
                *e = without(e, text);
            }
            hide_text(&mut shown, &action, ctx.recordable);
        }
        let mut detail = json!({"ok": ok, "ms": ms, "step": shown, "recordable": ctx.recordable, "error": error});
        if passed_over {
            detail["passed_over"] = json!(true);
        }
        ws::event(id, "step", detail);
    }
    r
}

/// Log a step that was skipped because its unless_window was open: a recipe made from these
/// events keeps it, for the day the window is not there yet.
pub fn log_skipped(id: &str, step: &Value, recordable: bool) {
    let mut shown = step.clone();
    let action = s(step, "action").unwrap_or("").to_ascii_lowercase();
    if shown.get_mut("window").filter(|w| !w.is_null()).map(|w| ws::plain_window(w).is_err()).unwrap_or(false) {
        return;
    }
    hide_text(&mut shown, &action, recordable);
    ws::event(id, "step", json!({"ok": true, "skipped": true, "step": shown, "recordable": recordable}));
}

/// An error for the log, without the text that the step typed. A page may quote it. One or two
/// letters are left: they are in most words.
fn without(error: &str, text: &str) -> String {
    if text.chars().count() < 3 {
        return error.into();
    }
    let quoted = json!(text).to_string();
    error.replace(&quoted[1..quoted.len() - 1], "(the text)").replace(text, "(the text)")
}

fn hide_text(shown: &mut Value, action: &str, recordable: bool) {
    if recordable {
        return;
    }
    if let Some(f) = private_field(action) {
        if let Some(t) = shown.get(f).and_then(|t| t.as_str()).map(|t| t.chars().count()) {
            shown[f] = json!({"redacted": true, "chars": t});
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(id: i64, title: &str, class: &str) -> win::WinInfo {
        win::WinInfo { window_id: id, title: title.into(), class: class.into(), pid: 1, x: 0, y: 0, width: 10, height: 10, visible: true, minimized: false, z: 0 }
    }

    #[test]
    fn classes_lose_run_specific_parts() {
        assert_eq!(stable_class("WindowsForms10.Window.8.app.0.2157fa0_r13_ad1"), "WindowsForms10.Window");
        assert_eq!(stable_class("HwndWrapper[Revit.exe;;5a1b-guid]"), "HwndWrapper[Revit.exe");
        assert_eq!(stable_class("Afx:00400000:8:00010003"), "Afx:");
        assert_eq!(stable_class("Notepad"), "Notepad");
    }

    #[test]
    fn titles_lose_unsaved_marks() {
        assert_eq!(stable_title("*Untitled - Notepad"), "Untitled - Notepad");
        assert_eq!(stable_title("report.docx * "), "report.docx");
        assert_eq!(stable_title("\u{25cf} main.rs - Code"), "main.rs - Code");
        assert_eq!(stable_title("Revit (Not Responding)"), "Revit");
    }

    #[test]
    fn title_is_added_only_when_the_class_is_shared() {
        let a = w(1, "Settings", "WindowsForms10.Window.8.app.0.x_r13_ad1");
        let b = w(2, "*Main Form", "WindowsForms10.Window.8.app.0.y_r13_ad1");
        assert_eq!(lasting_target(&a, &[w(3, "Untitled - Notepad", "Notepad")]), vec![("class_contains", "WindowsForms10.Window".to_string())]);
        assert_eq!(lasting_target(&b, std::slice::from_ref(&a)), vec![("class_contains", "WindowsForms10.Window".to_string()), ("title_contains", "Main Form".to_string())]);
    }

    #[test]
    fn top_level_window_fields_are_read() {
        let wm = window_match(&json!({"action": "key", "class_contains": "Notepad", "title_contains": "doc", "pid": 5, "app_id": "form"})).unwrap();
        assert_eq!(wm.class_contains.as_deref(), Some("Notepad"));
        assert_eq!(wm.title_contains.as_deref(), Some("doc"));
        assert_eq!(wm.pid, Some(5));
        assert_eq!(wm.app.as_deref(), Some("form"));
        let nested = window_match(&json!({"action": "key", "window": {"class_contains": "Edit"}, "class_contains": "Other"})).unwrap();
        assert_eq!(nested.class_contains.as_deref(), Some("Edit"));
    }

    #[test]
    fn a_nested_window_takes_the_same_numbers_as_a_flat_one() {
        for target in [json!({"window_id": 132456, "pid": 5, "title_contains": "Budget"}), json!({"window_id": "132456", "pid": " 5", "title_contains": "Budget"})] {
            let mut flat = target.clone();
            flat["action"] = json!("close_window");
            for step in [flat, json!({"action": "close_window", "window": target})] {
                let wm = window_match(&step).unwrap();
                assert_eq!((wm.window_id, wm.pid, wm.title_contains.as_deref()), (Some(132456), Some(5), Some("Budget")), "{step}");
            }
        }
    }

    #[test]
    fn a_target_that_cannot_be_read_is_an_error_and_not_the_window_on_top() {
        for bad in [json!({"window_id": "the form"}), json!({"window_id": 1.5}), json!({"pid": -4}), json!({"pid": [5]}), json!({"title_contains": 2027}), json!({"class_contains": ["Edit"]}), json!({"app": 1}), json!({"app_id": {}})] {
            let mut flat = bad.clone();
            flat["action"] = json!("close_window");
            assert!(window_match(&flat).is_err(), "{flat}");
            assert!(window_match(&json!({"action": "close_window", "window": bad})).is_err(), "nested {bad}");
        }
        for bad in [json!({"titel": "Budget"}), json!(["Budget"]), json!(7), json!(" ")] {
            assert!(window_match(&json!({"action": "close_window", "window": bad})).is_err(), "{bad}");
        }
        let both = window_match(&json!({"action": "key", "app": "flat", "window": {"app_id": "nested", "app": null}})).unwrap();
        assert_eq!(both.app.as_deref(), Some("nested"));
        for none in [json!({"action": "close_window"}), json!({"action": "close_window", "window": null, "title_contains": null}), json!({"action": "close_window", "window": {"pid": null}})] {
            assert!(window_match(&none).unwrap().is_empty(), "{none}");
        }
    }

    #[test]
    fn a_field_that_no_one_reads_is_refused_by_name() {
        for (step, field) in [
            (json!({"action": "close_window", "title": "Options"}), "title"),
            (json!({"action": "Click", "x": 1, "y": 2, "modifiers": "ctrl"}), "modifiers"),
            (json!({"action": "run_app", "command": "a.exe", "dry_run": true}), "dry_run"),
            (json!({"action": "wait", "seconds": 5}), "seconds"),
            (json!({"action": "active_window", "app": "form"}), "app"),
        ] {
            let e = check_fields(&step).unwrap_err().to_string();
            assert!(e.contains(&format!("no field {field:?}; it takes ")), "{e}");
        }
        for step in [
            json!({"action": "close_window", "title": null, "window": "Options", "optional": true, "unless_window": "Saving"}),
            json!({"action": "drag", "x1": 1, "y1": 2, "x2": 3, "y2": 4, "app_id": "form"}),
            json!({"action": "keys", "keys": "ctrl+v", "method": "chars", "class_contains": "Notepad"}),
            json!({"action": "browser_click", "text": "Buy", "class_contains": "Chrome_WidgetWin_1"}),
        ] {
            assert!(check_fields(&step).is_ok(), "{step}");
        }
    }

    #[test]
    fn every_step_in_the_guides_passes() {
        let mut n = 0;
        for text in [include_str!("../README.md"), include_str!("../skills/agent-workspace-windows/SKILL.md"), include_str!("server.rs")] {
            for (at, _) in text.match_indices("{\"action\":") {
                let Some(Ok(step)) = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>().next() else { continue };
                let action = s(&step, "action").unwrap();
                if action.starts_with('<') {
                    continue; // a placeholder
                }
                assert!(fields_of(action).is_some(), "{step}");
                check_fields(&step).unwrap();
                n += 1;
            }
        }
        assert!(n > 15, "only {n} steps found");
    }

    /// A step that a tool runs is logged, and recipe_save takes it from there.
    #[test]
    fn every_tool_makes_a_step_that_a_recipe_takes() {
        use crate::server::*;
        use schemars::schema_for;
        for (action, tool, not_in_the_step) in [
            ("browser_open", schema_for!(OpenBrowserParams), &["id"][..]),
            ("browser_navigate", schema_for!(BrowserNavigateParams), &["id"]),
            ("browser_click", schema_for!(BrowserClickParams), &["id"]),
            ("browser_type", schema_for!(BrowserTypeParams), &["id"]),
            ("run_app", schema_for!(RunAppParams), &["id", "dry_run"]),
            ("run_in_terminal", schema_for!(RunInTerminalParams), &["id", "dry_run", "wait_window", "window_timeout_ms", "timeout_ms"]),
            ("terminal_input", schema_for!(TerminalInputParams), &["id"]),
        ] {
            let tool = serde_json::to_value(tool).unwrap();
            let fields: Vec<&String> = tool["properties"].as_object().unwrap().keys().filter(|k| !not_in_the_step.contains(&k.as_str())).collect();
            let own = fields_of(action).unwrap();
            assert!(!fields.is_empty() && fields.iter().all(|k| own.contains(&k.as_str())), "{action}: {fields:?} are not all in {own:?}");
        }
    }

    #[test]
    fn a_negative_number_does_not_go_on_for_ever() {
        use crate::testkit::{within, Window, Workspace};
        let ws = Workspace::start("negative");
        let window = Window::open(&ws.desktop(), "Stays", true);
        let mut stuck = vec![];
        let steps = |ms: i64| {
            [
                json!({"action": "wait_window", "title_contains": "no such window", "timeout_ms": ms}),
                json!({"action": "wait_window_gone", "window_id": window.hwnd as i64, "timeout_ms": ms}),
                json!({"action": "ui_wait", "window_id": window.hwnd as i64, "name": "no such button", "timeout_ms": ms}),
            ]
        };
        for step in steps(0).into_iter().chain(steps(-1)).chain([json!({"action": "key", "key": "a", "window_id": window.hwnd as i64, "repeat": -1})]) {
            let (id, name, s) = (ws.id.clone(), ws.desktop(), step.clone());
            match within(Duration::from_secs(15), move || win::on_desktop(&name, move || run(&id, &s, &mut Ctx::default(), &Permissions::default())).unwrap().is_err()) {
                Some(failed) => assert!(failed, "{step}"),
                None => stuck.push(step.to_string()),
            }
        }
        if !stuck.is_empty() {
            std::mem::forget(window); // it still gets keys, and would never end
            panic!("no end after 15 s: {stuck:?}");
        }
        assert_eq!((timeout_ms(&json!({"timeout_ms": -1}), 5), timeout_ms(&json!({"timeout_ms": "70"}), 5), timeout_ms(&json!({}), 5)), (0, 70, 5));
    }

    #[test]
    fn a_repeat_that_no_program_can_take_is_refused() {
        for (n, reads) in [(json!(1), Some(1)), (json!("3"), Some(3)), (json!(4000), Some(4000)), (Value::Null, Some(1)), (json!(0), None), (json!(4001), None), (json!(4_294_967_295u32), None), (json!(1.5), None)] {
            assert_eq!(repeat_of(&json!({"action": "key", "key": "down", "repeat": n})).ok(), reads, "repeat {n}");
        }
    }

    #[test]
    fn a_run_of_letters_does_not_pass_over_repeat_or_modifiers() {
        for (step, fine) in [
            (json!({"action": "keys", "keys": "VG"}), true),
            (json!({"action": "keys", "keys": "VG", "repeat": 1, "modifiers": []}), true),
            (json!({"action": "keys", "keys": "VG", "repeat": 2}), false),
            (json!({"action": "keys", "keys": "VG", "repeat": -1}), false),
            (json!({"action": "keys", "keys": "s", "modifiers": ["ctrl"]}), false),
        ] {
            assert_eq!(plain_run(&step).is_ok(), fine, "{step}");
            assert_eq!(check_values(&step).is_ok(), fine, "{step}");
        }
        assert!(check_values(&json!({"action": "keys", "keys": "ctrl+z", "repeat": 3})).is_ok());
    }

    #[test]
    fn a_misspelt_app_is_an_error_and_no_window_is_touched() {
        use crate::testkit::{app, within, Window, Workspace};
        let ws = Workspace::start("misspelt");
        ws.set_apps(vec![app("app-1", "form", std::process::id())]);
        let window = Window::open(&ws.desktop(), "Form", true);
        let act = |step: Value| {
            let (id, name) = (ws.id.clone(), ws.desktop());
            within(Duration::from_secs(5), move || win::on_desktop(&name, move || run(&id, &step, &mut Ctx::default(), &Permissions::default())).unwrap())
        };
        for action in ["close_window", "minimize_window", "wait_window", "wait_window_gone", "wait_ready", "screenshot"] {
            let r = act(json!({"action": action, "app": "from"})).unwrap_or_else(|| panic!("{action} waits for the windows of an app that nobody started"));
            assert!(r.as_ref().is_err_and(|e| e.to_string().contains("no app \"from\"")), "{action}: {r:?}");
            assert!(win::is_window(window.handle()), "{action} closed the window on top");
        }
        assert_eq!(act(json!({"action": "wait_window", "app": "form"})).unwrap().unwrap()["window"]["window_id"], window.hwnd as i64);
    }

    #[test]
    fn a_closed_window_is_logged_as_that_of_its_own_app() {
        use crate::testkit::{app, Workspace};
        let ws = Workspace::start("closed");
        ws.set_apps(vec![app("app-1", "one", 100), app("app-2", "two", 200)]);
        let mut ctx = Ctx { named_windows: vec![win::WinInfo { pid: 100, ..w(1, "One", "One") }, win::WinInfo { pid: 200, ..w(2, "Two", "Two") }], ..Default::default() };
        let mut named = |app: &str| session_named_window(&ws.id, &json!({"action": "wait_window_gone", "app": app}), &mut ctx).map(|(w, _)| w.title);
        assert_eq!((named("app-1").as_deref(), named("app-2").as_deref(), named("app-3")), (Some("One"), Some("Two"), None));
    }

    #[test]
    fn a_plus_between_letters_is_no_chord() {
        for (keys, yes) in [("ctrl+w", true), ("ctrl+shift+s", true), ("1+2", false), ("a+b", false), ("+", false), ("VG", false), ("ctrl+/", false)] {
            assert_eq!(is_chord(keys), yes, "{keys}");
        }
    }

    #[test]
    fn only_program_chords_leave_a_field() {
        let ctrl = win::vk("ctrl").unwrap();
        for (key, mods, leaves) in [("s", vec![ctrl], true), ("o", vec![ctrl], true), ("f7", vec![], true), ("z", vec![ctrl], false), ("a", vec![ctrl], false), ("enter", vec![], false), ("delete", vec![], false), ("f", vec![], false)] {
            assert_eq!(program_chord(key, &mods), leaves, "{key}");
        }
    }

    #[test]
    fn a_step_on_a_program_that_hangs_ends_and_claims_nothing() {
        use crate::testkit::{within, HungProgram, Workspace};
        let ws = Workspace::start("hangsteps");
        let (_program, window) = HungProgram::start(&ws.desktop(), "Form.EDIT.1");
        for step in [json!({"action": "click", "x": 5, "y": 5}), json!({"action": "scroll", "x": 5, "y": 5}), json!({"action": "type", "text": "x"}), json!({"action": "ui_read", "name": "x"}), json!({"action": "paste", "text": "x"}), json!({"action": "key", "key": "ctrl+x"}), json!({"action": "key", "key": "ctrl+c"})] {
            let (id, name, mut s) = (ws.id.clone(), ws.desktop(), step.clone());
            s["window_id"] = json!(window);
            let r = within(Duration::from_secs(12), move || win::on_desktop(&name, move || run(&id, &s, &mut Ctx::default(), &Permissions::default())).unwrap());
            assert!(r.as_ref().is_some_and(|r| r.as_ref().is_err_and(|e| e.to_string().contains("does not answer"))), "{step}: {r:?}");
        }
    }

    #[test]
    fn a_click_in_a_named_window_does_not_land_in_the_one_above_it() {
        use crate::testkit::{HungProgram, Window, Workspace};
        let ws = Workspace::start("covered");
        let window = Window::open(&ws.desktop(), "Below", true);
        let (_other, above) = HungProgram::with(&ws.desktop(), "Above", true);
        let step = |window: i64, x: i32| {
            let (id, s) = (ws.id.clone(), json!({"action": "click", "x": x, "y": 40, "window_id": window}));
            win::on_desktop(&ws.desktop(), move || run(&id, &s, &mut Ctx::default(), &Permissions::default())).unwrap()
        };
        let r = step(above, 40).unwrap();
        assert_eq!(r["target_class"], "Above", "{r}");
        let r = step(window.hwnd as i64, 40).unwrap();
        assert_eq!(r["target_class"], "Below", "{r}");
        let e = step(window.hwnd as i64, 900).unwrap_err().to_string();
        assert!(e.contains("outside") && e.contains("300 x 200"), "{e}");
        let id = ws.id.clone();
        let gone = move || run(&id, &json!({"action": "wait_window_gone", "class_contains": "Below", "timeout_ms": 1}), &mut Ctx::default(), &Permissions::default());
        let e = win::on_desktop(&ws.desktop(), gone).unwrap().unwrap_err().to_string();
        assert!(e.contains("still there") && e.contains(r#""Above""#), "{e}");
    }

    #[test]
    fn typed_text_stays_out_of_the_log_also_in_an_error() {
        use crate::testkit::{value, Browser, Folder, Workspace};
        const TEXT: &str = r#"4111 "1111""#;
        // The page's own words for what went wrong.
        let b = Browser::start(|_, p| match p["expression"].as_str().unwrap_or("") {
            js if js.contains("takes no text") => json!({"exceptionDetails": {"exception": {"description": format!("Error: no {TEXT} here, nor {}", json!(TEXT))}}}),
            js if js.contains("match_kind") => value(json!({"match_kind": "selector", "tag_name": "select", "x": 5, "y": 5, "origin": 1.0})),
            _ => value(json!("x")),
        });
        let dir = Folder::new("textinerror");
        let ws = Workspace::on_paper("textinerror", false, vec![b.app("app-1", 4, &dir.0)]);
        let step = json!({"action": "browser_type", "selector": "#c", "text": TEXT});
        let e = run_logged(&ws.id, &step, &mut Ctx::default(), &Permissions::default()).unwrap_err().to_string();
        assert!(e.contains(TEXT), "the agent sees what the page says: {e}");
        let log = ws::events(&ws.id, 0, 10).unwrap();
        let error = log.last().unwrap()["detail"]["error"].as_str().unwrap();
        assert!(error.contains("no (the text) here") && !error.contains("4111"), "{error}");
        let keys = check_values(&json!({"action": "keys", "keys": "hunter", "repeat": 2})).unwrap_err().to_string();
        assert!(!keys.contains("hunter"), "{keys}");
    }

    /// Run steps on a window that a test program of its own shows, and hand on what they say.
    fn search_in(test: &str, class: &'static str, title: &'static str, buttons: i32, f: impl FnOnce(&dyn Fn(Value) -> (Result<Value>, Duration), HWND) + Send + 'static) {
        use crate::testkit::{alone, on_wine, Window, Workspace};
        if on_wine() {
            println!("skipped: Wine's UI Automation cannot search or walk");
            return;
        }
        if !alone(&format!("actions::tests::{test}")) {
            return;
        }
        let ws = Workspace::start("search");
        let window = Window::with(&ws.desktop(), class, true, move |h| {
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(h, win::wide(title).as_ptr()) };
            crate::testkit::buttons(h, buttons);
        });
        let (id, owner) = (ws.id.clone(), window.hwnd as i64);
        win::on_desktop(&ws.desktop(), move || {
            let go = |mut s: Value| {
                s["window_id"] = json!(owner);
                let t0 = Instant::now();
                let r = run(&id, &s, &mut Ctx::default(), &Permissions::default());
                println!("{s}: {} ms, {r:?}", t0.elapsed().as_millis());
                (r, t0.elapsed())
            };
            f(&go, win::hwnd(owner));
        })
        .unwrap();
    }

    #[test]
    fn a_search_in_revit_does_not_wait_for_its_other_work() {
        search_in("a_search_in_revit_does_not_wait_for_its_other_work", crate::testkit::WPF, "Autodesk Revit 2027 - test", 200, |go, h| {
            let (r, took) = go(json!({"action": "ui_find", "name": "Button 199"}));
            let r = r.unwrap();
            assert_eq!((r["total"].as_u64(), r["matches"][0]["automation_id"].as_str()), (Some(1), Some("1199")), "{r}");
            assert!(took < Duration::from_secs(4), "{took:?}");
            // The menu that made it quick is not part of the window.
            let menus = go(json!({"action": "ui_find", "control_type": "MenuItem"})).0.unwrap();
            assert!(menus["total"].as_u64().unwrap() <= 1, "{menus}");
            assert!(!win::in_menu(h), "the menu is still open");
            let (r, took) = go(json!({"action": "ui_invoke", "control_type": "Button", "name_contains": "down"}));
            r.unwrap();
            assert!(took < Duration::from_secs(4), "{took:?}");
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(crate::testkit::PRESSED.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(!win::in_menu(h), "the menu is still open");
            // Its answer is there before the dialog is.
            let r = go(json!({"action": "ui_invoke", "name": "Load"})).0.unwrap();
            assert_eq!(r["dialog"], "Really?", "{r}");
        });
    }

    #[test]
    fn a_search_that_takes_too_long_ends_and_presses_nothing() {
        search_in("a_search_that_takes_too_long_ends_and_presses_nothing", "Slow", "Slow", 200, |go, h| {
            for step in [json!({"action": "ui_invoke", "name": "Deep down"}), json!({"action": "ui_find", "control_type": "ComboBox"})] {
                let (r, took) = go(step);
                let e = r.unwrap_err().to_string();
                assert!(e.contains("nothing was pressed") && !e.contains("no element matches"), "{e}");
                assert!(took < uia::SEARCH + Duration::from_secs(4), "{took:?}");
            }
            // Nor is it pressed later, when the program has caught up.
            std::thread::sleep(Duration::from_secs(5));
            assert!(win::answers(h));
            assert_eq!(crate::testkit::PRESSED.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn a_wait_for_a_control_ends_near_its_own_time() {
        search_in("a_wait_for_a_control_ends_near_its_own_time", "Slow", "Slow", 200, |go, _| {
            for timeout in [500, 2500] {
                let (r, took) = go(json!({"action": "ui_wait", "control_type": "ComboBox", "timeout_ms": timeout}));
                let e = r.unwrap_err().to_string();
                assert!(e.contains(&format!("did not appear within {timeout} ms")), "{e}");
                // The least a search gets, and what it needs to end.
                assert!(took < Duration::from_millis(timeout) + Duration::from_secs(3), "{took:?}");
            }
        });
    }

    #[test]
    fn a_control_is_not_called_missing_when_the_window_does_not_show_its_own() {
        // Without what WPF answers itself, as when its program is busy.
        search_in("a_control_is_not_called_missing_when_the_window_does_not_show_its_own", "HwndWrapper[Busy.exe;;1]", "Busy", 1, |go, _| {
            // One that shows no more and has nothing to do will not show it later.
            let e = go(json!({"action": "ui_find", "name": "Not here"})).0.unwrap_err().to_string();
            assert!(e.contains("cannot be read") && !e.contains("busy"), "{e}");
            std::thread::spawn(|| loop {
                std::hint::spin_loop();
            });
            for action in ["ui_find", "ui_invoke"] {
                let e = go(json!({"action": action, "name": "Not here"})).0.unwrap_err().to_string();
                assert!(e.contains("is busy") && !e.contains("no element matches"), "{e}");
            }
            let e = go(json!({"action": "ui_wait", "name": "Not here", "timeout_ms": 1000})).0.unwrap_err().to_string();
            assert!(e.contains("did not appear within 1000 ms") && e.contains("busy"), "{e}");
        });
    }

    #[test]
    fn no_step_reaches_a_window_that_a_dialog_holds() {
        use crate::testkit::{Window, Workspace, PRESSED};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
        let ws = Workspace::start("held");
        let window = Window::open(&ws.desktop(), "Holds", true);
        let (id, owner) = (ws.id.clone(), window.hwnd as i64);
        win::on_desktop(&ws.desktop(), move || {
            let go = |s: Value, last: Option<i64>| run(&id, &s, &mut Ctx { last_window: last, ..Default::default() }, &Permissions::default());
            let (h, soon) = (win::hwnd(owner), || std::thread::sleep(Duration::from_millis(200)));
            let part = |class: &str| win::children(h).into_iter().find(|c| win::class(*c).eq_ignore_ascii_case(class)).unwrap();
            let (button, field) = (part("BUTTON"), part("EDIT"));
            let dialog = win::dialog_of(h).expect("no dialog");
            let answer = win::children(dialog)[0];
            let r = win::rect(button);
            let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            let mut steps = vec![
                json!({"action": "click", "x": x, "y": y}),
                json!({"action": "scroll", "x": x, "y": y}),
                json!({"action": "key", "key": "a", "window_id": owner}),
                json!({"action": "keys", "keys": "ab", "window_id": owner}),
                json!({"action": "type", "text": "new", "window_id": owner}),
                json!({"action": "set_text", "text": "new", "window_id": owner}),
                json!({"action": "paste", "text": "new", "window_id": owner}),
                json!({"action": "key", "key": "ctrl+x", "window_id": owner}),
            ];
            if crate::testkit::on_wine() {
                println!("skipped: ui_set_value, as Wine's UI Automation finds no control");
            } else {
                steps.push(json!({"action": "ui_set_value", "automation_id": "8", "value": "new", "window_id": owner}));
            }
            let mut wrong = vec![];
            for step in steps {
                let r = go(step.clone(), None);
                soon();
                if !r.as_ref().is_err_and(|e| e.to_string().contains(r#"its dialog "Really?" is open"#)) {
                    wrong.push(format!("{step} answered {r:?}"));
                }
            }
            let state = || (PRESSED.load(std::sync::atomic::Ordering::SeqCst), win::get_text(field), win::get_text(answer));
            assert_eq!((wrong, state()), (vec![], (0, "old".into(), String::new())));

            // Keys that name no window go where a user's would.
            win::focus_control(answer);
            go(json!({"action": "type", "text": "yes"}), Some(owner)).unwrap();
            soon();
            assert_eq!(state(), (0, "old".into(), "yes".into()));

            unsafe { (EnableWindow(h, 1), EnableWindow(field, 0)) };
            if !crate::testkit::on_wine() {
                let e = go(json!({"action": "ui_set_value", "automation_id": "8", "value": "new", "window_id": owner}), None).unwrap_err().to_string();
                assert!(e.contains("switched off"), "{e}");
            }
            go(json!({"action": "click", "x": x, "y": y}), None).unwrap();
            soon();
            assert_eq!(state(), (1, "old".into(), "yes".into()), "the same click works once the window is free");

            // Both windows have one thread, and the other one has its keyboard.
            unsafe { EnableWindow(field, 1) };
            for step in [json!({"action": "type", "text": "n", "window_id": owner}), json!({"action": "paste", "text": "n", "window_id": owner})] {
                win::focus_control(answer);
                run(&id, &step, &mut Ctx { last_control: Some(field as isize as i64), ..Default::default() }, &Permissions::default()).unwrap();
                soon();
            }
            assert_eq!((win::get_text(field).matches('n').count(), win::get_text(answer)), (2, "yes".into()), "the text went to the window that has the keyboard, not to the one named");
        })
        .unwrap();
    }

    #[test]
    fn keys_for_a_window_at_work_do_not_go_to_another_window_of_its_program() {
        use crate::testkit::{Window, Workspace};
        let ws = Workspace::start("atwork");
        // Both of this program; the second has a title bar and is no dialog of the first.
        let (busy, other) = (Window::open(&ws.desktop(), "Busy", true), Window::open(&ws.desktop(), "Menus", true));
        let (id, busy, other) = (ws.id.clone(), busy.hwnd as i64, (other.hwnd as i64, other, busy));
        win::on_desktop(&ws.desktop(), move || {
            unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(win::hwnd(busy), 0) };
            assert_eq!(win::dialog_of(win::hwnd(busy)), None);
            let go = |s: Value| run(&id, &s, &mut Ctx { last_window: Some(busy), ..Default::default() }, &Permissions::default());
            for step in [json!({"action": "key", "key": "a"}), json!({"action": "keys", "keys": "ab"}), json!({"action": "type", "text": "x"}), json!({"action": "set_text", "text": "x"}), json!({"action": "paste", "text": "x"})] {
                let r = go(step.clone());
                assert!(r.as_ref().is_err_and(|e| e.to_string().contains("its program is at work")), "{step} answered {r:?}");
            }
            go(json!({"action": "key", "key": "a", "window_id": other.0})).unwrap();
            // One that is done in a moment gets the keys then.
            for step in [json!({"action": "type", "text": "x"}), json!({"action": "paste", "text": "x"})] {
                let done = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(win::hwnd(busy), 1) };
                });
                go(step).unwrap();
                done.join().unwrap();
                unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(win::hwnd(busy), 0) };
            }
        })
        .unwrap();
    }

    /// Panes of one thread, as the windows of a program are, and what to do with them.
    fn with_panes(name: &str, open: impl FnOnce() -> Vec<isize> + Send + 'static, f: impl FnOnce(String, Vec<HWND>) + Send + 'static) {
        use crate::testkit::{Window, Workspace};
        let ws = Workspace::start(name);
        let (tx, panes) = std::sync::mpsc::channel();
        let _thread = Window::with(&ws.desktop(), "Behind", true, move |_| tx.send(open()).unwrap());
        let (id, panes) = (ws.id.clone(), panes.recv().unwrap());
        win::on_desktop(&ws.desktop(), move || {
            let panes: Vec<HWND> = panes.into_iter().map(|h| h as HWND).collect();
            settled(panes[0]);
            f(id, panes)
        })
        .unwrap();
    }

    /// New windows take the keyboard one after the other, once their thread gets to it. Wait until it
    /// stays where it is.
    fn settled(h: HWND) {
        let (mut same, mut had) = (0, None);
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(50));
            let has = win::focused(h);
            same = if has.is_some() && has == had { same + 1 } else { 0 };
            had = has;
            if same == 10 {
                break;
            }
        }
    }

    fn switch(h: HWND, on: bool) {
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(h, on as i32) };
    }

    /// Do it to a window a moment from now, while a step waits.
    fn soon(h: HWND, f: impl FnOnce(HWND) + Send + 'static) -> std::thread::JoinHandle<()> {
        let h = h as isize;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            f(h as HWND)
        })
    }

    fn field(h: HWND) -> HWND {
        win::children(h)[0]
    }

    /// The text of the panes' fields, once what was posted has arrived.
    fn texts(panes: &[HWND]) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(200));
        panes.iter().map(|h| win::get_text(field(*h))).collect()
    }

    #[test]
    fn a_dialog_is_found_from_every_window_that_it_holds() {
        use crate::testkit::pane;
        let open = || {
            let main = pane("Main", (10, 10), 0, true);
            vec![main, pane("Palette", (10, 150), main, true), pane("Question", (10, 300), main, true)]
        };
        with_panes("sibling", open, |id, p| {
            let go = |s: Value| run(&id, &s, &mut Ctx { last_window: Some(p[1] as i64), ..Default::default() }, &Permissions::default());
            p[..2].iter().for_each(|h| switch(*h, false));
            assert_eq!((win::dialog_of(p[0]), win::dialog_of(p[1])), (Some(p[2]), Some(p[2])));
            win::focus_control(field(p[2]));
            // The step before was in the palette.
            go(json!({"action": "type", "text": "x"})).unwrap();
            let t0 = Instant::now();
            for step in [json!({"action": "key", "key": "a", "window_id": p[1] as i64}), json!({"action": "click", "x": 50, "y": 200})] {
                let e = go(step.clone()).unwrap_err().to_string();
                assert!(e.contains(r#"its dialog "Question" is open"#), "{step}: {e}");
            }
            assert!(t0.elapsed() < FREE, "it waited for a dialog that only the user can answer");
            let t = texts(&p);
            assert_eq!((&t[0], &t[1], t[2].len()), (&"Main".to_string(), &"Palette".to_string(), 9), "{t:?}");
            // A palette that its main window does not hold off waits for nothing in the other one.
            switch(p[0], true);
            assert_eq!(win::dialog_of(p[1]), None);
        });
        with_panes("noowner", || vec![pane("Main", (10, 10), 0, true), pane("Alone", (10, 150), 0, true), pane("Other", (10, 300), 0, true)], |_, p| {
            switch(p[0], false);
            assert_eq!(win::dialog_of(p[0]), None, "two windows are open, so neither looks like a dialog");
            switch(p[2], false);
            assert_eq!(win::dialog_of(p[0]), Some(p[1]));
        });
        if crate::testkit::on_wine() {
            println!("skipped: Wine does not know which popup of a window is switched on");
            return;
        }
        let open = || {
            let main = pane("Main", (10, 10), 0, true);
            vec![main, pane("Bare", (10, 150), main, false)]
        };
        with_panes("bare", open, |_, p| {
            switch(p[0], false);
            assert_eq!(win::dialog_of(p[0]), Some(p[1]), "a dialog without a title bar may look like a menu");
        });
    }

    #[test]
    fn a_wait_ends_with_the_window_and_what_was_chosen_is_looked_at_again() {
        use crate::testkit::{on_wine, pane, Window};
        let open = || ["One", "Two", "Three"].iter().enumerate().map(|(i, t)| pane(t, (10, 10 + 150 * i as i32), 0, true)).collect();
        with_panes("closes", open, |id, p| {
            let go = |s: Value| run(&id, &s, &mut Ctx::default(), &Permissions::default());
            // Cut, for a window that is switched off while the other has the keyboard and a selection.
            let (one, two) = (p[0] as i64, p[1] as i64);
            let select = |h: HWND| unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(field(h), 0x00B1, 0, -1) };
            p.iter().for_each(|h| assert_eq!(select(*h), 1));
            win::focus_control(field(p[1]));
            switch(p[0], false);
            let back = soon(p[0], |h| switch(h, true));
            let clicked = Some(field(p[0]) as i64);
            let r = run(&id, &json!({"action": "key", "key": "ctrl+x", "window_id": one}), &mut Ctx { last_control: clicked, ..Default::default() }, &Permissions::default());
            back.join().unwrap();
            assert_eq!(texts(&p)[..2], ["", "Two"], "{r:?}");

            // Stopped by the user while the step waits: nothing is sent afterwards.
            p.iter().for_each(|h| switch(*h, false));
            let ws = id.clone();
            let back = soon(p[1], move |h| {
                let mut m = ws::load(&ws).unwrap();
                m.stopped = true;
                ws::save(&m).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                switch(h, true)
            });
            let e = go(json!({"action": "type", "text": "late", "window_id": two})).unwrap_err().to_string();
            back.join().unwrap();
            assert!(e.contains("nothing was done: ") && e.contains("stopped"), "{e}");
            assert_eq!(texts(&p)[1], "Two");
            let mut m = ws::load(&id).unwrap();
            m.stopped = false;
            ws::save(&m).unwrap();

            // Another window comes over the place of the click.
            let (ws, r) = (ws::load(&id).unwrap().desktop, win::rect(p[1]));
            switch(p[1], false);
            let back = soon(p[1], move |h| {
                let over = Window::with(&ws, "Result", true, move |_| assert!(win::raise(pane("Result", (r.left, r.top), 0, true) as HWND)));
                switch(h, true);
                std::thread::sleep(Duration::from_millis(400));
                drop(over);
            });
            let e = go(json!({"action": "click", "x": r.left + 50, "y": r.top + 70})).map(|r| r.to_string()).unwrap_or_else(|e| e.to_string());
            back.join().unwrap();
            assert!(e.contains("came over"), "{e}");

            // The window closes: the step says so, and does not wait for the rest of the time.
            switch(p[1], false);
            let (t0, back) = (Instant::now(), soon(p[1], |h| assert!(win::close_window(h))));
            let e = go(json!({"action": "type", "text": "x", "window_id": two})).unwrap_err().to_string();
            back.join().unwrap();
            assert!(e.contains(r#""Two" closed"#) && t0.elapsed() < FREE, "after {:?}: {e}", t0.elapsed());
        });
        // A name that no control has, with a dialog open and the program's bars switched off.
        let open = || {
            let main = pane("Main", (10, 10), 0, true);
            let bars = (0..6).map(|i| pane("Bar", (300, 10 + 80 * i), 0, false));
            [main].into_iter().chain(bars).chain([pane("Question", (10, 300), main, true)]).collect()
        };
        with_panes("bars", open, |id, p| {
            p[..7].iter().for_each(|h| switch(*h, false));
            let t0 = Instant::now();
            let e = run(&id, &json!({"action": "ui_invoke", "name": "Okay", "title_contains": "Question"}), &mut Ctx::default(), &Permissions::default()).unwrap_err().to_string();
            assert!(on_wine() || e.contains("no element matches"), "{e}");
            assert!(t0.elapsed() < FREE * 4, "it waited for each bar: {:?}", t0.elapsed());
        });
    }

    /// Every sequence that reviews of this choice came up with. The windows are listed top first,
    /// and "0.6.3" says what that version did where it was something else: it took the window on
    /// top, and the text went to whatever had the keyboard in the thread of that window.
    #[test]
    fn keys_and_text_go_to_the_window_that_is_meant() {
        use Choice::*;
        // The windows of the sequences. A is another document or program, W a window that only shows
        // progress, B a box without a title bar, X a window that does not fit.
        const MAIN: i64 = 1;
        const PALETTE: i64 = 2;
        const DIALOG: i64 = 3;
        const A: i64 = 4;
        const W: i64 = 5;
        const B: i64 = 6;
        const X: i64 = 7;
        let on = |window, thread| Fit { window, thread, enabled: true, aside: false, dialog: None };
        let off = |window, thread, dialog| Fit { enabled: false, dialog, ..on(window, thread) };
        let aside = |window, thread| Fit { aside: true, ..on(window, thread) };
        let has = |thread, window| Keyboard { thread, windows: vec![window], captioned: true };
        let nobody: Option<i64> = None;
        let rows = vec![
            // Second review, 1: a palette is switched off with its main window. The main window owns the dialog.
            ("palette used last, dialog open", vec![on(DIALOG, 1), off(PALETTE, 1, Some(DIALOG)), off(MAIN, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(PALETTE), nobody, This(DIALOG)),
            // 0.6.3: into the dialog, without a word.
            ("palette named, dialog open", vec![off(PALETTE, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(PALETTE), nobody, Held(PALETTE, DIALOG)),
            // 0.6.3: into the dialog, without a word.
            ("main window named, dialog without an owner", vec![off(MAIN, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(MAIN), nobody, Held(MAIN, DIALOG)),
            ("dialog without a title bar", vec![aside(DIALOG, 1), off(MAIN, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(MAIN), nobody, This(DIALOG)),
            // Second review, 4: a palette always lies above its main window.
            ("field of the main window clicked, palette above", vec![on(PALETTE, 1), on(MAIN, 1)], vec![has(1, MAIN)], Some(MAIN), nobody, This(MAIN)),
            ("the same in a new session", vec![on(PALETTE, 1), on(MAIN, 1)], vec![has(1, MAIN)], None, nobody, This(MAIN)),
            ("palette clicked", vec![on(PALETTE, 1), on(MAIN, 1)], vec![has(1, PALETTE)], Some(PALETTE), nobody, This(PALETTE)),
            // Second review, 5: 0.6.3 cut the selection in X.
            ("cut, named window at work, keyboard elsewhere", vec![off(MAIN, 1, None)], vec![has(1, X)], Some(X), nobody, Wait(MAIN)),
            ("cut, after the wait", vec![on(MAIN, 1)], vec![has(1, X)], Some(X), Some(MAIN), This(MAIN)),
            // Third review, B: the main window switches off only itself while it works.
            // 0.6.3: into the field of the main window, although that is switched off.
            ("at work, toolbox of another main window open", vec![on(PALETTE, 1), on(A, 1), off(MAIN, 1, None)], vec![has(1, MAIN)], Some(MAIN), nobody, Wait(MAIN)),
            ("the same in a new session", vec![on(PALETTE, 1), on(A, 1), off(MAIN, 1, None)], vec![has(1, MAIN)], None, nobody, Wait(MAIN)),
            // 0.6.3: as above. A window that the busy one owns counts as its dialog, and is only named.
            ("at work, own toolbox open", vec![on(PALETTE, 1), off(MAIN, 1, Some(PALETTE))], vec![has(1, MAIN)], Some(MAIN), nobody, Held(MAIN, PALETTE)),
            // 0.6.3: into the palette.
            ("at work, own toolbox open, the keyboard lost", vec![on(PALETTE, 1), off(MAIN, 1, Some(PALETTE))], vec![], Some(MAIN), nobody, Held(MAIN, PALETTE)),
            // 0.6.3: into the dialog.
            ("title of main window and palette, dialog has another", vec![on(PALETTE, 1), off(MAIN, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(MAIN), nobody, Held(MAIN, DIALOG)),
            // Fourth review, E.
            ("second program started, the first used before", vec![on(A, 2), on(MAIN, 1)], vec![has(2, A), has(1, MAIN)], None, nobody, This(A)),
            ("the same when nobody noticed the start", vec![on(A, 2), on(MAIN, 1)], vec![has(2, A), has(1, MAIN)], Some(MAIN), nobody, This(A)),
            ("message box of a worker thread", vec![on(DIALOG, 2), on(MAIN, 1)], vec![has(2, DIALOG), has(1, MAIN)], Some(MAIN), nobody, This(DIALOG)),
            ("message box of a worker thread, no focus known", vec![on(DIALOG, 2), on(MAIN, 1)], vec![has(1, MAIN)], Some(MAIN), nobody, This(DIALOG)),
            // Fourth review, F. 0.6.3: into the progress window.
            ("at work, progress window on another thread", vec![on(W, 2), off(MAIN, 1, None)], vec![has(2, W)], Some(MAIN), nobody, Wait(MAIN)),
            ("the same, after the wait", vec![on(W, 2), on(MAIN, 1)], vec![has(2, W)], Some(MAIN), Some(MAIN), This(MAIN)),
            ("after the wait, not used last, with a palette", vec![on(W, 2), on(PALETTE, 1), on(MAIN, 1)], vec![has(2, W)], None, Some(MAIN), This(MAIN)),
            ("a result window came up in the thread during the wait", vec![on(A, 1), on(MAIN, 1)], vec![has(1, A)], Some(MAIN), Some(MAIN), This(A)),
            // Fourth review, the cases that were right.
            ("file dialog of the same program", vec![on(DIALOG, 1), off(MAIN, 1, Some(DIALOG))], vec![has(1, DIALOG)], Some(MAIN), nobody, This(DIALOG)),
            ("two documents of one thread", vec![on(A, 1), on(MAIN, 1)], vec![has(1, MAIN)], Some(A), nobody, This(MAIN)),
            ("window used last is closed, keyboard in the lower one", vec![on(A, 1), on(MAIN, 1)], vec![has(1, MAIN)], Some(99), nobody, This(MAIN)),
            ("window used last is closed, no keyboard", vec![on(A, 1), on(MAIN, 1)], vec![], Some(99), nobody, This(A)),
            // Further ones. 0.6.3: into X.
            ("two fit, the keyboard is in a third", vec![on(PALETTE, 1), on(MAIN, 1)], vec![has(1, X)], None, nobody, Several),
            // 0.6.3: into X.
            ("two fit, one was used last, the keyboard is in a third", vec![on(PALETTE, 1), on(MAIN, 1)], vec![has(1, X)], Some(MAIN), nobody, This(MAIN)),
            // 0.6.3: into X.
            ("one fits, the keyboard is in another", vec![on(MAIN, 1)], vec![has(1, X)], Some(X), nobody, This(MAIN)),
            // 0.6.3: into the helper, where nobody sees it.
            ("the keyboard is in a helper outside the screen", vec![on(PALETTE, 1), on(MAIN, 1), aside(W, 1)], vec![has(1, W)], Some(MAIN), nobody, This(MAIN)),
            ("the same in a new session", vec![on(PALETTE, 1), on(MAIN, 1), aside(W, 1)], vec![has(1, W)], None, nobody, Several),
            ("a drop-down of the main window has the keyboard", vec![aside(B, 1), on(PALETTE, 1), on(MAIN, 1)], vec![Keyboard { thread: 1, windows: vec![B, MAIN], captioned: true }], None, nobody, This(MAIN)),
            ("a box without a title bar and an owner has it", vec![on(PALETTE, 1), on(MAIN, 1)], vec![Keyboard { thread: 1, windows: vec![B], captioned: false }], None, nobody, This(PALETTE)),
            // 0.6.3: into the menu.
            ("a menu on top, on a thread of its own", vec![aside(B, 2), on(MAIN, 1)], vec![has(1, MAIN)], None, nobody, This(MAIN)),
            ("only a menu fits", vec![aside(B, 1)], vec![], None, nobody, This(B)),
            // As in 0.6.3, though the lower one was clicked before: a new window looks the same from
            // here. The reply names the window.
            ("two programs, the lower one was clicked", vec![on(A, 2), on(MAIN, 1)], vec![has(2, A), has(1, MAIN)], Some(MAIN), nobody, This(A)),
            ("no window fits", vec![], vec![], Some(MAIN), nobody, Nothing),
        ];
        let wrong: Vec<String> = rows.iter().filter_map(|(what, fits, keyboards, last, waited, want)| Some(choose(fits, keyboards, *last, *waited)).filter(|got| got != want).map(|got| format!("{what}: {got:?}, not {want:?}"))).collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn of_two_programs_the_one_on_top_gets_the_text_and_the_reply_names_it() {
        use crate::testkit::{pane, Window, Workspace};
        let ws = Workspace::start("threads");
        // Two windows, each with a thread and so a keyboard of its own.
        let open = |title: &'static str, y| {
            let (tx, made) = std::sync::mpsc::channel();
            let thread = Window::with(&ws.desktop(), "Behind", true, move |_| tx.send(pane(title, (10, y), 0, true)).unwrap());
            (thread, made.recv().unwrap())
        };
        let ((_one, first), (_two, second)) = (open("First - Notes", 10), open("Second - Notes", 150));
        let id = ws.id.clone();
        win::on_desktop(&ws.desktop(), move || {
            let p = [first as HWND, second as HWND];
            p.iter().for_each(|h| settled(*h));
            p.iter().for_each(|h| assert!(win::focus_control(field(*h))));
            assert!(win::raise(p[1]));
            let go = |s: Value| {
                let mut ctx = Ctx { last_window: Some(first as i64), ..Default::default() };
                run(&id, &s, &mut ctx, &Permissions::default()).map(|r| r["window"].as_str().unwrap_or("none").to_string()).unwrap_or_else(|e| e.to_string())
            };
            let window = json!({"title_contains": "notes"});
            let mut to = vec![];
            for step in [json!({"action": "type", "text": "1"}), json!({"action": "key", "key": "2"}), json!({"action": "keys", "keys": "3"}), json!({"action": "paste", "text": "4"})] {
                let mut step = step;
                step["window"] = window.clone();
                to.push(go(step));
            }
            assert_eq!(to, ["Second - Notes"; 4]);
            // The one used before is at work: it is meant, also after the wait.
            switch(p[0], false);
            let back = soon(p[0], |h| switch(h, true));
            assert_eq!(go(json!({"action": "type", "text": "5", "window": window})), "First - Notes");
            back.join().unwrap();
            // Wine takes the keyboard from a window that is switched off.
            win::focus_control(field(p[0]));
            assert_eq!(go(json!({"action": "set_text", "text": "all", "window_id": first as i64})), "First - Notes");
            assert_eq!(go(json!({"action": "type", "text": "6"})), "First - Notes");
            let t = texts(&p);
            let digits = |t: &str| t.chars().filter(char::is_ascii_digit).collect::<String>();
            // The test's windows make no letters of keys.
            assert!(["1", "4"].iter().all(|n| t[1].contains(n)) && !t[1].contains('5'), "{t:?}");
            assert_eq!((digits(&t[0]).as_str(), t[0].contains("all")), ("6", true), "{t:?}");
        })
        .unwrap();
    }

    #[test]
    fn a_launch_clears_the_window_used_last() {
        use crate::testkit::{app, Workspace};
        let ws = Workspace::on_paper("clears", false, vec![app("app-1", "one", 0)]);
        let mut ctx = Ctx::default();
        ctx.forget_after_launch(&ws.id);
        ctx.last_window = Some(5);
        let terminal = ws::App { kind: "terminal".into(), ..app("app-2", "two", 0) };
        ws.set_apps(vec![app("app-1", "one", 0), terminal.clone()]);
        ctx.forget_after_launch(&ws.id);
        assert_eq!(ctx.last_window, Some(5), "a terminal has no window");
        ws.set_apps(vec![app("app-1", "one", 0), terminal, app("app-3", "three", 0)]);
        ctx.forget_after_launch(&ws.id);
        assert_eq!(ctx.last_window, None);
        ctx.last_window = Some(6);
        ctx.forget_after_launch(&ws.id);
        assert_eq!(ctx.last_window, Some(6));
    }

    #[test]
    fn a_program_with_a_palette_open_keeps_the_keyboard_where_it_is() {
        use crate::testkit::pane;
        let open = || {
            let main = pane("House", (10, 10), 0, true);
            // The last one is parked outside the screen, as helper windows are.
            vec![main, pane("Browser - House", (10, 150), main, true), pane("Third", (10, 300), 0, true), pane("Monitor", (-9000, 0), 0, true)]
        };
        with_panes("palette", open, |id, p| {
            let go = |s: Value, last: Option<HWND>| run(&id, &s, &mut Ctx { last_window: last.map(|h| h as i64), ..Default::default() }, &Permissions::default());
            let pid = std::process::id();
            win::focus_control(field(p[0]));
            go(json!({"action": "type", "text": "1", "window": {"pid": pid}}), None).unwrap();
            go(json!({"action": "paste", "text": "2", "window": {"title_contains": "house"}}), None).unwrap();
            // The keyboard is with a window that nobody sees: the one used last is meant.
            win::focus_control(field(p[3]));
            go(json!({"action": "type", "text": "3", "window": {"pid": pid}}), Some(p[0])).unwrap();
            // It is with a window that does not fit, and two others do.
            win::focus_control(field(p[2]));
            let e = go(json!({"action": "type", "text": "4", "window": {"title_contains": "house"}}), None).unwrap_err().to_string();
            assert!(e.contains("several windows fit"), "{e}");
            // One that means a single window gets it.
            go(json!({"action": "type", "text": "5", "window": {"title_contains": "browser"}}), None).unwrap();
            // The main window has the keyboard, or was used last, and is switched off: no other gets it.
            for (focus, window) in [(p[0], json!({"pid": pid})), (p[0], json!({"title_contains": "house"})), (p[2], json!({"title_contains": "house"}))] {
                switch(p[0], true);
                win::focus_control(field(focus));
                switch(p[0], false);
                // Wine takes the keyboard from a window that is switched off.
                let has_it = win::focused(p[0]).map(win::root_of) == Some(p[0]);
                let e = go(json!({"action": "type", "text": "6", "window": window}), (!has_it).then_some(p[0])).unwrap_err().to_string();
                assert!(e.contains(r#""House" takes no input"#), "{window}: {e}");
            }
            let t = texts(&p);
            let got: Vec<String> = t.iter().map(|t| t.chars().filter(char::is_ascii_digit).collect()).collect();
            assert_eq!((got[0].len(), got[1].as_str(), got[2].as_str(), got[3].as_str()), (3, "5", "", ""), "{t:?}");
        });
        // At work for a moment, with the toolbox of another main window open: it is waited for.
        let open = || {
            let (main, other) = (pane("House", (10, 10), 0, true), pane("Garden", (10, 150), 0, true));
            vec![main, other, pane("Toolbox", (10, 300), other, true)]
        };
        with_panes("toolbox", open, |id, p| {
            win::focus_control(field(p[0]));
            switch(p[0], false);
            let back = soon(p[0], |h| switch(h, true));
            run(&id, &json!({"action": "type", "text": "7", "window": {"pid": std::process::id()}}), &mut Ctx { last_window: Some(p[0] as i64), last_control: Some(field(p[0]) as i64), ..Default::default() }, &Permissions::default()).unwrap();
            back.join().unwrap();
            let t = texts(&p);
            assert!(t[0].contains('7') && t[1..] == ["Garden", "Toolbox"], "{t:?}");
        });
    }

    #[test]
    fn a_press_that_closed_its_popup_is_not_done_again_in_the_next_window() {
        use crate::testkit::{Window, Workspace};
        let ws = Workspace::start("closedpopup");
        // What the popup answers, and whether the next window is tried after it.
        for (answer, goes_on) in [
            (anyhow!("\"Delete\" gave an error and may have been pressed all the same"), false),
            (uia::NotFound("the window is gone".into()).into(), true),
        ] {
            let (popup, main) = (Window::open(&ws.desktop(), "Popup", true), Window::open(&ws.desktop(), "Main", true));
            let (p, m) = (popup.hwnd as i64, main.hwnd as i64);
            let (mut popup, mut answer, mut tried) = (Some(popup), Some(answer), vec![]);
            let r = in_first(&[p, m], m, |h| {
                tried.push(h);
                if h == m {
                    return Ok(json!("pressed"));
                }
                drop(popup.take());
                Err(answer.take().unwrap())
            });
            assert_eq!((tried.len() == 2, r.is_ok()), (goes_on, goes_on), "{r:?}");
        }
    }

    #[test]
    fn clicks_reach_the_menus_and_the_title_bar_of_a_window() {
        use crate::testkit::{Window, Workspace, COMMAND};
        use windows_sys::Win32::UI::WindowsAndMessaging::{OBJID_CLIENT, OBJID_MENU};
        // Wine's menus know nothing of a message that picks an entry.
        if crate::testkit::on_wine() {
            println!("skipped: Wine's menus do not take MN_SELECTITEM");
            return;
        }
        let ws = Workspace::start("menus");
        let window = Window::open(&ws.desktop(), "Menus", true);
        let (id, name, main) = (ws.id.clone(), ws.desktop(), window.hwnd as i64);
        win::on_desktop(&ws.desktop(), move || {
            let click = |(x, y): (i32, i32)| run(&id, &json!({"action": "click", "x": x, "y": y}), &mut Ctx::default(), &Permissions::default());
            let middle = |h, part, i| win::entry_area(h, part, i).map(|r| ((r.left + r.right) / 2, (r.top + r.bottom) / 2)).unwrap();
            let popup = || win::list_windows(&win::open_desktop(&name).unwrap(), false).into_iter().find(|w| w.class == "#32768").map(|w| win::hwnd(w.window_id));
            // From one menu straight to the other, and an entry of that, also with the menu open that
            // hangs from the entry below.
            for (menu, below, entry, command) in [(1, None, 0, 3), (0, None, 0, 1), (1, None, 0, 3), (0, Some(2), 0, 1)] {
                click(middle(win::hwnd(main), OBJID_MENU, 0)).unwrap();
                click(middle(win::hwnd(main), OBJID_MENU, menu)).unwrap();
                let opened = popup().expect("no menu opened");
                if let Some(i) = below {
                    click(middle(opened, OBJID_CLIENT, i)).unwrap();
                    assert_ne!(popup(), Some(opened), "the menu below did not open");
                }
                click(middle(opened, OBJID_CLIENT, entry)).unwrap();
                let t0 = Instant::now();
                while COMMAND.load(std::sync::atomic::Ordering::SeqCst) != command && t0.elapsed() < Duration::from_secs(3) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(COMMAND.load(std::sync::atomic::Ordering::SeqCst), command);
            }
            click(middle(win::hwnd(main), OBJID_MENU, 0)).unwrap();
            let e = click(middle(popup().unwrap(), OBJID_CLIENT, 1)).unwrap_err().to_string();
            assert!(e.contains("greyed out"), "{e}");
            run(&id, &json!({"action": "key", "key": "escape", "window_id": main}), &mut Ctx::default(), &Permissions::default()).unwrap();
            let r = win::rect(win::hwnd(main));
            click((r.right - 20, r.top + 15)).unwrap();
            let t0 = Instant::now();
            while win::is_window(win::hwnd(main)) && t0.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!win::is_window(win::hwnd(main)), "the X did not close the window");
        })
        .unwrap();
    }

    #[test]
    fn a_step_with_an_action_that_there_is_not_is_refused() {
        for a in ACTIONS.split(", ") {
            assert!(check_fields(&json!({"action": a})).is_ok(), "{a}");
        }
        assert!(check_fields(&json!({"action": "Key", "key": "enter"})).is_ok());
        for (step, says) in [(json!({"action": "clik", "x": 1}), "no action \"clik\""), (json!({"x": 1}), "needs an \"action\""), (json!("key"), "is an object")] {
            let e = check_fields(&step).unwrap_err().to_string();
            assert!(e.contains(says), "{e}");
        }
    }

    #[test]
    fn clipboard_chords_are_recognised() {
        let ctrl = win::vk("ctrl").unwrap();
        let shift = win::vk("shift").unwrap();
        let alt = win::vk("alt").unwrap();
        assert_eq!(clipboard_chord("c", &[ctrl]), Some("copy"));
        assert_eq!(clipboard_chord("insert", &[ctrl]), Some("copy"));
        assert_eq!(clipboard_chord("x", &[ctrl]), Some("cut"));
        assert_eq!(clipboard_chord("delete", &[shift]), Some("cut"));
        assert_eq!(clipboard_chord("v", &[ctrl]), Some("paste"));
        assert_eq!(clipboard_chord("insert", &[shift]), Some("paste"));
        assert_eq!(clipboard_chord("c", &[ctrl, alt]), None);
        assert_eq!(clipboard_chord("s", &[ctrl]), None);
        assert_eq!(clipboard_chord("v", &[ctrl, shift]), None);
    }

    #[test]
    fn cut_and_paste_reach_the_browser_of_the_window() {
        use crate::testkit::{value, Browser, Folder, Window, Workspace};
        let page = || Browser::start(|method, _| if method == "Runtime.evaluate" { value(json!({"text": "x", "deleted": true})) } else { json!({}) });
        let (dir, ws) = (Folder::new("twobrowsers"), Workspace::start("twobrowsers"));
        let window = Window::open(&ws.desktop(), "Chrome_WidgetWin_1", true);
        let mut wrong = vec![];
        for place in ["newer", "older"] {
            for (what, step) in [("paste", json!({"action": "paste", "text": "x"})), ("cut", json!({"action": "key", "key": "ctrl+x"}))] {
                // The window belongs to one browser. The other has a pid without a window here.
                let (owner, other) = (page(), page());
                let (first, second) = if place == "newer" { ((&other, 4), (&owner, std::process::id())) } else { ((&owner, std::process::id()), (&other, 4)) };
                ws.set_apps(vec![first.0.app("app-1", first.1, &dir.0.join("1")), second.0.app("app-2", second.1, &dir.0.join("2"))]);
                let (id, mut step) = (ws.id.clone(), step);
                step["window_id"] = json!(window.hwnd as i64);
                let r = win::on_desktop(&ws.desktop(), move || run(&id, &step, &mut Ctx::default(), &Permissions::default())).unwrap();
                assert!(r.is_ok(), "{what} in the {place} browser: {r:?}");
                if owner.calls().is_empty() || !other.calls().is_empty() {
                    wrong.push(format!("{what} in the {place} browser went to the other one, and the reply was {}", r.unwrap()));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // A window of a browser that is not the workspace's own: nothing goes to the one that is.
        let own = page();
        ws.set_apps(vec![own.app("app-1", 4, &dir.0.join("1"))]);
        let (id, step) = (ws.id.clone(), json!({"action": "paste", "text": "x", "method": "browser", "window_id": window.hwnd as i64}));
        let r = win::on_desktop(&ws.desktop(), move || run(&id, &step, &mut Ctx::default(), &Permissions::default())).unwrap();
        assert!(r.is_err() && own.calls().is_empty(), "{r:?}");
    }
}

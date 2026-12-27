//! MCP server. Tool names follow agent-workspace-linux where the meaning is the same;
//! workspace_ui_*, workspace_batch and recipe_* are additions for Windows apps and speed.

use crate::actions::{self, Ctx};
use crate::recipes::{self, Recipe};
use crate::uia::{self, Selector};
use crate::win;
use crate::ws::{self, Shot, WindowMatch, DEFAULT_ID};
use crate::Permissions;
use base64::Engine;
use rmcp::{
    handler::server::{tool::ToolCallContext, wrapper::Parameters},
    model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock},
    schemars::JsonSchema,
    service::RequestContext,
    tool, tool_handler, tool_router, RoleServer, ServerHandler, ServiceExt,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Clone)]
pub struct Server {
    perms: Permissions,
}

// ---------------------------------------------------------------- live control

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ControlState {
    mode: String,
    reason: Option<String>,
    #[serde(default)]
    updated: u64,
    /// Nobody set this mode: the file could not be read.
    #[serde(skip)]
    unreadable: bool,
}

fn control_path() -> std::path::PathBuf {
    ws::root().join("control.json")
}

/// The live control mode: active, read_only or paused.
pub fn control_mode() -> String {
    control().mode
}

fn control() -> ControlState {
    #[cfg(test)]
    if let Some(mode) = tests::MODE.get() {
        return ControlState { mode: mode.into(), reason: None, updated: 0, unreadable: false };
    }
    let mut c = control_from(std::fs::read_to_string(control_path()));
    // It may be on its way to being replaced, or held by a virus scanner for a moment.
    for _ in 0..3 {
        if !c.unreadable {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        c = control_from(std::fs::read_to_string(control_path()));
    }
    c
}

/// Without a file nobody ever paused. One that cannot be read may hold a pause, so it counts as
/// one until the mode is set again.
fn control_from(file: std::io::Result<String>) -> ControlState {
    let read = match file {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ControlState { mode: "active".into(), reason: None, updated: 0, unreadable: false },
        Err(e) => Err(e.to_string()),
        Ok(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
    };
    read.unwrap_or_else(|e| ControlState { mode: "paused".into(), reason: Some(format!("control.json cannot be read ({e}), which counts as a pause; resuming writes it anew")), updated: 0, unreadable: true })
}

/// Why no action may run now, if live control is not active.
pub fn blocked() -> Option<String> {
    blocked_by(&control())
}

fn blocked_by(c: &ControlState) -> Option<String> {
    let why = c.reason.as_deref().unwrap_or("no reason given");
    match c.mode.as_str() {
        "active" => None,
        _ if c.unreadable => Some(why.to_string()),
        mode => Some(format!("the user set live control to {mode} ({why})")),
    }
}

pub fn set_control(mode: &str, reason: Option<String>) -> anyhow::Result<()> {
    std::fs::create_dir_all(ws::root())?;
    // In one step, so that nobody reads half a file.
    let tmp = control_path().with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&ControlState { mode: mode.into(), reason, updated: ws::now(), unreadable: false })?)?;
    std::fs::rename(tmp, control_path())?;
    Ok(())
}

// ---------------------------------------------------------------- replies

fn text(v: Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&v).unwrap_or_default())])
}

fn fail(e: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("error: {e}"))])
}

fn with_images(v: Value, shots: &[Shot], ok: bool) -> CallToolResult {
    let mut c = vec![ContentBlock::text(serde_json::to_string_pretty(&v).unwrap_or_default())];
    for s in shots {
        c.push(ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(&s.png), "image/png"));
    }
    if ok { CallToolResult::success(c) } else { CallToolResult::error(c) }
}

fn shot_meta(s: &Shot) -> Value {
    json!({"path": s.path, "width": s.width, "height": s.height, "scale": s.scale, "origin": [s.origin.0, s.origin.1], "notes": s.notes})
}

/// Fields that a client adds to every call by itself: Gemini CLI the first, n8n the others.
const ADDED_BY_CLIENTS: [&str; 4] = ["wait_for_previous", "toolCallId", "sessionId", "chatInput"];

/// Check the arguments of a call against the tool's own schema. A name that no tool field has was
/// passed over without a word, and the call did something else than it said: close_window with
/// "title" closed the window on top, and stop with "workspace_id" stopped the default workspace.
fn check_arguments(tool: &str, schema: &Map<String, Value>, args: &mut Map<String, Value>) -> Result<(), String> {
    let has = |k: &str| schema.get("properties").is_some_and(|p| p.get(k).is_some());
    // n8n passes on the fields of a chat message too, with this action.
    args.retain(|k, v| has(k) || !(ADDED_BY_CLIENTS.contains(&k.as_str()) || (k == "action" && v == "sendMessage")));
    // Names that other tools of this server have for the same thing.
    for (other, own) in [("workspace_id", "id"), ("id", "workspace_id"), ("app", "app_id"), ("app_id", "app")] {
        let same = !has(other) && has(own) && (own != "id" || tool.starts_with("workspace_") || tool.starts_with("recipe_"));
        let Some(v) = args.get(other).cloned().filter(|_| same) else { continue };
        if !v.is_null() && args.get(own).is_some_and(|x| !x.is_null() && *x != v) {
            return Err(format!("{tool}: {other} and {own} are the same field and have two values"));
        }
        args.shift_remove(other);
        // A field that is null is one that was not given.
        if !v.is_null() {
            args.insert(own.into(), v);
        }
    }
    check_object(schema, tool, schema, args)
}

fn check_object(root: &Map<String, Value>, at: &str, schema: &Map<String, Value>, args: &Map<String, Value>) -> Result<(), String> {
    let none = Map::new();
    let own = schema.get("properties").and_then(Value::as_object).unwrap_or(&none);
    // A window may be named by fields of its own or by one "window" with these fields in it.
    let window = own.contains_key("title_contains") && own.contains_key("class_contains");
    for (k, v) in args.iter().filter(|(k, v)| !v.is_null() && !(window && *k == "window")) {
        let Some(field) = own.get(k) else {
            let names: Vec<&str> = own.keys().map(String::as_str).collect();
            return Err(format!("{at} has no field {k:?}, so nothing was done; it takes {}", if names.is_empty() { "none".to_string() } else { names.join(", ") }));
        };
        check_value(root, &format!("{at}: {k}"), field, v)?;
    }
    for k in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if args.get(k).is_none_or(Value::is_null) {
            return Err(format!("{at} needs {k:?}"));
        }
    }
    Ok(())
}

fn check_value(root: &Map<String, Value>, at: &str, schema: &Value, v: &Value) -> Result<(), String> {
    let named = schema.get("$ref").and_then(Value::as_str).and_then(|r| r.strip_prefix("#/$defs/"));
    let schema = named.and_then(|n| root.get("$defs")?.get(n)).unwrap_or(schema);
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(t)) => vec![t],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect(),
        _ => return Ok(()),
    };
    let (mut fits, mut words) = (false, vec![]);
    for t in types {
        let (ok, word) = match t {
            "string" => (v.is_string(), "text"),
            "boolean" => (v.is_boolean(), "true or false"),
            "integer" => (v.is_i64() || v.is_u64(), "a whole number"),
            "number" => (v.is_number(), "a number"),
            "array" => (v.is_array(), "a list"),
            "object" => (v.is_object(), "an object"),
            _ => (true, ""),
        };
        fits |= ok;
        words.push(word);
    }
    let given: String = v.to_string().chars().take(80).collect();
    if !fits {
        let about = schema.get("description").and_then(Value::as_str).map(|d| format!(" ({})", d.lines().collect::<Vec<_>>().join(" ").trim_end_matches('.'))).unwrap_or_default();
        return Err(format!("{at} must be {}, not {given}{about}", words.join(" or ")));
    }
    if let (Some(n), Some(min)) = (v.as_f64(), schema.get("minimum").and_then(Value::as_f64)) {
        if n < min {
            return Err(format!("{at} must be at least {min}, not {given}"));
        }
    }
    if let (Some(items), Some(list)) = (schema.get("items"), v.as_array()) {
        for (i, x) in list.iter().enumerate() {
            check_value(root, &format!("{at}[{i}]"), items, x)?;
        }
    }
    match (schema.as_object().filter(|s| s.contains_key("properties")), v.as_object()) {
        (Some(s), Some(o)) => check_object(root, at, s, o),
        _ => Ok(()),
    }
}

fn id_of(id: &Option<String>) -> String {
    id.clone().unwrap_or_else(|| DEFAULT_ID.to_string())
}

pub fn doctor() -> Value {
    let (w, h) = win::screen_size();
    let input = win::input_desktop_name();
    let uia_ok = uia::on_desktop(&input, |_a| Ok(())).is_ok() || uia::on_desktop("Default", |_a| Ok(())).is_ok();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "session_id": win::session_id(),
        "interactive_session": win::session_id() != 0,
        "user_desktop": input,
        "screen": [w, h],
        "ui_automation": uia_ok,
        "state_dir": ws::root(),
        "recipe_dir": recipes::book_dir(None),
        "guides": crate::guides::list()["guides"].as_array().map(|a| a.len()).unwrap_or(0),
        "control": control().mode,
        "ready": win::session_id() != 0,
        "notes": [
            "Run this server inside the user's logged-in session (Claude Desktop does); a service or ssh session has no desktop to create workspaces in.",
            "WPF apps draw nothing on a hidden desktop unless launched with software_render=true.",
            "WPF controls ignore posted mouse input: a left click presses the control under the point instead; right clicks, double clicks and drags do not reach them.",
            "Microsoft Store apps (calc, new Notepad, Photos) open on the user's desktop; launch classic programs only."
        ]
    })
}

// ---------------------------------------------------------------- parameters

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IdOnly {
    /// Workspace id (default "default").
    pub id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartParams {
    pub id: Option<String>,
    /// Must be true: confirms that a hidden, agent-controlled desktop will be created.
    pub acknowledge_hidden_workspace: bool,
    /// Why, in a few words; shown in status and the event log.
    pub purpose: Option<String>,
    /// Workspace size in pixels; defaults to the main screen size.
    pub width: Option<i32>,
    pub height: Option<i32>,
    /// The small viewer window on the user's screen, where they watch, pause or stop. Opens by
    /// itself with a new workspace; false leaves it out, true opens it again after the user closed it.
    pub open_viewer: Option<bool>,
    /// Only after the user stopped this workspace from its window and then said to go on.
    pub user_agreed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopParams {
    pub id: Option<String>,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LaunchParams {
    pub id: Option<String>,
    /// Full path of a classic Windows program, for example C:\\Program Files\\Autodesk\\Revit LT 2027\\Revit.exe
    pub command: String,
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
    /// A name to refer to the app later.
    pub name: Option<String>,
    /// Turn on WPF software rendering just for this launch. Needed for WPF apps (Revit's ribbon) to be visible in screenshots.
    pub software_render: Option<bool>,
    /// Wait for the app's first window (ms, default 20000; 0 = do not wait).
    pub wait_window_ms: Option<u64>,
    /// Extra environment variables (the workspace's AGENT_WORKSPACE_* variables are always set).
    pub env: Option<Vec<crate::profile::EnvVar>>,
    /// Check the program against the allowlist and show the command line, without starting it.
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KillParams {
    pub id: Option<String>,
    /// app_id, name or pid.
    pub app: String,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WindowsParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub include_hidden: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShotParams {
    pub id: Option<String>,
    /// Capture one window instead of the whole workspace.
    #[serde(flatten)]
    pub window: WindowMatch,
    /// Shrink the image to this width (coordinates stay in workspace pixels; divide image coordinates by scale).
    pub max_width: Option<u32>,
    pub output_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClickParams {
    pub id: Option<String>,
    /// Workspace pixels, or pixels inside the window when a window is given.
    pub x: i32,
    pub y: i32,
    /// left (default), right or middle.
    pub button: Option<String>,
    pub double: Option<bool>,
    #[serde(flatten)]
    pub window: WindowMatch,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DragParams {
    pub id: Option<String>,
    pub x: i32,
    pub y: i32,
    pub to_x: i32,
    pub to_y: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScrollParams {
    pub id: Option<String>,
    pub x: i32,
    pub y: i32,
    /// Negative scrolls down (default -3).
    pub clicks: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KeyParams {
    pub id: Option<String>,
    /// enter, tab, esc, f1-f24, a-z, 0-9, left, delete...
    pub key: String,
    /// For example "ctrl", "ctrl+shift", "alt".
    pub modifiers: Option<String>,
    /// 1 to 4000 (default 1).
    pub repeat: Option<u32>,
    #[serde(flatten)]
    pub window: WindowMatch,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TypeParams {
    pub id: Option<String>,
    /// Any Unicode text, Hebrew included; goes to the focused control.
    pub text: String,
    #[serde(flatten)]
    pub window: WindowMatch,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WindowActionParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UiTreeParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    /// Default 6.
    pub max_depth: Option<usize>,
    /// Default 400.
    pub max_nodes: Option<usize>,
    /// Only buttons, fields, menu and tab items and similar (default true).
    pub interactive_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UiParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    #[serde(flatten)]
    pub selector: Selector,
    /// For workspace_ui_set_value.
    pub value: Option<String>,
    /// Default 30.
    pub max_depth: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchParams {
    pub id: Option<String>,
    /// Steps run in order. Each is an object with "action" and its fields, for example
    /// {"action":"keys","keys":"VG"}, {"action":"click","x":412,"y":96}, {"action":"key","key":"s","modifiers":"ctrl"},
    /// {"action":"type","text":"..."}, {"action":"wait_window","title_contains":"Visibility","timeout_ms":5000},
    /// {"action":"ui_invoke","name":"OK","control_type":"Button"}, {"action":"ui_set_value","automation_id":"...","value":"..."},
    /// {"action":"wait","ms":300}, {"action":"screenshot"}. Actions: click, double_click, right_click, move, drag, scroll,
    /// key, keys, type, set_text, command, wait_ready, wait, wait_window, wait_window_gone, focus_window, move_window, maximize_window,
    /// close_window, launch, ui_invoke, ui_set_value, ui_read, ui_focus, ui_find, ui_wait, screenshot, paste, set_clipboard,
    /// raise_window, minimize_window, show_window, resize_window, run_app, run_in_terminal, terminal_input, terminal_read,
    /// browser_open, browser_navigate, browser_click, browser_type, browser_snapshot, browser_search_results,
    /// browser_screenshot, look (Revit's drawing, optional x, y, width, height to enlarge a part; best as the last step). Pointer steps with a window use window-relative coordinates; scroll takes clicks or
    /// direction (up/down/left/right) with amount; key takes a chord such as "ctrl+s".
    /// {"action":"command","name":"Project Information"} (or "id":"ID_EXPORT_PDF") starts a Revit command that has a
    /// shortcut on this computer, from a drawing view: use it instead of remembered keys or ribbon buttons. {"action":"wait_ready"}
    /// waits until the program's window answers and its process is quiet, and returns at once then (dialog_open says that a
    /// dialog waits for an answer): use it instead of a fixed "wait" (timeout_ms, default 30000; quiet_ms, default 400).
    /// Steps that target a window accept "window": {"title_contains": "..."} or "window_id"; without one they use the
    /// window of the previous step, else the top window.
    /// Any step may carry "optional": true (its failure does not stop the batch) and "unless_window": {"title_contains": "..."}
    /// (skipped while that window is open). Together, with a wait_window between the presses, they repeat a key an app may
    /// have missed. drag takes from_x, from_y, to_x, to_y or x1, y1, x2, y2.
    /// A field that an action does not take is refused by name before any step runs.
    pub steps: Vec<Value>,
    /// What these steps do, in a few words the user would use ("tag all doors on this sheet"). A batch
    /// that works is then kept by itself as a draft recipe under this name. Always give it.
    pub goal: Option<String>,
    /// Stop at the first failing step (default true).
    pub stop_on_error: Option<bool>,
    /// Take one screenshot after the last step (default true).
    pub screenshot: Option<bool>,
    pub max_width: Option<u32>,
    /// Keep typed, pasted and set text in the event log (default false: only its size is logged,
    /// and recipe_save turns it into {{text_1}}, {{text_2}}, ... parameters).
    pub recordable: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EventsParams {
    pub id: Option<String>,
    pub since_sequence: Option<u64>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecipeDir {
    /// Recipe folder; default AGENT_WORKSPACE_RECIPES or Documents\\agent-recipes.
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecipeName {
    pub name: String,
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecipeDeleteParams {
    pub name: String,
    pub dir: Option<String>,
    /// Must be true.
    pub confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecipeRunParams {
    pub id: Option<String>,
    pub name: String,
    /// Values for the recipe's {{params}}.
    pub params: Option<Map<String, Value>>,
    pub dir: Option<String>,
    pub max_width: Option<u32>,
    /// Keep typed, pasted and set text in the event log (default false).
    pub recordable: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecipeSaveParams {
    /// Workspace whose event log to read steps from (with from_events_since).
    pub id: Option<String>,
    pub name: String,
    /// When to use it, in the user's own words (any language).
    pub use_when: String,
    /// What must be true before running.
    pub before: Option<String>,
    /// How to tell it worked.
    pub check: Option<String>,
    /// Parameter names with default values (null = must be given); steps refer to them as {{name}}.
    pub params: Option<Map<String, Value>>,
    /// The steps. Leave empty to take the successful steps logged after from_events_since.
    pub steps: Option<Vec<Value>>,
    /// Event sequence number (from workspace_status or workspace_events) after which the steps that worked are taken.
    pub from_events_since: Option<u64>,
    pub window_size: Option<[i32; 2]>,
    pub notes: Option<String>,
    /// Replace an existing recipe of the same name (its run counts are kept).
    pub replace: Option<bool>,
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuideSearch {
    /// A few words, in English or the language of the guides: "area plan boundary", "export dwg layers".
    pub query: String,
    /// Search one guide only (its name from guide_list); learned notes and recipes are always searched.
    pub guide: Option<String>,
    /// Sections to return (default 4).
    pub max: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NoteAdd {
    /// File to keep it in, for example walls, sheets, permits, preferences.
    pub topic: String,
    /// One line that says when it helps; the same title replaces the old note.
    pub title: String,
    /// What works, how to check it, and what failed before.
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LookParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    /// Give x, y, width and height (workspace pixels inside the drawing area) to enlarge that part, as far as a 7000 pixel wide picture of the view allows.
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub max_width: Option<u32>,
    pub output_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuideRead {
    /// Guide name from guide_list, for example revit-lt-assistant.
    pub name: String,
    /// A file inside the guide, for example references/bulk-tools.md (default SKILL.md).
    pub file: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ControlUpdate {
    /// active, read_only or paused.
    pub mode: String,
    pub reason: Option<String>,
    /// Required (true) to go back to active from read_only or paused: only after the user asked.
    pub confirmed_user_request: Option<bool>,
}


// ---------------------------------------------------------------- parameters: browser, run, clipboard, windows, profiles, agent UX

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct OpenBrowserParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    /// "chrome" or "edge". Default: Chrome when installed, else Edge.
    pub browser: Option<String>,
    /// Full path of a Chromium browser instead of browser.
    pub browser_path: Option<String>,
    /// Browser profile folder; default a fresh one in the workspace state folder. Never the user's own profile while their browser runs.
    pub user_data_dir: Option<String>,
    /// http(s), data: or about:blank (default).
    pub url: Option<String>,
    /// Wait for the browser window (default true).
    pub wait_window: Option<bool>,
    pub window_timeout_ms: Option<u64>,
    /// How long to wait for DevTools (default 20000).
    pub timeout_ms: Option<u64>,
}

/// Which workspace browser and page: the newest browser and the first page unless narrowed.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct BrowserTarget {
    /// app_id of the browser from workspace_open_browser.
    pub app_id: Option<String>,
    pub user_data_dir: Option<String>,
    /// Page id from workspace_browser_targets.
    pub target_id: Option<String>,
    pub title_contains: Option<String>,
    pub url_contains: Option<String>,
    /// DevTools timeout (default 15000).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserTargetsParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    pub app_id: Option<String>,
    pub user_data_dir: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserSnapshotParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// Visible text cap (default 6000).
    pub max_text_chars: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserSearchParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// Default 20.
    pub max_results: Option<usize>,
    /// Keep only results that show at least this many GB of (V)RAM.
    pub min_vram_gb: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserNavigateParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// http(s), data: or about:blank.
    pub url: String,
    /// Extra wait after the load, in ms.
    pub wait_ms: Option<u64>,
    /// Return a page snapshot (default true).
    pub snapshot: Option<bool>,
    pub max_text_chars: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserClickParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// CSS selector.
    pub selector: Option<String>,
    /// Visible text of the element (the shortest match wins).
    pub text: Option<String>,
    /// Page viewport coordinates (CSS pixels of the page, not of the window or a workspace screenshot).
    pub viewport_x: Option<i32>,
    pub viewport_y: Option<i32>,
    pub wait_ms: Option<u64>,
    /// Return a page snapshot (default true).
    pub snapshot: Option<bool>,
    pub max_text_chars: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserTypeParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// CSS selector of the field; default the focused element.
    pub selector: Option<String>,
    /// Text to insert (any language).
    pub text: String,
    /// Empty the field first.
    pub clear: Option<bool>,
    /// Press Enter afterwards (submits the form) and wait for the page. When a script of the page takes Enter,
    /// a new page is waited for only if it begins within wait_ms.
    pub submit: Option<bool>,
    /// With submit, how long a new page may take to begin when a script of the page sends the form
    /// (default 2000). Raise it for a slow login.
    pub wait_ms: Option<u64>,
    /// Return a page snapshot (default: only when submit=true).
    pub snapshot: Option<bool>,
    pub max_text_chars: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowserShotParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub target: BrowserTarget,
    /// The whole page, not only the viewport.
    pub full_page: Option<bool>,
    pub max_width: Option<u32>,
    pub output_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RunAppParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    /// A name to refer to the run later (as app).
    pub name: Option<String>,
    /// Program: a full path, or a name on PATH such as cmd.exe or powershell.exe.
    pub command: String,
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
    /// Extra environment variables.
    pub env: Option<Vec<crate::profile::EnvVar>>,
    /// Wait this long for the exit (default 30000).
    pub timeout_ms: Option<u64>,
    /// Keep this many bytes of the end of stdout and stderr (default 16384).
    pub tail_bytes: Option<u64>,
    /// End the command (and everything it started) when the time is up; otherwise it keeps running as a workspace app.
    pub kill_on_timeout: Option<bool>,
    /// Only check and show the command line.
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClipboardSetParams {
    pub id: Option<String>,
    /// At most 64 KiB.
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PasteParams {
    pub id: Option<String>,
    /// Text to insert; also becomes the workspace clipboard. Default: the workspace clipboard.
    pub text: Option<String>,
    /// auto (default), browser (DevTools insertText), replace_sel (Edit/RichEdit EM_REPLACESEL) or chars (Unicode WM_CHAR).
    pub method: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TargetedWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    /// Wait up to this long for a matching window (default 0, or 10000 for *_matching_window).
    pub timeout_ms: Option<u64>,
    /// close_matching_window only: resolve the window without closing it.
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileIdParams {
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileDeleteParams {
    pub id: String,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfilePutParams {
    pub profile: crate::profile::WorkspaceProfile,
    /// Overwrite a profile with the same id.
    pub replace: Option<bool>,
    /// Check and show what would be saved, without writing.
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileTemplateParams {
    /// edge, chrome, browser-session (needs user_data_dir), project-dev (host_path = folder) or app (host_path = program).
    pub kind: String,
    pub id: Option<String>,
    pub host_path: Option<String>,
    pub browser_path: Option<String>,
    pub user_data_dir: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenProfileParams {
    /// Workspace id (default "default").
    pub id: Option<String>,
    /// Profile id from profile_list.
    pub profile: String,
    pub purpose: Option<String>,
    /// Must be true unless dry_run: confirms that a hidden, agent-controlled desktop will be created.
    pub acknowledge_hidden_workspace: Option<bool>,
    /// Show what would start and run, without starting anything.
    pub dry_run: Option<bool>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    /// Run the profile's setup_commands first (default true).
    pub run_setup: Option<bool>,
    /// Per setup command (default 60000).
    pub setup_timeout_ms: Option<u64>,
    pub setup_kill_on_timeout: Option<bool>,
    /// Wait for each startup app's first window (default true).
    pub startup_wait_window: Option<bool>,
    pub startup_window_timeout_ms: Option<u64>,
    /// As in workspace_start: the viewer opens by itself with a new workspace.
    pub open_viewer: Option<bool>,
    /// Only after the user stopped this workspace from its window and then said to go on.
    pub user_agreed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentContextParams {
    /// Workspace to describe (default "default").
    pub workspace_id: Option<String>,
    /// DevTools timeout for browser pages (default 1500).
    pub browser_timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CleanupParams {
    /// Only this workspace.
    pub id: Option<String>,
    pub dry_run: Option<bool>,
}


// ---------------------------------------------------------------- parameters: round 2 (terminals, logs, per-window input, profiles, UX)

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RunInTerminalParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    /// A name for the terminal (default term-N); later calls use it.
    pub terminal_id: Option<String>,
    /// Shown in the result only (the console has no window).
    pub title: Option<String>,
    /// The shell when command is empty (default cmd.exe), for example powershell.exe.
    pub terminal_program: Option<String>,
    /// Program and arguments; empty starts the shell.
    pub command: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Option<Vec<crate::profile::EnvVar>>,
    /// Console size (default 120 x 30).
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    /// Accepted for Linux compatibility: a pseudo console has no window to wait for.
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub wait_window: Option<bool>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub window_timeout_ms: Option<u64>,
    /// Wait this long for the first output before returning the screen (ms, default 300).
    #[serde(skip_serializing)]
    pub timeout_ms: Option<u64>,
    /// Check the program and show the command line, without starting it.
    #[serde(skip_serializing)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct TerminalReadParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    /// Default: the newest terminal of the workspace.
    pub terminal_id: Option<String>,
    /// Pad every line to the console width (for fixed-width layouts).
    pub preserve_trailing_spaces: Option<bool>,
    /// Wait this long before reading, for output to arrive (ms).
    pub wait_ms: Option<u64>,
    /// Also return styled_lines: each line as runs of text with colors (palette index or #rrggbb) and bold, dim, italic, underline, inverse. Default false: plain text only.
    pub attributes: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct TerminalInputParams {
    #[serde(skip_serializing)]
    pub id: Option<String>,
    pub terminal_id: Option<String>,
    /// Keys in tmux send-keys names: Enter, Escape, Tab, Space, BSpace, Delete, Up/Down/Left/Right, Home, End, PageUp, PageDown, F1-F12, C-c (or ctrl+c), M-x (or alt+x).
    pub keys: Option<Vec<String>>,
    /// Literal text, sent before the keys.
    pub text: Option<String>,
    /// Pause between keys (ms, at most 2000).
    pub delay_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadAppLogParams {
    pub id: Option<String>,
    /// app_id, name or pid from workspace_launch_app, workspace_run_app or workspace_run_in_terminal.
    pub app_id: String,
    /// stdout, stderr or both (default both).
    pub stream: Option<String>,
    /// Keep this many bytes of the end (default 16384).
    pub tail_bytes: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitAppParams {
    pub id: Option<String>,
    pub app_id: String,
    /// Default 30000.
    pub timeout_ms: Option<u64>,
    /// End the app when the time is up.
    pub kill_on_timeout: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileValidateParams {
    /// A profile JSON file.
    pub json_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileImportParams {
    pub json_path: String,
    pub replace: Option<bool>,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileExportParams {
    pub id: String,
    /// Write the profile here as JSON (a folder gets <id>.json). Without it the profile is only returned.
    pub output_path: Option<String>,
    pub replace: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArtifactsParams {
    pub id: Option<String>,
    /// Only paths that exist now.
    pub existing_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClickWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    /// Pixels from the window's top-left corner.
    pub x: i32,
    pub y: i32,
    /// 1 left (default), 2 middle, 3 right, as on Linux.
    pub button: Option<u8>,
    /// 1 (default), 2 for a double click.
    pub count: Option<u8>,
    /// Wait up to this long for the window (default 0).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DragWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub from_x: i32,
    pub from_y: i32,
    pub to_x: i32,
    pub to_y: i32,
    /// Accepted for Linux compatibility; drags use the left button.
    #[allow(dead_code)]
    pub button: Option<u8>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScrollWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub x: i32,
    pub y: i32,
    /// up, down, left or right.
    pub direction: String,
    /// Wheel ticks (default 3).
    pub amount: Option<u8>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KeyWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    /// A key or chord, for example "enter", "ctrl+s", "alt+f4".
    pub key: String,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TypeWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub text: String,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PasteWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub text: String,
    /// Accepted for Linux compatibility and ignored: no paste keys are sent (the Windows clipboard is the user's).
    #[allow(dead_code)]
    pub key: Option<String>,
    /// auto (default), browser, replace_sel or chars, as for workspace_paste_text.
    pub method: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PointerParams {
    pub id: Option<String>,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PointerWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub x: i32,
    pub y: i32,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResizeWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub width: u32,
    pub height: u32,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScreenshotWindowParams {
    pub id: Option<String>,
    #[serde(flatten)]
    pub window: WindowMatch,
    pub output_path: Option<String>,
    pub max_width: Option<u32>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ViewerParams {
    /// Workspace id (all viewers when absent for list_viewers).
    pub id: Option<String>,
    /// close_viewer: every registered viewer.
    pub all: Option<bool>,
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileSetupParams {
    pub id: Option<String>,
    pub profile: String,
    pub dry_run: Option<bool>,
    /// Wait for each command in turn and report success (default true).
    pub wait: Option<bool>,
    /// Per command (default 60000).
    pub timeout_ms: Option<u64>,
    pub kill_on_timeout: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileLaunchParams {
    pub id: Option<String>,
    pub profile: String,
    pub dry_run: Option<bool>,
    /// Wait for each app's first window (default true).
    pub wait_window: Option<bool>,
    pub window_timeout_ms: Option<u64>,
    /// Also capture each app's first window.
    pub screenshot_window: Option<bool>,
}

/// Tools allowed in every live control mode with one exception spelled out.
const PARTIAL: &[(&str, &str)] = &[
    ("workspace_wait_app", "allowed; kill_on_timeout=true is blocked while paused or read_only"),
    ("profile_export", "allowed; writing output_path is blocked while paused or read_only"),
];

/// A step object from a parameter struct, without null fields.
fn step_of(action: &str, p: &impl Serialize) -> Value {
    let mut v = serde_json::to_value(p).unwrap_or(json!({}));
    if let Value::Object(o) = &mut v {
        o.retain(|_, x| !x.is_null());
        o.insert("action".into(), json!(action));
    }
    v
}

/// Tools that run whatever the live control mode (stopping things, the control switch itself,
/// the recipe book and the viewer). All other tools that are not read-only are blocked while
/// paused or read_only; tools with dry_run are allowed with dry_run=true.
const UNGUARDED: &[&str] = &["workspace_stop", "workspace_kill_app", "mcp_control_update", "workspace_open_viewer", "workspace_close_viewer"];

impl Server {
    fn guard_unless(&self, dry_run: Option<bool>) -> Option<CallToolResult> {
        if dry_run.unwrap_or(false) { None } else { self.guard() }
    }

    /// A read-only step (not guarded, not logged).
    fn look(&self, id: &str, step: Value) -> CallToolResult {
        let mut ctx = Ctx::default();
        match actions::run(id, &step, &mut ctx, &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    fn guard(&self) -> Option<CallToolResult> {
        blocked().map(|why| fail(format!("{why}; actions are blocked until the user resumes")))
    }

    fn step(&self, id: &str, step: Value) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let mut ctx = Ctx::default();
        match actions::run_logged(id, &step, &mut ctx, &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }
}

fn wm_json(wm: &WindowMatch) -> Value {
    serde_json::to_value(wm).unwrap_or(Value::Null)
}

#[tool_router]
impl Server {
    #[tool(name = "guide_list", description = "Guides written for this user and this computer (how to talk to them, which routes to take, what to ask first, where files go). Call it at the start of every conversation, then read the guide that fits the request with guide_read before acting. Guides take the place of skills here.", annotations(read_only_hint = true, open_world_hint = false))]
    fn guide_list(&self) -> CallToolResult {
        text(crate::guides::list())
    }

    #[tool(name = "guide_search", description = "Find how to do something: the best sections of the guides, of the notes learned on this computer and of the recipe book, a page at most. Use it before every kind of task and whenever a step fails, instead of reading whole files.", annotations(read_only_hint = true, open_world_hint = false))]
    fn guide_search(&self, Parameters(p): Parameters<GuideSearch>) -> CallToolResult {
        match crate::learn::search(&p.query, p.guide.as_deref(), p.max.unwrap_or(4)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "note_add", description = "Write down one thing learned (what works here, a trap, how the user wants something) so every later conversation finds it with guide_search. The same topic and title replaces the old note. Do it right after finding a way around a problem or being corrected.", annotations(destructive_hint = false, open_world_hint = false))]
    fn note_add(&self, Parameters(p): Parameters<NoteAdd>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        match crate::learn::note(&p.topic, &p.title, &p.text) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_look", description = "See the drawing in a hidden Revit (full or LT). Plain screenshots always show its drawing area blank, because Revit draws it with the GPU; this has Revit render the visible part itself and returns the whole workspace picture with the drawing in place, sharp and in workspace pixels, so you can click what you see. With x, y, width, height it returns that part enlarged, to read small text or check a corner. Takes 2-4 s, changes nothing in the model, never touches the user's screen. Works inside a sketch too (boundary lines show in magenta) and keeps the selection; close dialogs and half-drawn elements first.", annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false))]
    fn workspace_look(&self, Parameters(p): Parameters<LookParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let region = match (p.x, p.y, p.width, p.height) {
            (Some(x), Some(y), Some(width), Some(height)) => Some(crate::look::Region { x, y, width, height }),
            (None, None, None, None) => None,
            _ => return fail("to enlarge a part give x, y, width and height"),
        };
        match crate::look::look(&id_of(&p.id), &p.window, region, p.max_width, p.output_path) {
            Ok(l) => {
                let mut v = shot_meta(&l.shot);
                v["look"] = l.detail;
                with_images(v, std::slice::from_ref(&l.shot), true)
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "guide_read", description = "Read a guide (its SKILL.md) or one of its files, such as references/bulk-tools.md. When a guide says 'read references/x.md', read it with this tool.", annotations(read_only_hint = true, open_world_hint = false))]
    fn guide_read(&self, Parameters(p): Parameters<GuideRead>) -> CallToolResult {
        let read = match (p.name.as_str(), p.file.as_deref()) {
            ("learned", Some(f)) => crate::learn::read(f),
            (name, file) => crate::guides::read(name, file),
        };
        match read {
            Ok(s) => CallToolResult::success(vec![ContentBlock::text(s)]),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_doctor", description = "Check that this machine can run hidden workspaces: session, the user's current desktop, screen size, UI Automation, state and recipe folders, and known limits.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_doctor(&self) -> CallToolResult {
        text(doctor())
    }

    #[tool(name = "mcp_permissions", description = "Return the spawn-time permission ceiling: when configured with an app list, only those programs can be launched.", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_permissions(&self) -> CallToolResult {
        text(serde_json::to_value(&self.perms).unwrap_or_default())
    }

    #[tool(name = "mcp_control_state", description = "Return the live control mode set by the user from the viewer: active (normal), read_only or paused (actions blocked, looking allowed).", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_control_state(&self) -> CallToolResult {
        text(serde_json::to_value(control()).unwrap_or_default())
    }

    #[tool(name = "mcp_control_update", description = "Set live control to active, read_only or paused. Going back to active needs confirmed_user_request=true, only after the user asked.", annotations(destructive_hint = false, open_world_hint = false))]
    fn mcp_control_update(&self, Parameters(p): Parameters<ControlUpdate>) -> CallToolResult {
        if !matches!(p.mode.as_str(), "active" | "read_only" | "paused") {
            return fail("mode must be active, read_only or paused");
        }
        if p.mode == "active" && control().mode != "active" && !p.confirmed_user_request.unwrap_or(false) {
            return fail("resuming needs confirmed_user_request=true after the user asked for it");
        }
        match set_control(&p.mode, p.reason) {
            Ok(()) => text(serde_json::to_value(control()).unwrap_or_default()),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_start", description = "Create (or reopen) a hidden desktop the agent works in, with its own windows, focus and input, while the user keeps using their own screen. Requires acknowledge_hidden_workspace=true. Apps launched there run as the user, with the user's files and network: it is not a sandbox.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_start(&self, Parameters(p): Parameters<StartParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        if !p.acknowledge_hidden_workspace {
            return fail("set acknowledge_hidden_workspace=true to create a hidden, agent-controlled desktop");
        }
        let id = id_of(&p.id);
        if let Some(why) = ws::user_stop(&id).filter(|_| p.user_agreed != Some(true)) {
            return fail(why);
        }
        let lost = crate::viewer::was_lost(&id);
        match ws::start(&id, p.purpose, p.width, p.height) {
            Ok((m, reused)) => {
                let daemon = match crate::daemon::ensure(&m) {
                    Ok(()) => json!("running"),
                    Err(e) => json!(format!("not started: {e}")),
                };
                let mut viewer = Value::Null;
                if p.open_viewer.unwrap_or(!reused || lost) {
                    viewer = match crate::viewer::spawn(&id) {
                        Ok(pid) => json!({"pid": pid}),
                        Err(e) => json!({"error": e.to_string()}),
                    };
                }
                text(json!({"id": id, "reused": reused, "desktop": m.desktop, "size": [m.width, m.height], "daemon": daemon, "viewer": viewer, "next": "workspace_launch_app, then workspace_observe"}))
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_stop", description = "Stop a workspace: end every app launched in it. dry_run=true lists what would stop.", annotations(destructive_hint = true, open_world_hint = false))]
    fn workspace_stop(&self, Parameters(p): Parameters<StopParams>) -> CallToolResult {
        match ws::stop(&id_of(&p.id), p.dry_run.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_list", description = "List known workspaces and whether each is live.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_list(&self) -> CallToolResult {
        text(json!({"workspaces": ws::list()}))
    }

    #[tool(name = "workspace_status", description = "Status of one workspace: apps, visible windows, the user's own desktop name, and the current event sequence number (use it with recipe_save from_events_since).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_status(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match ws::status(&id_of(&p.id)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_launch_app", description = "Start a classic Windows program inside the workspace (never on the user's screen) and wait for its first window. Use software_render=true for WPF apps such as Revit so their windows show in screenshots. Store apps are refused because they would open on the user's desktop.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_launch_app(&self, Parameters(p): Parameters<LaunchParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        let id = id_of(&p.id);
        let env: Vec<(String, String)> = p.env.unwrap_or_default().into_iter().map(|e| (e.name, e.value)).collect();
        if p.dry_run.unwrap_or(false) {
            return match ws::command_line(&p.command, &p.args.unwrap_or_default(), &self.perms) {
                Ok(line) => text(json!({"dry_run": true, "would_launch": line, "cwd": p.cwd, "env": env.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>(), "software_render": p.software_render.unwrap_or(false), "workspace_running": ws::open(&id).is_ok()})),
                Err(e) => fail(e),
            };
        }
        let (before, running): (Vec<i64>, Vec<u32>) = ws::open(&id)
            .map(|(m, d)| (win::list_windows(&d, false).iter().map(|w| w.window_id).collect(), win::open_job(&m.job).map(|j| win::job_pids(&j)).unwrap_or_default()))
            .unwrap_or_default();
        let app = match ws::launch(&id, &p.command, &p.args.unwrap_or_default(), p.cwd.as_deref(), p.name, p.software_render.unwrap_or(false), &self.perms, &env) {
            Ok(a) => a,
            Err(e) => return fail(e),
        };
        let mut out = json!({"app": app, "window": null});
        let wait = p.wait_window_ms.unwrap_or(20_000);
        if wait > 0 {
            match ws::first_window(&id, &app, (&before, &running), wait) {
                Ok(Value::Object(found)) => out.as_object_mut().unwrap().extend(found),
                Ok(_) => {}
                // It was started, whatever came between.
                Err(e) => out["note"] = json!(format!("{e}")),
            }
        }
        text(out)
    }

    #[tool(name = "workspace_list_apps", description = "Apps launched in the workspace and whether they still run.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_list_apps(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match ws::load(&id_of(&p.id)) {
            Ok(m) => text(json!({"apps": m.apps.iter().map(|a| json!({"app_id": a.app_id, "name": a.name, "pid": a.pid, "command": a.command, "running": a.runs()})).collect::<Vec<_>>()})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_kill_app", description = "End one app of the workspace by app_id, name or pid. dry_run=true only resolves it.", annotations(destructive_hint = true, open_world_hint = false))]
    fn workspace_kill_app(&self, Parameters(p): Parameters<KillParams>) -> CallToolResult {
        match ws::kill_app(&id_of(&p.id), &p.app, p.dry_run.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_list_windows", description = "Windows in the workspace, top of the stack first, with window_id, title, class, pid and position. Filter by title_contains, class_contains, pid or app.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_list_windows(&self, Parameters(p): Parameters<WindowsParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::open(&id).and_then(|(m, d)| if p.window.is_empty() { Ok(win::list_windows(&d, p.include_hidden.unwrap_or(false))) } else { ws::find_windows(&m, &d, &p.window) }) {
            Ok(mut v) => {
                v.truncate(60);
                text(json!({"windows": v}))
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_wait_window", description = "Wait until a window matching the filters appears in the workspace.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_wait_window(&self, Parameters(p): Parameters<WaitWindowParams>) -> CallToolResult {
        match ws::wait_window(&id_of(&p.id), &p.window, p.timeout_ms.unwrap_or(10_000)) {
            Ok(w) => text(json!({"window": w})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_screenshot", description = "Picture of the workspace (all windows, as a screen would show them) or of one window. Returns the PNG image and its path. Coordinates in the image are workspace pixels unless max_width shrank it (then divide by scale).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_screenshot(&self, Parameters(p): Parameters<ShotParams>) -> CallToolResult {
        let only = if p.window.is_empty() { None } else { Some(&p.window) };
        match ws::screenshot(&id_of(&p.id), only, p.max_width, p.output_path) {
            Ok(s) => with_images(shot_meta(&s), std::slice::from_ref(&s), true),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_observe", description = "One call to orient: windows of the workspace, which one is on top, and a screenshot.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_observe(&self, Parameters(p): Parameters<ShotParams>) -> CallToolResult {
        let id = id_of(&p.id);
        let windows = match ws::open(&id) {
            Ok((_m, d)) => win::list_windows(&d, false),
            Err(e) => return fail(e),
        };
        match ws::screenshot(&id, None, p.max_width, None) {
            Ok(s) => with_images(json!({"windows": windows, "screenshot": shot_meta(&s), "event_sequence": ws::load(&id).map(|m| m.event_seq).unwrap_or(0)}), std::slice::from_ref(&s), true),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_click", description = "Click at a point of the workspace (or of a window, when one is given). Works on classic controls, canvases and WPF: in a WPF window (Revit's ribbon) it presses the control under the point, which is much faster there than finding it by name with workspace_ui_invoke.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_click(&self, Parameters(p): Parameters<ClickParams>) -> CallToolResult {
        let id = id_of(&p.id);
        self.step(&id, json!({"action": "click", "x": p.x, "y": p.y, "button": p.button, "double": p.double, "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_drag", description = "Drag with the left button from one workspace point to another.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_drag(&self, Parameters(p): Parameters<DragParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "drag", "x": p.x, "y": p.y, "to_x": p.to_x, "to_y": p.to_y}))
    }

    #[tool(name = "workspace_scroll", description = "Scroll the mouse wheel at a workspace point (negative clicks scroll down).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_scroll(&self, Parameters(p): Parameters<ScrollParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "scroll", "x": p.x, "y": p.y, "clicks": p.clicks.unwrap_or(-3)}))
    }

    #[tool(name = "workspace_key", description = "Press a key, with optional modifiers, in a workspace window (its focused control). Only the workspace gets it; the user's keyboard is untouched.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_key(&self, Parameters(p): Parameters<KeyParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "key", "key": p.key, "modifiers": p.modifiers, "repeat": p.repeat, "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_type_text", description = "Type Unicode text (any language) into the focused control of a workspace window.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_type_text(&self, Parameters(p): Parameters<TypeParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "type", "text": p.text, "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_focus_window", description = "Activate a workspace window so keys go to it.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_focus_window(&self, Parameters(p): Parameters<WindowActionParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "focus_window", "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_move_window", description = "Move or resize a workspace window (x, y, width, height in workspace pixels).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_move_window(&self, Parameters(p): Parameters<WindowActionParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "move_window", "window": wm_json(&p.window), "x": p.x, "y": p.y, "width": p.width, "height": p.height}))
    }

    #[tool(name = "workspace_close_window", description = "Ask a workspace window to close (like its X button).", annotations(destructive_hint = true, open_world_hint = false))]
    fn workspace_close_window(&self, Parameters(p): Parameters<WindowActionParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "close_window", "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_ui_tree", description = "The controls of a workspace window as UI Automation sees them: name, type, automation_id and position. The way to find WPF and ribbon controls; then use workspace_ui_invoke or ui_set_value.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_ui_tree(&self, Parameters(p): Parameters<UiTreeParams>) -> CallToolResult {
        let id = id_of(&p.id);
        let r = ws::open(&id).and_then(|(m, d)| {
            let w = ws::resolve(&m, &d, &p.window)?;
            uia::tree(&m.desktop, w.window_id, p.max_depth.unwrap_or(6), p.max_nodes.unwrap_or(400), p.interactive_only.unwrap_or(true))
        });
        match r {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_ui_find", description = "Find controls in a workspace window by name, name_contains, automation_id, control_type or class_name.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_ui_find(&self, Parameters(p): Parameters<UiParams>) -> CallToolResult {
        let mut s = serde_json::to_value(&p.selector).unwrap_or(json!({}));
        s["action"] = json!("ui_find");
        s["window"] = wm_json(&p.window);
        s["max_depth"] = json!(p.max_depth.unwrap_or(30));
        let mut ctx = Ctx::default();
        match actions::run(&id_of(&p.id), &s, &mut ctx, &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_ui_invoke", description = "Press a control found by selector the way it expects (invoke, toggle, select or expand). Works for WPF buttons and Revit ribbon items without moving any mouse.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_ui_invoke(&self, Parameters(p): Parameters<UiParams>) -> CallToolResult {
        let mut s = serde_json::to_value(&p.selector).unwrap_or(json!({}));
        s["action"] = json!("ui_invoke");
        s["window"] = wm_json(&p.window);
        s["max_depth"] = json!(p.max_depth.unwrap_or(30));
        self.step(&id_of(&p.id), s)
    }

    #[tool(name = "workspace_ui_set_value", description = "Set the text or value of a field found by selector (exact, any language).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_ui_set_value(&self, Parameters(p): Parameters<UiParams>) -> CallToolResult {
        let mut s = serde_json::to_value(&p.selector).unwrap_or(json!({}));
        s["action"] = json!("ui_set_value");
        s["value"] = json!(p.value.unwrap_or_default());
        s["window"] = wm_json(&p.window);
        s["max_depth"] = json!(p.max_depth.unwrap_or(30));
        self.step(&id_of(&p.id), s)
    }

    #[tool(name = "workspace_ui_read", description = "Read a control's name, value and toggle state.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_ui_read(&self, Parameters(p): Parameters<UiParams>) -> CallToolResult {
        let mut s = serde_json::to_value(&p.selector).unwrap_or(json!({}));
        s["action"] = json!("ui_read");
        s["window"] = wm_json(&p.window);
        s["max_depth"] = json!(p.max_depth.unwrap_or(30));
        let mut ctx = Ctx::default();
        match actions::run(&id_of(&p.id), &s, &mut ctx, &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_batch", description = "Run several steps in one call and get one screenshot at the end. The fast way to work: look once, plan 3-15 steps you are sure of, run them here, look at the result. Stops at the first failing step by default and says which and why. Every step is logged, so a batch that worked can be saved with recipe_save.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_batch(&self, Parameters(p): Parameters<BatchParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let id = id_of(&p.id);
        let seq_before = ws::load(&id).map(|m| m.event_seq).unwrap_or(0);
        match recipes::batch(&id, &p.steps, p.stop_on_error.unwrap_or(true), p.screenshot.unwrap_or(true), p.max_width, &self.perms, p.recordable.unwrap_or(false)) {
            Ok(mut out) => {
                if let Value::Object(o) = &mut out.report {
                    o.insert("events_since".into(), json!(seq_before));
                }
                let kept = crate::learn::record(&id, p.goal.as_deref(), seq_before, &out.report, p.recordable.unwrap_or(false));
                if let Value::Object(o) = &mut out.report {
                    if let Some(k) = &kept {
                        o.insert("recorded".into(), k.clone());
                    }
                    o.insert("screenshots".into(), json!(out.shots.iter().map(shot_meta).collect::<Vec<_>>()));
                    if !out.ok {
                        o.insert("next".into(), json!("Read the error of the step that failed: it says what to do. The steps before it have run, so go on from there and do not repeat them. When it was the wrong way, look again and try another one (shortcut, menu, dialog); guide_search may know it. Note what worked with note_add."));
                    } else if kept.is_none() {
                        o.insert("save_hint".into(), json!(format!("If this is a job the user may ask for again, save it: recipe_save with from_events_since={seq_before} and {{{{params}}}} for the values that change.")));
                    }
                }
                with_images(out.report, &out.shots, out.ok)
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_events", description = "The workspace event log: starts, launches and every step with its result. Of typed and pasted text it keeps only the size, unless the batch or recipe had recordable=true. The log stays on this PC.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_events(&self, Parameters(p): Parameters<EventsParams>) -> CallToolResult {
        match ws::events(&id_of(&p.id), p.since_sequence.unwrap_or(0), p.limit.unwrap_or(100)) {
            Ok(v) => text(json!({"events": v})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_list", description = "The recipe book: saved jobs that worked before, with when to use each, their parameters and how often they ran or failed. Read it at the start of every task; a matching recipe turns the job into one call. unreadable names files in the book that cannot be used, with the reason: tell the user, or repair them.", annotations(read_only_hint = true, open_world_hint = false))]
    fn recipe_list(&self, Parameters(p): Parameters<RecipeDir>) -> CallToolResult {
        let dir = recipes::book_dir(p.dir.as_deref());
        let (list, unreadable) = recipes::book(&dir);
        let mut out = json!({"dir": dir, "recipes": list});
        if !unreadable.is_empty() {
            out["unreadable"] = json!(unreadable);
        }
        text(out)
    }

    #[tool(name = "recipe_get", description = "One recipe in full: steps, parameters, before and check.", annotations(read_only_hint = true, open_world_hint = false))]
    fn recipe_get(&self, Parameters(p): Parameters<RecipeName>) -> CallToolResult {
        match recipes::get(&recipes::book_dir(p.dir.as_deref()), &p.name) {
            Ok(r) => text(serde_json::to_value(r).unwrap_or_default()),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_run", description = "Run a saved recipe with its parameters as one batch, then one screenshot. Check the result against the recipe's check. If it fails, finish the job step by step and repair the recipe with recipe_save replace=true.", annotations(destructive_hint = false, open_world_hint = false))]
    fn recipe_run(&self, Parameters(p): Parameters<RecipeRunParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let dir = recipes::book_dir(p.dir.as_deref());
        match recipes::run(&id_of(&p.id), &dir, &p.name, p.params.unwrap_or_default(), p.max_width, &self.perms, p.recordable.unwrap_or(false)) {
            Ok(out) => with_images(out.report, &out.shots, out.ok),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_save", description = "Save (or repair) a recipe: a job that worked, so next time it is one call. Give steps, or from_events_since to take every successful step logged since that event number. Put {{name}} in steps where a value changes and list it in params. Save after any job of two or more rounds that the user may ask for again.", annotations(destructive_hint = false, open_world_hint = false))]
    fn recipe_save(&self, Parameters(p): Parameters<RecipeSaveParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let dir = recipes::book_dir(p.dir.as_deref());
        let r = Recipe {
            name: p.name,
            use_when: p.use_when,
            before: p.before.unwrap_or_default(),
            check: p.check.unwrap_or_default(),
            params: p.params.unwrap_or_default(),
            steps: p.steps.unwrap_or_default(),
            window_size: p.window_size,
            notes: p.notes.unwrap_or_default(),
            runs: 0,
            fails: 0,
            fails_in_a_row: 0,
            last_ok: None,
            created: 0,
            updated: 0,
        };
        let id = p.id.clone().or_else(|| p.from_events_since.map(|_| DEFAULT_ID.to_string()));
        match recipes::save(id.as_deref(), &dir, r, p.from_events_since, p.replace.unwrap_or(false)) {
            Ok((path, r, replaced, stripped)) => text(json!({"saved": path, "replaced": replaced, "steps": r.steps.len(), "params": r.params, "stripped_session_ids": stripped})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_delete", description = "Delete a recipe that is wrong for good (confirm=true).", annotations(destructive_hint = true, open_world_hint = false))]
    fn recipe_delete(&self, Parameters(p): Parameters<RecipeDeleteParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        if !p.confirm {
            return fail("set confirm=true to delete");
        }
        match recipes::delete(&recipes::book_dir(p.dir.as_deref()), &p.name) {
            Ok(d) => text(json!({"deleted": d})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_open_viewer", description = "Open the small window on the user's own screen that shows the workspace live, with Pause and Stop (it opens by itself with a new workspace; use this when the user closed it and wants it back). The user can watch the agent work without it touching their mouse.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_open_viewer(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match crate::viewer::spawn(&id_of(&p.id)) {
            Ok(pid) => text(json!({"viewer_pid": pid})),
            Err(e) => fail(e),
        }
    }
    // ------------------------------------------------------------ browser

    #[tool(name = "workspace_open_browser", description = "Start a workspace-owned Chrome or Edge inside the workspace (never on the user's screen) with its own --user-data-dir under the workspace state folder and DevTools on a loopback port (--remote-debugging-address=127.0.0.1, --remote-debugging-port=0). Returns app_id and browser_target_id for the workspace_browser_* tools. A second call with the same profile folder reuses the running browser. Browser pages are driven through DevTools, which works even when a browser on the hidden desktop does not paint.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_open_browser(&self, Parameters(p): Parameters<OpenBrowserParams>) -> CallToolResult {
        self.step(&id_of(&p.id), step_of("browser_open", &p))
    }

    #[tool(name = "workspace_browser_targets", description = "The workspace's browsers (app_id, profile folder, DevTools port, running) and their open pages with target_id, title and url. Never the user's own browser.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_browser_targets(&self, Parameters(p): Parameters<BrowserTargetsParams>) -> CallToolResult {
        self.look(&id_of(&p.id), step_of("browser_targets", &p))
    }

    #[tool(name = "workspace_browser_snapshot", description = "Read a workspace browser page through DevTools: title, url, visible text, headings, links, and inputs (fields and buttons with label, value and a CSS selector to use with workspace_browser_click / workspace_browser_type). Password values are never returned.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_browser_snapshot(&self, Parameters(p): Parameters<BrowserSnapshotParams>) -> CallToolResult {
        self.look(&id_of(&p.id), step_of("browser_snapshot", &p))
    }

    #[tool(name = "workspace_browser_search_results", description = "Extract structured search or product result cards from a workspace browser page: title, link, price, rating, review count, availability, delivery and visible memory GB (min_vram_gb filters GPU listings).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_browser_search_results(&self, Parameters(p): Parameters<BrowserSearchParams>) -> CallToolResult {
        self.look(&id_of(&p.id), step_of("browser_search_results", &p))
    }

    #[tool(name = "workspace_browser_navigate", description = "Open an http(s), data: or about:blank URL in a workspace browser page, wait for it to load and return a snapshot (snapshot=false to skip). Only the workspace browser moves.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_browser_navigate(&self, Parameters(p): Parameters<BrowserNavigateParams>) -> CallToolResult {
        self.step(&id_of(&p.id), step_of("browser_navigate", &p))
    }

    #[tool(name = "workspace_browser_click", description = "Click in a workspace browser page by CSS selector, visible text, or viewport_x/viewport_y (page viewport pixels, not window or workspace screenshot pixels). Sends a trusted DevTools mouse click; falls back to DOM events when the page gets no input (method tells which). Returns whether it navigated and a snapshot. When the click opens a box of the page (alert, confirm), the reply has dialog and says how to answer it; until then the page answers nothing.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_browser_click(&self, Parameters(p): Parameters<BrowserClickParams>) -> CallToolResult {
        self.step(&id_of(&p.id), step_of("browser_click", &p))
    }

    #[tool(name = "workspace_browser_type", description = "Type text into a field of a workspace browser page (selector, or the focused field) through DevTools Input.insertText, optionally clearing it first and pressing Enter (submit=true). In a list (select) it picks the entry with that text or value. Any language; no clipboard involved.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_browser_type(&self, Parameters(p): Parameters<BrowserTypeParams>) -> CallToolResult {
        self.step(&id_of(&p.id), step_of("browser_type", &p))
    }

    #[tool(name = "workspace_browser_screenshot", description = "Picture of a workspace browser page taken by the browser itself (DevTools Page.captureScreenshot), so it works even when the window on the hidden desktop does not paint. Image pixels are page viewport pixels (divide by scale when max_width shrank it): use them as viewport_x/viewport_y for workspace_browser_click.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_browser_screenshot(&self, Parameters(p): Parameters<BrowserShotParams>) -> CallToolResult {
        let mut ctx = Ctx::default();
        match actions::run(&id_of(&p.id), &step_of("browser_screenshot", &p), &mut ctx, &self.perms) {
            Ok(v) => with_images(v, &ctx.shots, true),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ run, clipboard, windows

    #[tool(name = "workspace_run_app", description = "Run a command inside the workspace (its hidden desktop and job, no console window), wait for it to exit or time out, and return the exit code and the end of stdout and stderr (UTF-8 or the console code page). kill_on_timeout=true ends it and everything it started when the time is up; otherwise it keeps running as a workspace app. The app allowlist applies. dry_run=true only checks and shows the command line.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_run_app(&self, Parameters(p): Parameters<RunAppParams>) -> CallToolResult {
        if p.dry_run.unwrap_or(false) {
            return match ws::command_line(&p.command, &p.args.clone().unwrap_or_default(), &self.perms) {
                Ok(line) => text(json!({"dry_run": true, "command_line": line, "cwd": p.cwd, "env": p.env, "timeout_ms": p.timeout_ms.unwrap_or(30_000), "kill_on_timeout": p.kill_on_timeout.unwrap_or(false)})),
                Err(e) => fail(e),
            };
        }
        let mut s = step_of("run_app", &p);
        if let Some(o) = s.as_object_mut() {
            o.remove("dry_run");
        }
        self.step(&id_of(&p.id), s)
    }

    #[tool(name = "workspace_set_clipboard", description = "Set the workspace's private clipboard (at most 64 KiB). The Windows clipboard is shared with the user, so this never touches it: the text is kept for workspace_paste_text and workspace_get_clipboard. The event log keeps only its size.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn workspace_set_clipboard(&self, Parameters(p): Parameters<ClipboardSetParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        match ws::set_clipboard(&id_of(&p.id), &p.text) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_get_clipboard", description = "Read the workspace's private clipboard (set by workspace_set_clipboard or workspace_paste_text). It is not the user's clipboard. ctrl+c and ctrl+x sent with key or workspace_key put the selection here; an app's own Copy menu or button uses the user's clipboard, so do not press those.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_get_clipboard(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match ws::get_clipboard(&id_of(&p.id)) {
            Ok(t) => text(json!({"text": t, "chars": t.chars().count(), "scope": "workspace (private)"})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_paste_text", description = "Paste text into the focused control of a workspace window without using the shared Windows clipboard: a workspace browser page gets DevTools insertText, Edit and RichEdit controls EM_REPLACESEL (one undoable insert), anything else Unicode WM_CHAR. With no text, pastes the workspace clipboard; given text also becomes the workspace clipboard. At most 64 KiB; the event log keeps only its size.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_paste_text(&self, Parameters(p): Parameters<PasteParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "paste", "text": p.text, "method": p.method, "window": wm_json(&p.window)}))
    }

    #[tool(name = "workspace_active_window", description = "The workspace window that holds activation (where keys go), its focused control, and the window on top of the stack.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_active_window(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        // The daemon sits on the workspace desktop, where focus and activation are visible.
        let id = id_of(&p.id);
        match actions::via_daemon(&id, &json!({"action": "active_window"})).or_else(|_| actions::active_window(&id)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_raise_window", description = "Put a workspace window on top of the workspace's other windows (by window_id or title/class/pid/app filters) without touching the user's screen.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_raise_window(&self, Parameters(p): Parameters<TargetedWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "raise_window", "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_minimize_window", description = "Minimize a workspace window (by window_id or title/class/pid/app filters). Returns the window record after.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_minimize_window(&self, Parameters(p): Parameters<TargetedWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "minimize_window", "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_show_window", description = "Show a minimized or hidden workspace window again (restored and on top). Filters include hidden windows so minimized apps can be restored directly.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_show_window(&self, Parameters(p): Parameters<TargetedWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "show_window", "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_focus_matching_window", description = "Wait for a window matching title/class/pid/app filters (timeout_ms, default 10000) and activate it so keys go to it.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn workspace_focus_matching_window(&self, Parameters(p): Parameters<TargetedWindowParams>) -> CallToolResult {
        if let Some(b) = self.guard() {
            return b;
        }
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(10_000)) {
            Ok(w) => self.step(&id, json!({"action": "focus_window", "window_id": w.window_id})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_close_matching_window", description = "Wait for a window matching title/class/pid/app filters (timeout_ms, default 10000) and ask it to close. dry_run=true returns the window without closing it.", annotations(destructive_hint = true, open_world_hint = false))]
    fn workspace_close_matching_window(&self, Parameters(p): Parameters<TargetedWindowParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(10_000)) {
            Ok(w) if p.dry_run.unwrap_or(false) => text(json!({"dry_run": true, "would_close": w})),
            Ok(w) => self.step(&id, json!({"action": "close_window", "window_id": w.window_id})),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ profiles

    #[tool(name = "profile_list", description = "Saved workspace profiles (size, cwd, env, setup commands, startup apps) and the JSON file they live in.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_list(&self) -> CallToolResult {
        match crate::profile::list() {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_get", description = "One saved workspace profile by id.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_get(&self, Parameters(p): Parameters<ProfileIdParams>) -> CallToolResult {
        match crate::profile::get(&p.id) {
            Ok(v) => text(json!({"profile": v})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_template", description = "A starter profile, not saved: edge or chrome (a workspace-owned browser with DevTools, profile folder in the workspace state folder), browser-session (a browser on a given profile folder with its logins; use a copy, not the folder the user's browser has open), project-dev (commands start in host_path) or app (host_path = program). Save it with profile_put.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_template(&self, Parameters(p): Parameters<ProfileTemplateParams>) -> CallToolResult {
        match crate::profile::template(&p.kind, p.id, p.host_path, p.browser_path, p.user_data_dir) {
            Ok(v) => {
                let warnings = crate::profile::validate(&v, &self.perms).unwrap_or_else(|e| vec![e.to_string()]);
                text(json!({"profile": v, "warnings": warnings, "saved": false}))
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_put", description = "Save a workspace profile. An existing id is refused unless replace=true. dry_run=true checks it (shape, app allowlist) and shows what would be saved without writing. In commands, cwd and env, {workspace_dir} becomes the workspace's state folder.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn profile_put(&self, Parameters(p): Parameters<ProfilePutParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match crate::profile::put(p.profile, p.replace.unwrap_or(false), p.dry_run.unwrap_or(false), &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_delete", description = "Delete a saved workspace profile. dry_run=true returns the profile that would be deleted.", annotations(destructive_hint = true, idempotent_hint = true, open_world_hint = false))]
    fn profile_delete(&self, Parameters(p): Parameters<ProfileDeleteParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match crate::profile::delete(&p.id, p.dry_run.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_open_profile", description = "Start a workspace from a saved profile in one call: create the hidden desktop (acknowledge_hidden_workspace=true), run the profile's setup commands (each waited for; a failing one stops the rest), then launch its startup apps and wait for their windows. dry_run=true shows what would start and run without creating anything.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_open_profile(&self, Parameters(p): Parameters<OpenProfileParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        let id = id_of(&p.id);
        match self.open_profile(&id, &p) {
            Ok((v, true)) => text(v),
            Ok((v, false)) => CallToolResult::error(vec![ContentBlock::text(serde_json::to_string_pretty(&v).unwrap_or_default())]),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ agent UX

    #[tool(name = "mcp_agent_context", description = "One compact, read-only snapshot to orient before acting: live control mode, permissions, workspaces, and for the chosen workspace its apps, windows, active window, browser pages, private clipboard size and recent events, plus saved profiles and recipe count and what to call next.", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_agent_context(&self, Parameters(p): Parameters<AgentContextParams>) -> CallToolResult {
        text(self.agent_context(&p.workspace_id.unwrap_or_else(|| DEFAULT_ID.to_string()), p.browser_timeout_ms.unwrap_or(1500)))
    }

    #[tool(name = "mcp_action_catalog", description = "Every tool of this server with its annotations (read-only, destructive, idempotent, open-world), whether it takes dry_run, and how the live control mode treats it (allowed, blocked when paused/read_only, or allowed with dry_run). Use it to decide what needs the user's approval.", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_action_catalog(&self) -> CallToolResult {
        text(action_catalog())
    }

    #[tool(name = "workspace_cleanup_stale", description = "Remove the state folders of stale workspaces (stopped, or desktop gone with no app left), ending leftover processes of their job. Live workspaces and folders that are not workspaces are left alone. dry_run=true lists what would be removed.", annotations(destructive_hint = true, idempotent_hint = true, open_world_hint = false))]
    fn workspace_cleanup_stale(&self, Parameters(p): Parameters<CleanupParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match ws::cleanup_stale(p.id.as_deref(), p.dry_run.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ terminals

    #[tool(name = "workspace_run_in_terminal", description = "Start a program (or a shell) in a terminal inside the workspace: a Windows pseudo console (ConPTY) owned by the workspace daemon, with no window, so focus never matters. Returns terminal_id and app_id plus the first screen as text; then use workspace_terminal_read (exact screen text) and workspace_terminal_input (text and keys) instead of screenshots. The app allowlist applies; dry_run=true only checks and shows the command line. Output is also kept as the app's log (workspace_read_app_log).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_run_in_terminal(&self, Parameters(p): Parameters<RunInTerminalParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        if p.dry_run.unwrap_or(false) {
            return match crate::term::program_of(&step_of("run_in_terminal", &p)).and_then(|(exe, args)| ws::command_line(&exe, &args, &self.perms)) {
                Ok(line) => text(json!({"dry_run": true, "would_run": line, "terminal_id": p.terminal_id, "cwd": p.cwd, "size": [p.cols.unwrap_or(120), p.rows.unwrap_or(30)], "backend": "ConPTY in the workspace daemon"})),
                Err(e) => fail(e),
            };
        }
        let mut s = step_of("run_in_terminal", &p);
        if let Some(ms) = p.timeout_ms {
            s["wait_ms"] = json!(ms);
        }
        self.step(&id_of(&p.id), s)
    }

    #[tool(name = "workspace_terminal_read", description = "Read the screen of a workspace terminal as exact text (lines, cursor, size, title, whether the program still runs and its exit code), from the VT screen model kept by the workspace daemon. TUI state as text instead of a picture. preserve_trailing_spaces=true pads lines to the console width; wait_ms waits for output first.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_terminal_read(&self, Parameters(p): Parameters<TerminalReadParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::open(&id).and_then(|(m, _)| crate::daemon::ensure(&m)).and_then(|_| actions::via_daemon(&id, &step_of("terminal_read", &p))) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_terminal_input", description = "Send literal text and/or a batch of keys to a workspace terminal, straight into its console input (no window focus involved). Keys use tmux send-keys names: Enter, Escape, Tab, Space, BSpace, Delete, Up/Down/Left/Right, Home, End, PageUp, PageDown, F1-F12, C-c (or ctrl+c), M-x. delay_ms pauses between keys. Then workspace_terminal_read (with wait_ms) shows the result.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_terminal_input(&self, Parameters(p): Parameters<TerminalInputParams>) -> CallToolResult {
        self.step(&id_of(&p.id), step_of("terminal_input", &p))
    }

    // ------------------------------------------------------------ app logs

    #[tool(name = "workspace_read_app_log", description = "Read the end of stdout and/or stderr of an app started in the workspace (workspace_launch_app, workspace_run_app, a terminal's console output, profile apps). Logs stay in the workspace state folder, so this works after the app ended and after workspace_stop, until workspace_cleanup_stale removes the folder.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_read_app_log(&self, Parameters(p): Parameters<ReadAppLogParams>) -> CallToolResult {
        match ws::read_app_log(&id_of(&p.id), &p.app_id, p.stream.as_deref().unwrap_or("both"), p.tail_bytes.unwrap_or(ws::TAIL_DEFAULT)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_wait_app", description = "Wait until an app of the workspace exits, or until timeout_ms (default 30000). Returns its exit code. kill_on_timeout=true ends it when the time is up (blocked while paused or read_only).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_wait_app(&self, Parameters(p): Parameters<WaitAppParams>) -> CallToolResult {
        let kill = p.kill_on_timeout.unwrap_or(false);
        if kill {
            if let Some(b) = self.guard() {
                return b;
            }
        }
        let id = id_of(&p.id);
        let r = (|| -> anyhow::Result<Value> {
            let m = ws::load(&id)?;
            let a = ws::live_app(&m, &p.app_id)?;
            let t0 = std::time::Instant::now();
            let timeout = p.timeout_ms.unwrap_or(30_000);
            let mut code = if a.runs() { win::wait_pid(a.pid, timeout).unwrap_or(None) } else { None };
            let ended = !a.runs();
            if ended && code.is_none() && a.kind == "terminal" {
                // the daemon still holds the terminal's process handle
                code = actions::via_daemon(&id, &json!({"action": "terminal_read", "terminal_id": a.name})).ok().and_then(|v| v["exit_code"].as_u64()).map(|c| c as u32);
            }
            let mut killed = false;
            if !ended && kill {
                killed = a.end();
                ws::event(&id, "kill_app", json!({"app_id": a.app_id, "pid": a.pid, "reason": "wait_app timeout"}));
            }
            Ok(json!({"app_id": a.app_id, "name": a.name, "pid": a.pid, "exited": ended, "exit_code": code, "timed_out": !ended, "killed_on_timeout": killed, "ms": t0.elapsed().as_millis() as u64}))
        })();
        match r {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ orientation

    #[tool(name = "mcp_session_brief", description = "A short read-only brief for this session: permission ceiling, live control mode, whether this machine is ready, how many workspaces, profiles and recipes exist, and the next tools to call with approval and open-world hints.", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_session_brief(&self, Parameters(_p): Parameters<AgentContextParams>) -> CallToolResult {
        let profiles = crate::profile::list().ok().and_then(|v| v["profiles"].as_array().map(|a| a.len())).unwrap_or(0);
        text(crate::ux::session_brief(&self.perms, &control_mode(), &doctor(), &ws::list(), profiles, recipes::list(&recipes::book_dir(None)).len()))
    }

    #[tool(name = "mcp_task_plan", description = "A read-only plan for a kind of task (app QA, a website or shopping job, a terminal/TUI job, looking at something, cleanup): which tools in which order, which previews to run first, where to stop for the user's approval (cart changes, checkout, payments), and what evidence to keep. Nothing runs.", annotations(read_only_hint = true, open_world_hint = false))]
    fn mcp_task_plan(&self, Parameters(p): Parameters<crate::ux::TaskPlanParams>) -> CallToolResult {
        text(crate::ux::task_plan(&p, &control_mode()))
    }

    #[tool(name = "workspace_guardrails", description = "Machine-readable rules for every action: what is allowed, what is blocked, what needs the user's acknowledgement and the exact parameter for it; which tools take dry_run; how live control (active, read_only, paused) and the app allowlist apply; when typed text is recorded; timeouts.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_guardrails(&self, Parameters(_p): Parameters<AgentContextParams>) -> CallToolResult {
        text(crate::ux::guardrails(&action_catalog()))
    }

    // ------------------------------------------------------------ profiles (round 2)

    #[tool(name = "profile_path", description = "The JSON file saved workspace profiles live in.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_path(&self) -> CallToolResult {
        let p = crate::profile::path();
        text(json!({"path": p, "exists": p.exists()}))
    }

    #[tool(name = "profile_check", description = "Preflight a saved profile against this machine before starting it: each setup command and startup app found, allowed by the app allowlist, not a Store app; browser profile folders; session readiness; warnings; and what must be acknowledged.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_check(&self, Parameters(p): Parameters<ProfileIdParams>) -> CallToolResult {
        match crate::profile::get(&p.id) {
            Ok(prof) => text(crate::profile::check(&prof, &self.perms)),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_validate", description = "Validate a profile JSON file without saving it: the parsed profile plus the same preflight as profile_check.", annotations(read_only_hint = true, open_world_hint = false))]
    fn profile_validate(&self, Parameters(p): Parameters<ProfileValidateParams>) -> CallToolResult {
        match crate::profile::validate_file(&p.json_path, &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_import", description = "Save a profile from a JSON file. An existing id is refused unless replace=true. dry_run=true checks it and shows what would be saved.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn profile_import(&self, Parameters(p): Parameters<ProfileImportParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match crate::profile::import(&p.json_path, p.replace.unwrap_or(false), p.dry_run.unwrap_or(false), &self.perms) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "profile_export", description = "Return one saved profile; with output_path also write it as pretty JSON (a folder gets <id>.json; missing folders are created; an existing file needs replace=true).", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn profile_export(&self, Parameters(p): Parameters<ProfileExportParams>) -> CallToolResult {
        if p.output_path.is_some() {
            if let Some(b) = self.guard() {
                return b;
            }
        }
        match crate::profile::export(&p.id, p.output_path.as_deref(), p.replace.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_run_profile_setup", description = "Run the setup commands of a saved profile in an already running workspace, in order (wait=true, the default, waits for each and stops at the first that fails). dry_run=true shows the command lines without running them.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_run_profile_setup(&self, Parameters(p): Parameters<ProfileSetupParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match self.profile_setup(&id_of(&p.id), &p) {
            Ok((v, true)) => text(v),
            Ok((v, false)) => CallToolResult::error(vec![ContentBlock::text(serde_json::to_string_pretty(&v).unwrap_or_default())]),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_launch_profile_apps", description = "Launch the startup apps of a saved profile in an already running workspace, waiting for each app's first window (wait_window, default true) and optionally capturing it (screenshot_window). dry_run=true shows the command lines without starting anything.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_launch_profile_apps(&self, Parameters(p): Parameters<ProfileLaunchParams>) -> CallToolResult {
        if let Some(b) = self.guard_unless(p.dry_run) {
            return b;
        }
        match self.profile_apps(&id_of(&p.id), &p) {
            Ok((v, shots, ok)) => with_images(v, &shots, ok),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ inspection

    #[tool(name = "workspace_manifest", description = "The saved workspace manifest from disk (id, session_id, desktop, job, size, apps with their log files, event sequence), for live or stopped workspaces, without contacting the daemon.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_manifest(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::load(&id) {
            Ok(m) => text(json!({"path": ws::dir(&id).join("manifest.json"), "manifest": m})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_artifacts", description = "Files a workspace left in its state folder: manifest, event log, private clipboard, pointer, app logs, run outputs, screenshots and the browser profile. existing_only=true lists only what exists now.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_artifacts(&self, Parameters(p): Parameters<ArtifactsParams>) -> CallToolResult {
        match ws::artifacts(&id_of(&p.id), p.existing_only.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_env", description = "The environment that ties a program to the workspace (every app started in it gets these): AGENT_WORKSPACE_ID, _SESSION_ID, _RUNTIME_DIR, _DESKTOP (pass it as STARTUPINFO.lpDesktop to start a program there yourself) and _PIPE (the daemon's named pipe). Windows has no DISPLAY.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_env(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match ws::load(&id_of(&p.id)) {
            Ok(m) => {
                let env: Map<String, Value> = ws::attach_env(&m).into_iter().map(|(k, v)| (k, json!(v))).collect();
                text(json!({"id": m.id, "env": env, "job": m.job, "live": !m.stopped && win::open_desktop(&m.desktop).is_ok()}))
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_ipc_info", description = "How the workspace daemon is reached: named pipe, protocol (one JSON request per line, one JSON answer per line, UTF-8), request shapes, session_id, and whether the daemon answers now.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_ipc_info(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::load(&id) {
            Ok(m) => {
                let ping = crate::daemon::call(&id, &json!({"ping": 1}), std::time::Duration::from_millis(300)).ok();
                text(json!({
                    "id": id,
                    "session_id": m.session_id,
                    "transport": "Windows named pipe",
                    "pipe": crate::daemon::pipe_name(&id),
                    "framing": "newline-delimited JSON, one request and one answer per line",
                    "encoding": "UTF-8",
                    "protocol_version": 1,
                    "requests": [{"ping": 1}, {"step": {"action": "<a workspace_batch step>"}}],
                    "answers": [{"ok": true, "pid": "<daemon pid>"}, {"ok": true, "detail": "<step result>"}, {"ok": false, "error": "<message>"}],
                    "daemon": ping.map(|v| json!({"answering": true, "pid": v["pid"]})).unwrap_or(json!({"answering": false})),
                    "note": "the daemon runs on the workspace desktop and inside its job; the pipe is reachable by this user only"
                }))
            }
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ per-window input and pointer

    #[tool(name = "workspace_click_window", description = "Click at a point relative to a workspace window's top-left corner (window_id, or title/class/pid/app filters; timeout_ms waits for it). button 1 left, 2 middle, 3 right; count 2 double-clicks. In a WPF window a single left click presses the control under the point.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_click_window(&self, Parameters(p): Parameters<ClickWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "click", "x": p.x, "y": p.y, "button": p.button.unwrap_or(1), "count": p.count.unwrap_or(1), "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_drag_window", description = "Drag with the left button between two points relative to a workspace window's top-left corner.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_drag_window(&self, Parameters(p): Parameters<DragWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "drag", "from_x": p.from_x, "from_y": p.from_y, "to_x": p.to_x, "to_y": p.to_y, "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_scroll_window", description = "Scroll the wheel at a point relative to a workspace window: direction up, down, left or right; amount in wheel ticks (default 3).", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_scroll_window(&self, Parameters(p): Parameters<ScrollWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "scroll", "x": p.x, "y": p.y, "direction": p.direction, "amount": p.amount.unwrap_or(3), "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_key_window", description = "Press a key or chord (\"enter\", \"ctrl+s\", \"alt+f4\") in a given workspace window (its focused control). Prefer app (the app_id from launch) because titles change.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_key_window(&self, Parameters(p): Parameters<KeyWindowParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(0)) {
            Ok(w) => self.step(&id, json!({"action": "key", "key": p.key, "window_id": w.window_id})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_type_window", description = "Type Unicode text into the focused control of a given workspace window.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_type_window(&self, Parameters(p): Parameters<TypeWindowParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(0)) {
            Ok(w) => self.step(&id, json!({"action": "type", "text": p.text, "window_id": w.window_id})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_paste_window", description = "Paste text into the focused control of a given workspace window, without the shared Windows clipboard (as workspace_paste_text); the text also becomes the workspace clipboard. key is accepted for Linux compatibility and ignored: no paste chord is sent.", annotations(destructive_hint = false, open_world_hint = false))]
    fn workspace_paste_window(&self, Parameters(p): Parameters<PasteWindowParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(0)) {
            Ok(w) => self.step(&id, json!({"action": "paste", "text": p.text, "method": p.method, "window_id": w.window_id})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_move_pointer", description = "Move the workspace's pointer to a workspace point without clicking (the window under it gets a mouse move, for hover effects). The user's real cursor never moves.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn workspace_move_pointer(&self, Parameters(p): Parameters<PointerParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "move", "x": p.x, "y": p.y}))
    }

    #[tool(name = "workspace_move_pointer_window", description = "Move the workspace's pointer to a point relative to a workspace window, without clicking.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn workspace_move_pointer_window(&self, Parameters(p): Parameters<PointerWindowParams>) -> CallToolResult {
        self.step(&id_of(&p.id), json!({"action": "move", "x": p.x, "y": p.y, "window": wm_json(&p.window), "timeout_ms": p.timeout_ms}))
    }

    #[tool(name = "workspace_pointer", description = "Where the workspace's pointer is: the point the last click, move, drag or scroll went to (a hidden desktop has no cursor of its own, and the real cursor is the user's), with the window under it.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_pointer(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        let id = id_of(&p.id);
        let mut v = ws::pointer(&id);
        if let (Some(x), Some(y), Ok((_m, d))) = (v["x"].as_i64(), v["y"].as_i64(), ws::open(&id)) {
            v["window"] = win::top_window_at(&d, x as i32, y as i32).map(|h| json!(win::info(h, 0))).unwrap_or(Value::Null);
        }
        text(v)
    }

    #[tool(name = "workspace_resize_window", description = "Resize a workspace window (width and height in pixels), keeping its position.", annotations(destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    fn workspace_resize_window(&self, Parameters(p): Parameters<ResizeWindowParams>) -> CallToolResult {
        let id = id_of(&p.id);
        match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(0)) {
            Ok(w) => self.step(&id, json!({"action": "resize_window", "window_id": w.window_id, "width": p.width, "height": p.height})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_screenshot_window", description = "Picture of one workspace window (window_id or title/class/pid/app filters; timeout_ms waits for it).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_screenshot_window(&self, Parameters(p): Parameters<ScreenshotWindowParams>) -> CallToolResult {
        let id = id_of(&p.id);
        let wm = match ws::wait_window(&id, &p.window, p.timeout_ms.unwrap_or(0)) {
            Ok(w) => WindowMatch { window_id: Some(w.window_id), ..Default::default() },
            Err(e) => return fail(e),
        };
        match ws::screenshot(&id, Some(&wm), p.max_width, p.output_path) {
            Ok(s) => with_images(shot_meta(&s), std::slice::from_ref(&s), true),
            Err(e) => fail(e),
        }
    }

    // ------------------------------------------------------------ viewers

    #[tool(name = "workspace_list_viewers", description = "Viewer windows this program opened on the user's screen (workspace_open_viewer), from its own registry: workspace, pid, and whether each still runs (stale rows included).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_list_viewers(&self, Parameters(p): Parameters<ViewerParams>) -> CallToolResult {
        text(json!({"viewers": crate::viewer::registry(p.id.as_deref()).into_iter().map(|(_, v)| v).collect::<Vec<_>>()}))
    }

    #[tool(name = "workspace_close_viewer", description = "Close the registered viewers of a workspace (id) or all of them (all=true), and drop stale registry rows. Only pids that still run this program are closed. dry_run=true shows what would close.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_close_viewer(&self, Parameters(p): Parameters<ViewerParams>) -> CallToolResult {
        match crate::viewer::close(p.id.as_deref(), p.all.unwrap_or(false), p.dry_run.unwrap_or(false)) {
            Ok(v) => text(v),
            Err(e) => fail(e),
        }
    }
}

impl Server {
    fn profile_setup(&self, id: &str, p: &ProfileSetupParams) -> anyhow::Result<(Value, bool)> {
        use crate::profile::{env_pairs, expand};
        let prof = crate::profile::get(&p.profile)?;
        crate::profile::validate(&prof, &self.perms)?;
        let cwd_of = |own: &Option<String>| own.clone().or_else(|| prof.cwd.clone()).map(|c| expand(&c, id));
        let argv = |cmd: &[String]| cmd.iter().map(|a| expand(a, id)).collect::<Vec<_>>();
        if p.dry_run.unwrap_or(false) {
            ws::open(id)?;
            let v: Vec<Value> = prof.setup_commands.iter().map(|c| json!({"name": c.name, "command": argv(&c.command), "cwd": cwd_of(&c.cwd)})).collect();
            return Ok((json!({"dry_run": true, "profile": prof.id, "would_run": v}), true));
        }
        let wait = p.wait.unwrap_or(true);
        let mut out = vec![];
        let mut ok = true;
        for c in &prof.setup_commands {
            let a = argv(&c.command);
            let timeout = if wait { p.timeout_ms.unwrap_or(60_000) } else { 0 };
            match ws::run_app(id, &a[0], &a[1..], cwd_of(&c.cwd).as_deref(), &env_pairs(&prof.env, &c.env, id), c.name.clone(), timeout, 4096, p.kill_on_timeout.unwrap_or(false), &self.perms) {
                Ok(v) => {
                    let good = !wait || v["succeeded"] == true;
                    out.push(json!({"name": c.name, "app_id": v["app"]["app_id"], "exit_code": v["exit_code"], "succeeded": v["succeeded"], "still_running": v["still_running"], "ms": v["ms"], "stdout": v["stdout"], "stderr": v["stderr"]}));
                    if !good {
                        ok = false;
                        break;
                    }
                }
                Err(e) => {
                    out.push(json!({"name": c.name, "error": e.to_string()}));
                    ok = false;
                    break;
                }
            }
        }
        Ok((json!({"ok": ok, "profile": prof.id, "waited": wait, "setup": out}), ok))
    }

    fn profile_apps(&self, id: &str, p: &ProfileLaunchParams) -> anyhow::Result<(Value, Vec<Shot>, bool)> {
        use crate::profile::{env_pairs, expand};
        let prof = crate::profile::get(&p.profile)?;
        crate::profile::validate(&prof, &self.perms)?;
        let cwd_of = |own: &Option<String>| own.clone().or_else(|| prof.cwd.clone()).map(|c| expand(&c, id));
        let argv = |cmd: &[String]| cmd.iter().map(|a| expand(a, id)).collect::<Vec<_>>();
        if p.dry_run.unwrap_or(false) {
            ws::open(id)?;
            let v: Vec<Value> = prof.startup_apps.iter().map(|a| json!({"name": a.name, "command": argv(&a.command), "cwd": cwd_of(&a.cwd), "software_render": a.software_render})).collect();
            return Ok((json!({"dry_run": true, "profile": prof.id, "would_launch": v}), vec![], true));
        }
        let mut apps = vec![];
        let mut shots = vec![];
        let mut ok = true;
        for a in &prof.startup_apps {
            let v = argv(&a.command);
            match ws::launch(id, &v[0], &v[1..], cwd_of(&a.cwd).as_deref(), a.name.clone(), a.software_render, &self.perms, &env_pairs(&prof.env, &a.env, id)) {
                Ok(app) => {
                    let mut window = Value::Null;
                    if p.wait_window.unwrap_or(true) || p.screenshot_window.unwrap_or(false) {
                        let wm = WindowMatch { pid: Some(app.pid), ..Default::default() };
                        if let Ok(w) = ws::wait_window(id, &wm, p.window_timeout_ms.unwrap_or(20_000)) {
                            if p.screenshot_window.unwrap_or(false) {
                                let one = WindowMatch { window_id: Some(w.window_id), ..Default::default() };
                                if let Ok(s) = ws::screenshot(id, Some(&one), Some(1280), None) {
                                    shots.push(s);
                                }
                            }
                            window = json!(w);
                        }
                    }
                    apps.push(json!({"app": app, "window": window}));
                }
                Err(e) => {
                    apps.push(json!({"name": a.name, "error": e.to_string()}));
                    ok = false;
                }
            }
        }
        Ok((json!({"ok": ok, "profile": prof.id, "apps": apps, "screenshots": shots.iter().map(shot_meta).collect::<Vec<_>>()}), shots, ok))
    }
}

impl Server {
    fn open_profile(&self, id: &str, p: &OpenProfileParams) -> anyhow::Result<(Value, bool)> {
        use crate::profile::{env_pairs, expand};
        let prof = crate::profile::get(&p.profile)?;
        let warnings = crate::profile::validate(&prof, &self.perms)?;
        let cwd_of = |own: &Option<String>| own.clone().or_else(|| prof.cwd.clone()).map(|c| expand(&c, id));
        let argv = |cmd: &[String]| cmd.iter().map(|a| expand(a, id)).collect::<Vec<_>>();
        if p.dry_run.unwrap_or(false) {
            let setup: Vec<Value> = prof.setup_commands.iter().map(|c| json!({"name": c.name, "command": argv(&c.command), "cwd": cwd_of(&c.cwd)})).collect();
            let apps: Vec<Value> = prof.startup_apps.iter().map(|a| json!({"name": a.name, "command": argv(&a.command), "cwd": cwd_of(&a.cwd), "software_render": a.software_render})).collect();
            return Ok((json!({"dry_run": true, "workspace": {"id": id, "width": p.width.or(prof.width), "height": p.height.or(prof.height), "state_dir": ws::dir(id)}, "run_setup": p.run_setup.unwrap_or(true), "setup_commands": setup, "startup_apps": apps, "warnings": warnings, "needs": "acknowledge_hidden_workspace=true"}), true));
        }
        if !p.acknowledge_hidden_workspace.unwrap_or(false) {
            anyhow::bail!("set acknowledge_hidden_workspace=true to create a hidden, agent-controlled desktop");
        }
        if let Some(why) = ws::user_stop(id).filter(|_| p.user_agreed != Some(true)) {
            anyhow::bail!(why);
        }
        let lost = crate::viewer::was_lost(id);
        let mut warnings = warnings;
        let t0 = std::time::Instant::now();
        let (m, reused) = ws::start(id, p.purpose.clone().or_else(|| prof.description.clone()), p.width.or(prof.width), p.height.or(prof.height))?;
        let daemon = match crate::daemon::ensure(&m) {
            Ok(()) => json!("running"),
            Err(e) => json!(format!("not started: {e}")),
        };
        if p.open_viewer.unwrap_or(!reused || lost) {
            if let Err(e) = crate::viewer::spawn(id) {
                warnings.push(format!("the viewer did not open: {e}"));
            }
        }
        ws::event(id, "open_profile", json!({"profile": prof.id}));
        let mut setup = vec![];
        let mut ok = true;
        if p.run_setup.unwrap_or(true) {
            for c in &prof.setup_commands {
                let a = argv(&c.command);
                let r = ws::run_app(id, &a[0], &a[1..], cwd_of(&c.cwd).as_deref(), &env_pairs(&prof.env, &c.env, id), c.name.clone(), p.setup_timeout_ms.unwrap_or(60_000), 4096, p.setup_kill_on_timeout.unwrap_or(false), &self.perms);
                match r {
                    Ok(v) => {
                        let good = v["succeeded"] == true;
                        setup.push(json!({"name": c.name, "exit_code": v["exit_code"], "succeeded": good, "ms": v["ms"], "stdout": v["stdout"], "stderr": v["stderr"]}));
                        if !good {
                            ok = false;
                            break;
                        }
                    }
                    Err(e) => {
                        setup.push(json!({"name": c.name, "error": e.to_string()}));
                        ok = false;
                        break;
                    }
                }
            }
        }
        let mut apps = vec![];
        if ok {
            for a in &prof.startup_apps {
                let v = argv(&a.command);
                match ws::launch(id, &v[0], &v[1..], cwd_of(&a.cwd).as_deref(), a.name.clone(), a.software_render, &self.perms, &env_pairs(&prof.env, &a.env, id)) {
                    Ok(app) => {
                        let window = if p.startup_wait_window.unwrap_or(true) {
                            let wm = WindowMatch { pid: Some(app.pid), ..Default::default() };
                            ws::wait_window(id, &wm, p.startup_window_timeout_ms.unwrap_or(20_000)).map(|w| json!(w)).unwrap_or(Value::Null)
                        } else {
                            Value::Null
                        };
                        apps.push(json!({"app": app, "window": window}));
                    }
                    Err(e) => {
                        apps.push(json!({"name": a.name, "error": e.to_string()}));
                        ok = false;
                    }
                }
            }
        }
        Ok((json!({"ok": ok, "id": id, "profile": prof.id, "reused": reused, "size": [m.width, m.height], "daemon": daemon, "setup": setup, "apps": apps, "warnings": warnings, "ms": t0.elapsed().as_millis() as u64, "next": "workspace_observe, or workspace_browser_snapshot for a browser profile"}), ok))
    }

    fn agent_context(&self, id: &str, browser_ms: u64) -> Value {
        let c = control();
        let mut out = json!({
            "control": {"mode": c.mode, "reason": c.reason, "actions_allowed": c.mode == "active"},
            "permissions": {"configured": self.perms.configured, "restricted": self.perms.restricted, "apps": self.perms.apps},
            "workspaces": ws::list(),
            "profiles": crate::profile::list().ok().and_then(|v| v["profiles"].as_array().map(|a| a.iter().map(|p| p["id"].clone()).collect::<Vec<_>>())).unwrap_or_default(),
            "recipes": recipes::list(&recipes::book_dir(None)).len(),
            "workspace_id": id,
        });
        match ws::load(id) {
            Ok(m) => {
                let live = !m.stopped && win::open_desktop(&m.desktop).is_ok();
                let apps: Vec<Value> = m.apps.iter().filter(|a| a.runs()).map(|a| json!({"app_id": a.app_id, "name": a.name, "pid": a.pid})).collect();
                let windows: Vec<Value> = if live {
                    win::open_desktop(&m.desktop).map(|d| win::list_windows(&d, false).into_iter().take(15).map(|w| json!({"window_id": w.window_id, "title": w.title, "class": w.class, "pid": w.pid, "minimized": w.minimized})).collect()).unwrap_or_default()
                } else {
                    vec![]
                };
                let active = if live { actions::via_daemon(id, &json!({"action": "active_window"})).or_else(|_| actions::active_window(id)).ok().map(|v| json!({"window_id": v["active_window"]["window_id"], "focus_class": v["focus"]["class"]})) } else { None };
                let browsers: Vec<Value> = crate::browser::list(&m)
                    .into_iter()
                    .map(|b| {
                        let pages = b.port.and_then(|_| crate::browser::targets(&b, std::time::Duration::from_millis(browser_ms)).ok());
                        json!({"app_id": b.app_id, "running": pages.is_some(), "pages": pages.map(|ts| ts.into_iter().map(|t| json!({"target_id": t["target_id"], "title": t["title"], "url": t["url"]})).collect::<Vec<_>>())})
                    })
                    .collect();
                let events: Vec<Value> = ws::events(id, 0, 10)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| json!({"sequence": e["sequence"], "kind": e["kind"], "action": e["detail"]["step"]["action"], "ok": e["detail"]["ok"], "ms": e["detail"]["ms"], "error": e["detail"]["error"]}))
                    .collect();
                let clip = ws::get_clipboard(id).map(|t| t.chars().count()).unwrap_or(0);
                out["workspace"] = json!({"live": live, "stopped": m.stopped, "purpose": m.purpose, "size": [m.width, m.height], "apps": apps, "windows": windows, "active": active, "browsers": browsers, "clipboard_chars": clip, "event_sequence": m.event_seq, "recent_events": events});
                out["next"] = json!(if c.mode != "active" {
                    "The user paused or set read-only: look only, tell the user, wait for them to resume."
                } else if !live {
                    "workspace_start (acknowledge_hidden_workspace=true) or workspace_open_profile"
                } else {
                    "workspace_observe, then workspace_batch; browser pages: workspace_browser_snapshot"
                });
            }
            Err(_) => {
                out["workspace"] = Value::Null;
                out["next"] = json!("workspace_doctor, recipe_list, then workspace_start or workspace_open_profile");
            }
        }
        out
    }
}

fn action_catalog() -> Value {
    let mut list: Vec<Value> = Server::tool_router()
        .list_all()
        .into_iter()
        .map(|t| {
            let a = t.annotations.clone().unwrap_or_default();
            let ro = a.read_only_hint.unwrap_or(false);
            let dry = t.input_schema.get("properties").and_then(|p| p.get("dry_run")).is_some();
            let control = if let Some((_, c)) = PARTIAL.iter().find(|(n, _)| *n == t.name.as_ref()) {
                c
            } else if ro || UNGUARDED.contains(&t.name.as_ref()) {
                "allowed"
            } else if dry {
                "blocked_when_paused_or_read_only_unless_dry_run"
            } else {
                "blocked_when_paused_or_read_only"
            };
            json!({
                "name": t.name,
                "action_type": if ro { "read" } else if a.destructive_hint.unwrap_or(true) { "destructive" } else { "mutating" },
                "read_only": ro,
                "destructive": !ro && a.destructive_hint.unwrap_or(true),
                "idempotent": a.idempotent_hint.unwrap_or(false),
                "open_world": a.open_world_hint.unwrap_or(true),
                "dry_run": dry,
                "live_control": control,
            })
        })
        .collect();
    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json!({"control_mode": control().mode, "tool_count": list.len(), "tools": list})
}

#[tool_handler(
    name = "agent-workspace-windows",
    instructions = "First, in every conversation: call guide_list and read (guide_read) the guide that fits the user's request; follow it, it was written for this user and computer (a guide's references/x.md files are read with guide_read name+file). A Windows desktop of the agent's own: apps run there, and the user's mouse and keyboard stay theirs. The user watches it in a small window that opens with the workspace and has Pause and Stop; give workspace_start a purpose in the user's language, it is shown there. When the user stopped the workspace, ask before you start it again. Start with workspace_doctor and recipe_list. guide_search finds the section for the task at hand; use it before each kind of task and when something fails. Revit: its drawing area is blank in screenshots, so see it with workspace_look (or a look step at the end of a batch) and use keyboard shortcuts through keys steps before ribbon clicks. Give every batch a goal: one that works is kept as a recipe by itself. note_add keeps what you learned. workspace_start (acknowledge_hidden_workspace=true), workspace_launch_app (software_render=true for WPF apps such as Revit), then work in rounds: workspace_observe once, plan several steps, run them with workspace_batch, look at the one screenshot it returns. workspace_click works on what the screenshot shows (divide image coordinates by its scale), ribbons included; classic controls also take key/type. In large WPF windows such as Revit click by position: finding a control by name (workspace_ui_invoke, ui_find, ui_tree) can take half a minute the first time. Web pages: workspace_open_browser, then workspace_browser_snapshot/navigate/click/type/screenshot (DevTools; works without the window painting). Text goes in with workspace_paste_text; the Windows clipboard is the user's, and the workspace has its own (workspace_set_clipboard/get_clipboard): ctrl+c, ctrl+x and ctrl+v sent as keys use that one, but an app's own Copy and Paste menus and buttons use the user's, so leave them alone. Console commands: workspace_run_app; interactive CLI/TUI programs: workspace_run_in_terminal, then workspace_terminal_read/terminal_input (text, no screenshots); app output: workspace_read_app_log. Typed text is logged only as its size unless a batch has recordable=true. workspace_guardrails lists the rules. mcp_agent_context orients in one call; profile_list and workspace_open_profile start saved setups. After a job that worked and may be asked for again, save it with recipe_save (from_events_since from the batch result) using {{params}}; next time use recipe_run. Repair a recipe that failed. Not a sandbox: apps act as the user. Respect mcp_control_state: when the user pauses, stop acting."
)]
impl ServerHandler for Server {
    async fn call_tool(&self, mut request: CallToolRequestParams, context: RequestContext<RoleServer>) -> Result<CallToolResponse, rmcp::ErrorData> {
        let router = Self::tool_router();
        if let Some(tool) = router.get(&request.name) {
            if let Err(e) = check_arguments(&request.name, &tool.input_schema, request.arguments.get_or_insert_default()) {
                return Ok(fail(e).into());
            }
        }
        router.call(ToolCallContext::new(self, request, context)).await
    }
}

pub async fn serve(perms: Permissions) -> anyhow::Result<()> {
    ws::restore_wpf_setting();
    Server { perms }.serve(rmcp::transport::stdio()).await?.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{app, Workspace};

    thread_local! {
        /// The live control mode for this test alone. The file is shared by all of them.
        pub static MODE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn looking_goes_on_while_the_user_has_paused_and_actions_do_not() {
        let ws = Workspace::start("paused");
        let (id, desktop) = (ws.id.clone(), ws.desktop());
        std::thread::spawn(move || win::on_desktop(&desktop, move || crate::daemon::serve(&id)));
        let said = |r: CallToolResult| (r.is_error == Some(true), r.content[0].as_text().unwrap().text.clone());
        let server = Server { perms: Permissions::default() };
        let id = Some(ws.id.clone());
        // To the console itself: Wine gives a console program no other way to it.
        actions::via_daemon(&ws.id, &json!({"action": "run_in_terminal", "terminal_id": "build", "command": ["cmd.exe", "/c", "echo built> CON & exit 7"]})).unwrap();
        for mode in ["paused", "read_only"] {
            MODE.set(Some(mode));
            let read = || said(server.workspace_terminal_read(Parameters(TerminalReadParams { id: id.clone(), terminal_id: Some("build".into()), preserve_trailing_spaces: None, wait_ms: Some(300), attributes: None })));
            let mut screen = read();
            for _ in 0..20 {
                if screen.0 || screen.1.contains("built") {
                    break;
                }
                screen = read();
            }
            assert!(!screen.0 && screen.1.contains("built"), "{mode}: {}", screen.1);
            let ended = said(server.workspace_wait_app(Parameters(WaitAppParams { id: id.clone(), app_id: "build".into(), timeout_ms: Some(5000), kill_on_timeout: None })));
            assert!(serde_json::from_str::<Value>(&ended.1).is_ok_and(|v| v["exit_code"] == 7), "{mode}: {}", ended.1);
            actions::via_daemon(&ws.id, &json!({"action": "active_window"})).unwrap();
            for step in [json!({"action": "terminal_input", "terminal_id": "build", "text": "x"}), json!({"action": "key", "key": "a"})] {
                let e = actions::via_daemon(&ws.id, &step).unwrap_err().to_string();
                assert!(e.contains(&format!("nothing was done: the user set live control to {mode}")), "{step}: {e}");
            }
            assert!(said(server.workspace_terminal_input(Parameters(TerminalInputParams { id: id.clone(), terminal_id: None, text: Some("x".into()), keys: None, delay_ms: None }))).0);
        }
    }

    #[test]
    fn a_control_file_that_cannot_be_read_is_not_a_resume() {
        use std::io::{Error, ErrorKind};
        assert_eq!(control_from(Err(Error::from(ErrorKind::NotFound))).mode, "active", "nobody ever paused");
        assert_eq!(control_from(Ok(r#"{"mode":"paused","reason":null,"updated":1}"#.into())).mode, "paused");
        for (what, file) in [("empty", Ok(String::new())), ("cut off", Ok(r#"{"mode":"pau"#.into())), ("not allowed to read", Err(Error::from(ErrorKind::PermissionDenied)))] {
            assert_ne!(control_from(file).mode, "active", "the file is {what}, and the agent may act although the user paused it");
        }
        assert_eq!(control_from(Ok(r#"{"mode":"active"}"#.into())).mode, "active");
    }

    #[test]
    fn a_misspelt_argument_is_refused_and_not_passed_over() {
        let router = Server::tool_router();
        let check = |tool: &str, args: Value| {
            let mut args = args.as_object().unwrap().clone();
            check_arguments(tool, &router.get(tool).unwrap().input_schema, &mut args).map(|_| Value::Object(args))
        };
        for (tool, args, says) in [
            ("workspace_close_window", json!({"title": "Options"}), "no field \"title\""),
            ("workspace_open_browser", json!({"dry_run": true}), "no field \"dry_run\""),
            ("workspace_wait_window", json!({"title_contains": "x", "timeout": 5}), "timeout_ms"),
            ("workspace_wait_window", json!({"title_contains": "x", "timeout_ms": -5}), "timeout_ms must be at least 0, not -5"),
            ("workspace_wait_window", json!({"title_contains": 7}), "title_contains must be text, not 7"),
            ("workspace_click", json!({"x": 1}), "needs \"y\""),
            ("workspace_batch", json!({"steps": {"action": "key"}}), "steps must be a list"),
            ("profile_put", json!({"profile": {"id": "a", "startup_apps": [{"command": "notepad.exe"}]}}), "startup_apps[0]: command must be a list, not \"notepad.exe\""),
            ("profile_put", json!({"profile": {"id": "a", "size": [800, 600]}}), "no field \"size\""),
            ("workspace_kill_app", json!({"app": "a", "app_id": "b"}), "two values"),
        ] {
            let e = check(tool, args.clone()).expect_err(&format!("{tool} {args}"));
            assert!(e.contains(says) && e.starts_with(tool), "{tool} {args}: {e}");
        }
        for (tool, args, then) in [
            ("workspace_stop", json!({"workspace_id": "b"}), json!({"id": "b"})),
            ("mcp_agent_context", json!({"id": "b"}), json!({"workspace_id": "b"})),
            ("workspace_read_app_log", json!({"app": "form"}), json!({"app_id": "form"})),
            ("workspace_kill_app", json!({"app_id": "app-1"}), json!({"app": "app-1"})),
            ("workspace_kill_app", json!({"app": "app-1", "app_id": null}), json!({"app": "app-1"})),
            ("workspace_click", json!({"x": 1, "y": 2, "window": {"title": "a"}, "pid": null}), json!({"x": 1, "y": 2, "window": {"title": "a"}, "pid": null})),
            ("recipe_run", json!({"name": "r", "params": {"anything": 1}}), json!({"name": "r", "params": {"anything": 1}})),
        ] {
            assert_eq!(check(tool, args), Ok(then), "{tool}");
        }
    }

    #[test]
    fn fields_that_a_client_adds_by_itself_are_passed_over() {
        let router = Server::tool_router();
        let check = |tool: &str, args: Value| {
            let mut args = args.as_object().unwrap().clone();
            check_arguments(tool, &router.get(tool).unwrap().input_schema, &mut args).map(|_| Value::Object(args))
        };
        for added in [json!({"wait_for_previous": true}), json!({"toolCallId": "call_1", "sessionId": "s", "chatInput": "hi", "action": "sendMessage"})] {
            for (tool, own) in [("workspace_doctor", json!({})), ("workspace_click", json!({"x": 1, "y": 2}))] {
                let mut args = own.clone();
                args.as_object_mut().unwrap().extend(added.as_object().unwrap().clone());
                assert_eq!(check(tool, args), Ok(own), "{tool} {added}");
            }
        }
        // An action of any other kind was meant for another tool.
        assert!(check("workspace_click", json!({"x": 1, "y": 2, "action": "key"})).is_err());
    }

    #[test]
    fn a_batch_says_why_it_may_not_go_on() {
        let state = |file: &str| control_from(Ok(file.into()));
        assert_eq!(blocked_by(&state(r#"{"mode":"active"}"#)), None);
        let paused = blocked_by(&state(r#"{"mode":"paused","reason":"paused from the viewer","updated":1}"#)).unwrap();
        assert!(paused.contains("the user set live control to paused") && paused.contains("paused from the viewer"), "{paused}");
        let broken = blocked_by(&state("")).unwrap();
        assert!(broken.contains("control.json cannot be read") && !broken.contains("the user set"), "nobody set it: {broken}");
    }

    #[test]
    fn waiting_by_name_means_the_start_that_still_runs() {
        // The second start handed over to the first one and ended.
        let first = ws::App { process_made: win::made(std::process::id()), ..app("app-1", "excel", std::process::id()) };
        let ws = Workspace::on_paper("waitagain", false, vec![first, app("app-2", "excel", 4_000_000_000)]);
        let wait = |app_id: &str| -> Value {
            let p = WaitAppParams { id: Some(ws.id.clone()), app_id: app_id.into(), timeout_ms: Some(50), kill_on_timeout: None };
            serde_json::from_str(&Server { perms: Permissions::default() }.workspace_wait_app(Parameters(p)).content[0].as_text().unwrap().text).unwrap()
        };
        let (by_name, by_id) = (wait("excel"), wait("app-2"));
        assert_eq!((&by_name["app_id"], &by_name["exited"]), (&json!("app-1"), &json!(false)), "{by_name}");
        assert_eq!(by_id["exited"], true, "{by_id}");
    }

    #[test]
    fn waiting_for_an_app_that_ended_leaves_its_pid_alone() {
        let mut theirs = std::process::Command::new("cmd.exe").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        let ws = Workspace::on_paper("reusedwait", false, vec![app("app-1", "excel", theirs.id())]);
        let p = WaitAppParams { id: Some(ws.id.clone()), app_id: "excel".into(), timeout_ms: Some(300), kill_on_timeout: Some(true) };
        let r = Server { perms: Permissions::default() }.workspace_wait_app(Parameters(p));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let alive = theirs.try_wait().unwrap().is_none();
        let _ = (theirs.kill(), theirs.wait());
        assert!(alive, "workspace_wait_app ended a program of the user that got the pid of an app that had ended");
        let r: Value = serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
        assert_eq!((&r["exited"], &r["killed_on_timeout"]), (&json!(true), &json!(false)), "{r}");
    }
}

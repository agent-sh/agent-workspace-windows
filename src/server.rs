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
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars::JsonSchema,
    tool, tool_handler, tool_router, ServerHandler, ServiceExt,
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
    updated: u64,
}

fn control_path() -> std::path::PathBuf {
    ws::root().join("control.json")
}

fn control() -> ControlState {
    std::fs::read_to_string(control_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(ControlState { mode: "active".into(), reason: None, updated: 0 })
}

pub fn set_control(mode: &str, reason: Option<String>) -> anyhow::Result<()> {
    std::fs::create_dir_all(ws::root())?;
    std::fs::write(control_path(), serde_json::to_vec_pretty(&ControlState { mode: mode.into(), reason, updated: ws::now() })?)?;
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
            "WPF controls ignore posted mouse clicks: use workspace_ui_invoke / ui_set_value for them.",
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
    /// Open the viewer on the user's screen so they can watch, pause or stop (default false).
    pub open_viewer: Option<bool>,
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
    /// key, keys, type, set_text, wait, wait_window, wait_window_gone, focus_window, move_window, maximize_window,
    /// close_window, launch, ui_invoke, ui_set_value, ui_read, ui_focus, ui_find, ui_wait, screenshot.
    /// Steps that target a window accept "window": {"title_contains": "..."} or "window_id"; without one they use the
    /// window of the previous step, else the top window.
    pub steps: Vec<Value>,
    /// Stop at the first failing step (default true).
    pub stop_on_error: Option<bool>,
    /// Take one screenshot after the last step (default true).
    pub screenshot: Option<bool>,
    pub max_width: Option<u32>,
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

impl Server {
    fn guard(&self) -> Option<CallToolResult> {
        let c = control();
        if c.mode == "active" {
            None
        } else {
            Some(fail(format!("the user set this workspace server to {} ({}); actions are blocked until they resume it", c.mode, c.reason.unwrap_or_default())))
        }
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

    #[tool(name = "guide_read", description = "Read a guide (its SKILL.md) or one of its files, such as references/bulk-tools.md. When a guide says 'read references/x.md', read it with this tool.", annotations(read_only_hint = true, open_world_hint = false))]
    fn guide_read(&self, Parameters(p): Parameters<GuideRead>) -> CallToolResult {
        match crate::guides::read(&p.name, p.file.as_deref()) {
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
        match ws::start(&id, p.purpose, p.width, p.height) {
            Ok((m, reused)) => {
                let daemon = match crate::daemon::ensure(&m) {
                    Ok(()) => json!("running"),
                    Err(e) => json!(format!("not started: {e}")),
                };
                let mut viewer = Value::Null;
                if p.open_viewer.unwrap_or(false) {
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
        if let Some(b) = self.guard() {
            return b;
        }
        let id = id_of(&p.id);
        let app = match ws::launch(&id, &p.command, &p.args.unwrap_or_default(), p.cwd.as_deref(), p.name, p.software_render.unwrap_or(false), &self.perms) {
            Ok(a) => a,
            Err(e) => return fail(e),
        };
        let wait = p.wait_window_ms.unwrap_or(20_000);
        let window = if wait > 0 {
            let wm = WindowMatch { pid: Some(app.pid), ..Default::default() };
            match ws::wait_window(&id, &wm, wait) {
                Ok(w) => json!(w),
                Err(_) => json!(format!("no window from pid {} yet; some programs start a second process: check workspace_list_windows", app.pid)),
            }
        } else {
            Value::Null
        };
        text(json!({"app": app, "window": window}))
    }

    #[tool(name = "workspace_list_apps", description = "Apps launched in the workspace and whether they still run.", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_list_apps(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match ws::load(&id_of(&p.id)) {
            Ok(m) => text(json!({"apps": m.apps.iter().map(|a| json!({"app_id": a.app_id, "name": a.name, "pid": a.pid, "command": a.command, "running": win::process_alive(a.pid)})).collect::<Vec<_>>()})),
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
        match ws::open(&id) {
            Ok((m, d)) => {
                let mut v = if p.window.is_empty() { win::list_windows(&d, p.include_hidden.unwrap_or(false)) } else { ws::find_windows(&m, &d, &p.window) };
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

    #[tool(name = "workspace_click", description = "Click at a point of the workspace (or of a window, when one is given). Classic Win32 controls and canvases take these clicks; WPF controls ignore them, so use workspace_ui_invoke for WPF buttons and ribbon items.", annotations(destructive_hint = false, open_world_hint = false))]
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
        match recipes::batch(&id, &p.steps, p.stop_on_error.unwrap_or(true), p.screenshot.unwrap_or(true), p.max_width, &self.perms) {
            Ok(mut out) => {
                if let Value::Object(o) = &mut out.report {
                    o.insert("events_since".into(), json!(seq_before));
                    o.insert("screenshots".into(), json!(out.shots.iter().map(shot_meta).collect::<Vec<_>>()));
                    if out.ok {
                        o.insert("save_hint".into(), json!(format!("If this is a job the user may ask for again, save it: recipe_save with from_events_since={seq_before} and {{{{params}}}} for the values that change.")));
                    }
                }
                with_images(out.report, &out.shots, out.ok)
            }
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_events", description = "The workspace event log: starts, launches and every step with its result (typed text included; the log stays on this PC).", annotations(read_only_hint = true, open_world_hint = false))]
    fn workspace_events(&self, Parameters(p): Parameters<EventsParams>) -> CallToolResult {
        match ws::events(&id_of(&p.id), p.since_sequence.unwrap_or(0), p.limit.unwrap_or(100)) {
            Ok(v) => text(json!({"events": v})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_list", description = "The recipe book: saved jobs that worked before, with when to use each, their parameters and how often they ran or failed. Read it at the start of every task; a matching recipe turns the job into one call.", annotations(read_only_hint = true, open_world_hint = false))]
    fn recipe_list(&self, Parameters(p): Parameters<RecipeDir>) -> CallToolResult {
        let dir = recipes::book_dir(p.dir.as_deref());
        text(json!({"dir": dir, "recipes": recipes::list(&dir)}))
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
        match recipes::run(&id_of(&p.id), &dir, &p.name, p.params.unwrap_or_default(), p.max_width, &self.perms) {
            Ok(out) => with_images(out.report, &out.shots, out.ok),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_save", description = "Save (or repair) a recipe: a job that worked, so next time it is one call. Give steps, or from_events_since to take every successful step logged since that event number. Put {{name}} in steps where a value changes and list it in params. Save after any job of two or more rounds that the user may ask for again.", annotations(destructive_hint = false, open_world_hint = false))]
    fn recipe_save(&self, Parameters(p): Parameters<RecipeSaveParams>) -> CallToolResult {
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
            Ok((path, r, replaced)) => text(json!({"saved": path, "replaced": replaced, "steps": r.steps.len(), "params": r.params})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "recipe_delete", description = "Delete a recipe that is wrong for good (confirm=true).", annotations(destructive_hint = true, open_world_hint = false))]
    fn recipe_delete(&self, Parameters(p): Parameters<RecipeDeleteParams>) -> CallToolResult {
        if !p.confirm {
            return fail("set confirm=true to delete");
        }
        match recipes::delete(&recipes::book_dir(p.dir.as_deref()), &p.name) {
            Ok(d) => text(json!({"deleted": d})),
            Err(e) => fail(e),
        }
    }

    #[tool(name = "workspace_open_viewer", description = "Open a small window on the user's own screen that shows the workspace live, with Pause, Resume and Stop. The user can watch the agent work without it touching their mouse.", annotations(destructive_hint = false, open_world_hint = true))]
    fn workspace_open_viewer(&self, Parameters(p): Parameters<IdOnly>) -> CallToolResult {
        match crate::viewer::spawn(&id_of(&p.id)) {
            Ok(pid) => text(json!({"viewer_pid": pid})),
            Err(e) => fail(e),
        }
    }
}

#[tool_handler(
    name = "agent-workspace-windows",
    instructions = "First, in every conversation: call guide_list and read (guide_read) the guide that fits the user's request; follow it, it was written for this user and computer (a guide's references/x.md files are read with guide_read name+file). Hidden Windows desktop for the agent: apps run there, never on the user's screen, and the user's mouse and keyboard stay theirs. Start with workspace_doctor and recipe_list. workspace_start (acknowledge_hidden_workspace=true), workspace_launch_app (software_render=true for WPF apps such as Revit), then work in rounds: workspace_observe once, plan several steps, run them with workspace_batch, look at the one screenshot it returns. Classic controls take workspace_click/key/type; WPF and ribbon controls need workspace_ui_invoke/ui_set_value (find them with workspace_ui_tree). After a job that worked and may be asked for again, save it with recipe_save (from_events_since from the batch result) using {{params}}; next time use recipe_run. Repair a recipe that failed. Not a sandbox: apps act as the user. Respect mcp_control_state: when the user pauses, stop acting."
)]
impl ServerHandler for Server {}

pub async fn serve(perms: Permissions) -> anyhow::Result<()> {
    Server { perms }.serve(rmcp::transport::stdio()).await?.waiting().await?;
    Ok(())
}

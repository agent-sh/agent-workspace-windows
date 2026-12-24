//! Agent orientation: machine-readable guardrails, a session brief and intent-aware task
//! plans. All read-only; nothing here acts.

use serde_json::{json, Value};

fn rule(tool: &str, allowed: &str, blocked: &str, requires_ack: &str, exact_parameter: &str) -> Value {
    json!({"tool": tool, "allowed": allowed, "blocked": blocked, "requires_ack": requires_ack, "exact_parameter": exact_parameter})
}

/// The rules every action follows, for agents to read before acting.
pub fn guardrails(catalog: &Value) -> Value {
    let dry: Vec<Value> = catalog["tools"].as_array().map(|a| a.iter().filter(|t| t["dry_run"] == true).map(|t| t["name"].clone()).collect()).unwrap_or_default();
    let always: Vec<Value> = catalog["tools"].as_array().map(|a| a.iter().filter(|t| t["live_control"] == "allowed" && t["read_only"] == false).map(|t| t["name"].clone()).collect()).unwrap_or_default();
    json!({
        "version": 1,
        "agent_rules": [
            rule("workspace_start", "real start only while live control is active", "start without acknowledge_hidden_workspace=true", "the user knows a hidden desktop will exist", "acknowledge_hidden_workspace=true"),
            rule("workspace_open_profile", "dry_run=true previews start, setup and startup apps; real open only while active", "real open without acknowledge_hidden_workspace=true", "hidden workspace acknowledgement", "acknowledge_hidden_workspace=true"),
            rule("profile_put/profile_import/profile_delete/profile_export(output_path)", "dry_run=true previews; writes only while active", "overwriting without replace=true", "the user's approval before changing the saved profile store", "dry_run=true to preview; replace=true only for an explicit overwrite"),
            rule("workspace_launch_app/workspace_run_app/workspace_run_in_terminal", "dry_run=true previews the command line; real start only while active", "programs outside a configured app allowlist; Microsoft Store apps (they would open on the user's desktop)", "approval for programs that act outside the workspace, such as sending mail or pushing code", "dry_run=true for preview; kill_on_timeout=true for commands that may hang"),
            rule("workspace_browser_navigate/click/type", "browsing and searching in the workspace's own browser while active", "checkout, payment, order submission and account changes until the user approves them separately; the user's own browser and profiles", "separate approval for purchases and account changes", "target_id from workspace_browser_targets when several pages are open"),
            rule("workspace_batch/recipe_run", "steps run only while active; live control is checked again before every step", "launch steps outside the allowlist; a pause or read-only switch stops the batch before its next step", "approval for steps that act outside the workspace", "recordable=true only when typed text may be stored in the event log"),
            rule("workspace_paste_text/workspace_paste_window/workspace_set_clipboard", "text inserted into workspace controls while active; the workspace has its own clipboard", "the Windows clipboard (it is the user's): never send Ctrl+C or Ctrl+V", "none", "text (at most 64 KiB)"),
            rule("recipe_save/recipe_delete", "recipe_list and recipe_get always; writes only while active", "delete without confirm=true; overwrite without replace=true", "approval before deleting a recipe the user did not ask to remove", "confirm=true for delete; replace=true to repair"),
            rule("workspace_stop/workspace_kill_app/workspace_close_viewer", "always allowed, even while paused, so work can be stopped", "nothing outside this workspace or its registered viewers", "none", "dry_run=true to see what would stop or close"),
            rule("workspace_cleanup_stale", "dry_run=true lists stale state folders; real cleanup only while active", "live workspaces and folders that are not workspaces", "approval before removing state the user may want", "dry_run=true first; id to limit it to one workspace"),
            rule("mcp_control_update", "pausing or read-only any time", "going back to active without confirmed_user_request=true", "the user asked to resume", "confirmed_user_request=true"),
        ],
        "acknowledgements": [
            {"id": "hidden-workspace-start", "tools": ["workspace_start", "workspace_open_profile"], "parameter": "acknowledge_hidden_workspace=true", "why": "a separate desktop the user does not see will exist and act as the user"}
        ],
        "previews": {"dry_run_tools": dry, "meaning": "dry_run=true checks and shows what would happen without changing anything; it is allowed while paused or read_only"},
        "live_control": {
            "modes": {"active": "all tools", "read_only": "reads only", "paused": "reads only"},
            "always_allowed_mutating_tools": always,
            "batches": "checked before every step",
            "resume": "only after the user asks (mcp_control_update confirmed_user_request=true)"
        },
        "allowlist": {"source": "--permissions FILE or AGENT_WORKSPACE_PERMISSIONS", "covers": ["workspace_launch_app", "workspace_run_app", "workspace_run_in_terminal", "workspace_open_browser", "profile startup apps and setup commands", "launch, run_app and browser_open batch steps"], "see": "mcp_permissions"},
        "recordable_text": {"default": "typed, pasted and set text (type, keys, set_text, paste, set_clipboard, browser_type, terminal_input, ui_set_value) is logged only as its size", "opt_in": "recordable=true on workspace_batch or recipe_run", "recipes": "recipe_save turns text it did not log into required params text_1, text_2, ..."},
        "privacy": {"clipboard": "the Windows clipboard is never read or written", "browser": "only browsers the workspace started; never the user's profiles", "event_log": "stays in the workspace state folder on this PC"},
        "timeouts": {"workspace_run_app": "timeout_ms default 30000; kill_on_timeout ends the whole process tree", "workspace_wait_app": "timeout_ms default 30000; kill_on_timeout ends the app", "wait_window": "timeout_ms default 10000", "browser": "timeout_ms default 15000 per DevTools call"}
    })
}

/// What to do first, given the state of this session.
pub fn session_brief(perms: &crate::Permissions, mode: &str, doctor: &Value, workspaces: &[Value], profiles: usize, recipes: usize) -> Value {
    let live = workspaces.iter().filter(|w| w["live"] == true).count();
    let step = |tool: &str, why: &str, read_only: bool, approval: bool, open_world: bool| json!({"tool": tool, "why": why, "read_only": read_only, "needs_user_approval": approval, "open_world": open_world});
    let mut next = vec![step("guide_list", "guides written for this user", true, false, false), step("recipe_list", "a saved recipe may do the job in one call", true, false, false)];
    if mode != "active" {
        next = vec![step("mcp_control_state", "the user paused or set read-only: look only and wait for them", true, false, false)];
    } else if live == 0 {
        if profiles > 0 {
            next.push(step("profile_list", "a saved profile starts the setup in one call", true, false, false));
            next.push(step("workspace_open_profile", "dry_run=true first, then acknowledge_hidden_workspace=true", false, true, true));
        }
        next.push(step("workspace_start", "acknowledge_hidden_workspace=true", false, true, false));
    } else {
        next.push(step("mcp_agent_context", "apps, windows and browser pages of the live workspace", true, false, false));
        next.push(step("workspace_observe", "one screenshot, then plan a batch", true, false, false));
    }
    json!({
        "permissions": {"configured": perms.configured, "restricted": perms.restricted, "apps": perms.apps},
        "control_mode": mode,
        "ready": doctor["ready"],
        "readiness": {"interactive_session": doctor["interactive_session"], "user_desktop": doctor["user_desktop"], "ui_automation": doctor["ui_automation"], "state_dir": doctor["state_dir"]},
        "counts": {"workspaces": workspaces.len(), "live_workspaces": live, "profiles": profiles, "recipes": recipes},
        "headless": false,
        "next": next
    })
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct TaskPlanParams {
    /// What the user wants, in their words: app QA, a website or shopping job, look at something, a terminal/TUI job, cleanup.
    pub intent: String,
    pub workspace_id: Option<String>,
    pub profile_id: Option<String>,
    pub project_path: Option<String>,
    pub browser_path: Option<String>,
    pub user_data_dir: Option<String>,
    pub target_url: Option<String>,
    pub shopping_list: Option<String>,
    pub budget: Option<String>,
    pub fulfillment: Option<String>,
    pub substitution_policy: Option<String>,
    #[serde(default)]
    pub cart_mutation_approved: bool,
    #[serde(default)]
    pub final_cart_reviewed: bool,
    #[serde(default)]
    pub real_world_action_approved: bool,
    pub open_viewer: Option<bool>,
}

/// A plan for a kind of task: which tools in which order, what to preview, where to stop for
/// the user. Nothing runs.
pub fn task_plan(p: &TaskPlanParams, mode: &str) -> Value {
    let i = p.intent.to_lowercase();
    let has = |ws: &[&str]| ws.iter().any(|w| i.contains(w));
    let kind = if has(&["shop", "buy", "cart", "order", "purchase", "price"]) {
        "shopping"
    } else if has(&["web", "browser", "site", "page", "url", "search", "http"]) {
        "browser"
    } else if has(&["terminal", "tui", "cli", "shell", "console", "command"]) {
        "terminal"
    } else if has(&["clean", "stale", "stop", "tidy"]) {
        "cleanup"
    } else if has(&["look", "observe", "watch", "screenshot", "see"]) {
        "observe"
    } else {
        "app_qa"
    };
    let id = p.workspace_id.clone().unwrap_or_else(|| "default".into());
    let s = |tool: &str, args: Value, note: &str, approval: bool| json!({"tool": tool, "args": args, "note": note, "approval_point": approval});
    let mut steps = vec![s("mcp_agent_context", json!({"workspace_id": id}), "orient: control mode, live workspaces, apps, pages", false), s("recipe_list", json!({}), "a recipe whose use_when fits does the job in one recipe_run", false)];
    // The viewer opens by itself; the plan says something about it only when the caller did.
    let with_viewer = |mut args: Value| {
        if let Some(v) = p.open_viewer {
            args["open_viewer"] = json!(v);
        }
        args
    };
    let start = match &p.profile_id {
        Some(pid) => vec![s("profile_check", json!({"id": pid}), "preflight the saved profile", false), s("workspace_open_profile", json!({"id": id, "profile": pid, "dry_run": true}), "preview", false), s("workspace_open_profile", with_viewer(json!({"id": id, "profile": pid, "acknowledge_hidden_workspace": true})), "starts a hidden desktop that acts as the user", true)],
        None => vec![s("workspace_start", with_viewer(json!({"id": id, "acknowledge_hidden_workspace": true})), "starts a hidden desktop that acts as the user", true)],
    };
    let mut stop_before: Vec<String> = vec![];
    match kind {
        "shopping" | "browser" => {
            steps.extend(start);
            steps.push(s("workspace_open_browser", json!({"id": id, "url": p.target_url.clone().unwrap_or_else(|| "about:blank".into()), "browser_path": p.browser_path, "user_data_dir": p.user_data_dir}), "the workspace's own browser and profile; never the user's", p.user_data_dir.is_some()));
            steps.push(s("workspace_browser_snapshot", json!({"id": id}), "read text, links and inputs (with selectors)", false));
            steps.push(s("workspace_browser_type", json!({"id": id, "selector": "<from snapshot inputs>", "text": "<query>", "submit": true}), "search", false));
            steps.push(s("workspace_browser_search_results", json!({"id": id}), "compare result cards (price, rating, availability)", false));
            if kind == "shopping" {
                if !p.cart_mutation_approved {
                    stop_before.push("adding to the cart: ask the user (cart_mutation_approved)".into());
                } else {
                    steps.push(s("workspace_browser_click", json!({"id": id, "text": "Add to cart"}), "approved cart change", true));
                }
                if !p.final_cart_reviewed {
                    stop_before.push("checkout: show the user the final cart (final_cart_reviewed)".into());
                }
                if !p.real_world_action_approved {
                    stop_before.push("payment, order submission or account changes: separate approval (real_world_action_approved)".into());
                }
            }
        }
        "terminal" => {
            steps.extend(start);
            steps.push(s("workspace_run_in_terminal", json!({"id": id, "command": ["<program>", "<args>"], "dry_run": true}), "preview the command line", false));
            steps.push(s("workspace_run_in_terminal", json!({"id": id, "command": ["<program>", "<args>"]}), "a pseudo console with no window; focus never matters", false));
            steps.push(s("workspace_terminal_read", json!({"id": id}), "the screen as exact text", false));
            steps.push(s("workspace_terminal_input", json!({"id": id, "text": "<text>", "keys": ["Enter"]}), "keys in tmux names (Enter, Up, C-c)", false));
        }
        "cleanup" => {
            steps.push(s("workspace_list", json!({}), "what exists", false));
            steps.push(s("workspace_stop", json!({"id": id, "dry_run": true}), "what would stop", false));
            steps.push(s("workspace_stop", json!({"id": id}), "ends every app of the workspace", true));
            steps.push(s("workspace_cleanup_stale", json!({"dry_run": true}), "stale state folders", false));
            steps.push(s("workspace_cleanup_stale", json!({"id": id}), "removes the folder (logs, screenshots, browser profile)", true));
            steps.push(s("workspace_list_viewers", json!({}), "viewers left open", false));
        }
        "observe" => {
            steps.push(s("workspace_observe", json!({"id": id}), "windows and one screenshot", false));
            steps.push(s("workspace_events", json!({"id": id, "limit": 20}), "what happened", false));
        }
        _ => {
            steps.extend(start);
            steps.push(s("workspace_launch_app", json!({"id": id, "command": "<full path of the program>", "cwd": p.project_path, "dry_run": true}), "preview", false));
            steps.push(s("workspace_launch_app", json!({"id": id, "command": "<full path of the program>", "cwd": p.project_path}), "software_render=true for WPF apps", false));
            steps.push(s("workspace_observe", json!({"id": id}), "look once", false));
            steps.push(s("workspace_batch", json!({"id": id, "steps": ["<3-15 steps you are sure of>"]}), "act in rounds; one screenshot back", false));
            steps.push(s("workspace_read_app_log", json!({"id": id, "app_id": "<app_id>"}), "the app's stdout/stderr", false));
            steps.push(s("recipe_save", json!({"id": id, "from_events_since": "<events_since>"}), "save a job that worked", false));
        }
    }
    json!({
        "intent": p.intent,
        "kind": kind,
        "control_mode": mode,
        "blocked_now": mode != "active",
        "task_context": {"shopping_list": p.shopping_list, "budget": p.budget, "fulfillment": p.fulfillment, "substitution_policy": p.substitution_policy, "target_url": p.target_url, "project_path": p.project_path},
        "steps": steps,
        "stop_before": stop_before,
        "evidence": "keep the tool results (screenshots, snapshots, exit codes) that show the job was done",
        "note": "a plan only; nothing has run"
    })
}

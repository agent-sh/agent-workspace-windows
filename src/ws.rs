//! Workspaces: a named hidden desktop plus a job object holding every app launched into it.
//! State lives in %LOCALAPPDATA%\agent-workspace-windows\<id>\ so a restarted MCP server
//! finds running workspaces again.

use crate::win::{self, Desktop, Job, WinInfo};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_ID: &str = "default";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct App {
    pub app_id: String,
    pub name: Option<String>,
    pub pid: u32,
    pub command: String,
    pub started: u64,
    /// When Windows made the process (win::made). No other process has both this and the pid.
    /// Missing for apps saved by older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_made: Option<u64>,
    pub software_render: bool,
    /// app, run, terminal (empty for apps saved by older versions).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Files the app's stdout and stderr go to (a terminal's whole console output goes to stdout_log).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_log: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_log: Option<PathBuf>,
}

impl App {
    /// Its pid alone does not tell: once it has ended, the pid may be that of any other program.
    pub fn runs(&self) -> bool {
        win::started_runs(self.pid, self.start())
    }

    /// End it, if it still runs.
    pub fn end(&self) -> bool {
        win::kill_started(self.pid, self.start())
    }

    fn start(&self) -> win::Start {
        win::Start { noted: self.started, made: self.process_made }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub desktop: String,
    pub job: String,
    pub purpose: Option<String>,
    pub created: u64,
    pub width: i32,
    pub height: i32,
    pub stopped: bool,
    pub apps: Vec<App>,
    pub next_app: u32,
    pub event_seq: u64,
    /// Changes every time the workspace is started fresh.
    #[serde(default)]
    pub session_id: String,
    /// The user stopped it from the viewer: it starts again only after they agree.
    #[serde(default)]
    pub stopped_by_user: bool,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn root() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("agent-workspace-windows")
}

pub fn dir(id: &str) -> PathBuf {
    root().join(id)
}

pub fn valid_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("workspace id must be 1-40 letters, digits, '-' or '_'");
    }
    Ok(())
}

pub fn load(id: &str) -> Result<Manifest> {
    let p = dir(id).join("manifest.json");
    let s = fs::read_to_string(&p).with_context(|| format!("no workspace named {id:?} (start it with workspace_start)"))?;
    Ok(serde_json::from_str(&s)?)
}

pub fn save(m: &Manifest) -> Result<()> {
    let d = dir(&m.id);
    fs::create_dir_all(&d)?;
    let tmp = d.join(format!("manifest.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(m)?)?;
    fs::rename(tmp, d.join("manifest.json"))?;
    Ok(())
}

/// Change the manifest while no other process does. The server, the daemon and the viewer all
/// write it, and a copy saved late would undo what another one wrote, a stop included.
fn update<T>(id: &str, change: impl FnOnce(&mut Manifest) -> T) -> Result<(Manifest, T)> {
    let _alone = win::named_lock(&format!("Local\\agentws-manifest-{id}"));
    let mut m = load(id)?;
    let out = change(&mut m);
    save(&m)?;
    Ok((m, out))
}

pub fn stopped_message(m: &Manifest) -> String {
    if m.stopped_by_user {
        format!("the user stopped workspace {:?} from its window. Do not start it again by yourself: ask what they want, and pass user_agreed=true to workspace_start only after they say to go on", m.id)
    } else {
        format!("workspace {:?} is stopped; start it again with workspace_start", m.id)
    }
}

/// Why this workspace may not be started now, if the user stopped it.
pub fn user_stop(id: &str) -> Option<String> {
    load(id).ok().filter(|m| m.stopped && m.stopped_by_user).map(|m| stopped_message(&m))
}

/// Note a program that was just started. A stop that came while it was starting wins.
fn add_app(id: &str, app: &App) -> Result<()> {
    let (m, _) = update(id, |m| {
        m.next_app += 1;
        m.apps.push(app.clone());
    })?;
    if m.stopped {
        app.end();
        bail!(stopped_message(&m));
    }
    Ok(())
}

// Handles kept by this process so an empty workspace stays alive while the server runs.
fn keep() -> &'static Mutex<HashMap<String, (Desktop, Job)>> {
    static K: OnceLock<Mutex<HashMap<String, (Desktop, Job)>>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------- events

pub fn event(id: &str, kind: &str, detail: Value) {
    let Ok((_, seq)) = update(id, |m| {
        m.event_seq += 1;
        m.event_seq
    }) else {
        return;
    };
    let line = json!({"sequence": seq, "time": now(), "kind": kind, "detail": detail});
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir(id).join("events.jsonl")) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn events(id: &str, since: u64, limit: usize) -> Result<Vec<Value>> {
    let s = fs::read_to_string(dir(id).join("events.jsonl")).unwrap_or_default();
    let mut out: Vec<Value> = s
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["sequence"].as_u64().unwrap_or(0) > since)
        .collect();
    if out.len() > limit {
        out = out.split_off(out.len() - limit);
    }
    Ok(out)
}

// ---------------------------------------------------------------- lifecycle

pub fn start(id: &str, purpose: Option<String>, width: Option<i32>, height: Option<i32>) -> Result<(Manifest, bool)> {
    valid_id(id)?;
    let desk_name = format!("agentws-{id}");
    let job_name = format!("Local\\agentws-{id}");
    let existing = load(id).ok();
    let reused = existing.as_ref().map(|m| !m.stopped).unwrap_or(false) && win::open_desktop(&desk_name).is_ok();
    let desktop = win::create_desktop(&desk_name)?;
    let job = win::create_job(&job_name)?;
    let (sw, sh) = win::screen_size();
    // The event log outlives a stopped workspace, so its numbers go on: "since" never reaches back.
    let last_event = events(id, 0, 1)?.first().and_then(|e| e["sequence"].as_u64()).unwrap_or(0).max(existing.as_ref().map(|m| m.event_seq).unwrap_or(0));
    let mut m = match existing {
        Some(m) if reused => m,
        _ => Manifest {
            id: id.to_string(),
            desktop: desk_name,
            job: job_name,
            purpose: None,
            created: now(),
            width: width.unwrap_or(sw),
            height: height.unwrap_or(sh),
            stopped: false,
            apps: vec![],
            next_app: 1,
            event_seq: last_event,
            session_id: format!("{id}-{}-{}", now(), std::process::id()),
            stopped_by_user: false,
        },
    };
    if purpose.is_some() {
        m.purpose = purpose;
    }
    m.stopped = false;
    {
        let _alone = win::named_lock(&format!("Local\\agentws-manifest-{id}"));
        save(&m)?;
    }
    keep().lock().unwrap().insert(id.to_string(), (desktop, job));
    event(id, "workspace_start", json!({"reused": reused, "purpose": m.purpose}));
    Ok((m, reused))
}

pub fn open(id: &str) -> Result<(Manifest, Desktop)> {
    let m = load(id)?;
    if m.stopped {
        bail!(stopped_message(&m));
    }
    // Windows deletes a desktop when nothing holds it (no app left and a restarted server):
    // a workspace that was not stopped comes back empty.
    let d = match win::open_desktop(&m.desktop) {
        Ok(d) => d,
        Err(_) => {
            let keepd = win::create_desktop(&m.desktop)?;
            let job = win::create_job(&m.job)?;
            keep().lock().unwrap().insert(id.to_string(), (keepd, job));
            event(id, "workspace_recreated", json!({"reason": "desktop was gone"}));
            win::open_desktop(&m.desktop)?
        }
    };
    if !keep().lock().unwrap().contains_key(id) {
        if let (Ok(kd), Ok(job)) = (win::open_desktop(&m.desktop), win::create_job(&m.job)) {
            keep().lock().unwrap().insert(id.to_string(), (kd, job));
        }
    }
    Ok((m, d))
}

pub fn stop(id: &str, dry_run: bool) -> Result<Value> {
    stop_as(id, dry_run, false)
}

/// The lock of the manifest is for one Windows session, so a step logged in another one can write its
/// older copy over the mark of a stop. A new start has a new session id and is left alone.
fn mark_again(stopped: &Manifest) -> Result<()> {
    if load(&stopped.id).is_ok_and(|now| !now.stopped) {
        update(&stopped.id, |now| {
            if !now.stopped && now.session_id == stopped.session_id {
                now.stopped_by_user = stopped.stopped_by_user;
                now.stopped = true;
            }
        })?;
    }
    Ok(())
}

pub fn stop_as(id: &str, dry_run: bool, by_user: bool) -> Result<Value> {
    // Marked first, so a program that is just starting sees it.
    let m = if dry_run {
        load(id)?
    } else {
        update(id, |m| {
            m.stopped_by_user = by_user || (m.stopped && m.stopped_by_user);
            m.stopped = true;
        })?
        .0
    };
    let alive: Vec<&App> = m.apps.iter().filter(|a| a.runs()).collect();
    let pids: Vec<u32> = win::open_job(&m.job).map(|j| win::job_pids(&j)).unwrap_or_default();
    let summary = json!({"apps_running": alive.iter().map(|a| json!({"app_id": a.app_id, "name": a.name, "pid": a.pid})).collect::<Vec<_>>(), "job_processes": pids});
    if dry_run {
        return Ok(json!({"dry_run": true, "would_stop": summary}));
    }
    if let Some(j) = win::open_job(&m.job) {
        win::terminate_job(&j);
    }
    for a in &m.apps {
        a.end();
    }
    // Time for a step that was just being logged.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let marked = mark_again(&m);
    crate::daemon::wake(id);
    keep().lock().unwrap().remove(id);
    event(id, "workspace_stop", summary.clone());
    marked?;
    Ok(json!({"stopped": true, "terminated": summary}))
}

pub fn list() -> Vec<Value> {
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(root()) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            if let Ok(m) = load(&id) {
                let live = !m.stopped && win::open_desktop(&m.desktop).is_ok();
                let running = m.apps.iter().filter(|a| a.runs()).count();
                out.push(json!({"id": id, "live": live, "stopped": m.stopped, "purpose": m.purpose, "apps_running": running, "created": m.created}));
            }
        }
    }
    out
}

pub fn status(id: &str) -> Result<Value> {
    let m = load(id)?;
    let live = !m.stopped && win::open_desktop(&m.desktop).is_ok();
    let apps: Vec<Value> = m
        .apps
        .iter()
        .map(|a| json!({"app_id": a.app_id, "name": a.name, "pid": a.pid, "command": a.command, "running": a.runs(), "software_render": a.software_render}))
        .collect();
    let windows = if live { win::list_windows(&win::open_desktop(&m.desktop)?, false) } else { vec![] };
    Ok(json!({"id": m.id, "live": live, "purpose": m.purpose, "desktop": m.desktop, "size": [m.width, m.height], "apps": apps, "windows": windows, "user_desktop": win::input_desktop_name(), "event_sequence": m.event_seq}))
}

// ---------------------------------------------------------------- apps

/// What reg.exe says, or None when it did not do what it was asked, as for a value that is not set.
/// An error when it did not run properly.
fn reg_output(args: &[&str]) -> Result<Option<String>> {
    use std::os::windows::process::CommandExt;
    let o = std::process::Command::new("reg.exe").args(args).creation_flags(0x0800_0000).output().context("reg.exe did not run")?;
    reg_answer(o.status.code(), &o.stdout)
}

fn reg_answer(code: Option<i32>, out: &[u8]) -> Result<Option<String>> {
    match code {
        Some(0) => Ok(Some(String::from_utf8_lossy(out).to_string())),
        Some(1) => Ok(None),
        _ => bail!("reg.exe did not run ({code:?})"),
    }
}

fn reg(args: &[&str]) -> bool {
    matches!(reg_output(args), Ok(Some(_)))
}

const AVALON: &str = r"HKCU\Software\Microsoft\Avalon.Graphics";

const WPF_SWITCH: &str = "DisableHWAcceleration";

/// The switch as the user has it: its type and value, or None when it is not set.
type WpfSwitch = Option<(String, String)>;

fn wpf_switch(key: &str) -> Result<WpfSwitch> {
    let out = reg_output(&["query", key, "/v", WPF_SWITCH])?.unwrap_or_default();
    Ok(out.lines().find_map(|l| l.trim().strip_prefix(WPF_SWITCH)).map(|row| {
        let row = row.trim();
        let (kind, value) = row.split_once(char::is_whitespace).unwrap_or((row, ""));
        (kind.to_string(), value.trim().to_string())
    }))
}

fn wpf_switch_on(now: &WpfSwitch) -> bool {
    now.as_ref().is_some_and(|(kind, value)| kind == "REG_DWORD" && value == "0x1")
}

/// While the switch is on for a launch, this file holds the user's own setting. If the server ends
/// before it puts that back, the next one finds it here.
#[derive(Serialize, Deserialize)]
struct WpfMarker {
    key: String,
    before: WpfSwitch,
}

fn wpf_marker() -> PathBuf {
    root().join("wpf-setting.json")
}

/// Held by a launch from "on" to "back". When it is free and there is a marker, a server ended in
/// between.
fn wpf_lock(wait_ms: u32) -> Option<win::NamedLock> {
    win::named_lock_within("Local\\agentws-wpf-setting", wait_ms)
}

/// Longer than a launch can hold the lock: up to 30 s for the start and 4 s for WPF to read the switch.
const WPF_TURN_MS: u32 = if cfg!(test) { 1000 } else { 40_000 };

fn wpf_left_behind(key: &str) -> Option<WpfSwitch> {
    let s = fs::read_to_string(wpf_marker()).ok()?;
    serde_json::from_str::<WpfMarker>(&s).ok().filter(|m| m.key == key).map(|m| m.before)
}

struct SoftwareRendering {
    before: WpfSwitch,
    _alone: win::NamedLock,
}

/// The user may have stopped the workspace or paused the agent while a launch waited for its turn.
fn still_wanted(id: &str) -> Result<()> {
    crate::recipes::halted(id).map_or(Ok(()), |why| Err(anyhow!("nothing was started: {why}")))
}

/// Turn WPF software rendering on for the user. Returns what software_rendering_back needs. Without
/// the lock nothing is touched: another launch's value would pass for the user's own. `go` is asked
/// once the lock is held.
fn software_rendering_on(key: &str, go: impl FnOnce() -> Result<()>) -> Result<SoftwareRendering> {
    let alone = wpf_lock(WPF_TURN_MS).ok_or_else(|| anyhow!("another launch with software_render=true is still going on; nothing was started, try again"))?;
    go()?;
    let now = wpf_switch(key)?;
    let before = match wpf_left_behind(key) {
        Some(b) if wpf_switch_on(&now) => b,
        _ => now,
    };
    let marker = WpfMarker { key: key.into(), before: before.clone() };
    let tmp = wpf_marker().with_extension("tmp");
    let _ = fs::create_dir_all(root());
    let _ = serde_json::to_vec(&marker).map(|b| fs::write(&tmp, b).and_then(|_| fs::rename(&tmp, wpf_marker())));
    reg(&["add", key, "/v", WPF_SWITCH, "/t", "REG_DWORD", "/d", "1", "/f"]);
    Ok(SoftwareRendering { before, _alone: alone })
}

/// Put the user's own setting back.
fn software_rendering_back(key: &str, r: SoftwareRendering) {
    put_wpf_switch_back(key, &r.before);
}

fn put_wpf_switch_back(key: &str, before: &WpfSwitch) {
    let back = match (wpf_switch(key), before) {
        // Anything but our own value was set by the user in the meantime.
        (Ok(now), _) if !wpf_switch_on(&now) => true,
        (Ok(_), Some((kind, value))) => reg(&["add", key, "/v", WPF_SWITCH, "/t", kind, "/d", value, "/f"]),
        (Ok(_), None) => reg(&["delete", key, "/v", WPF_SWITCH, "/f"]),
        (Err(_), _) => false,
    };
    // Until it is back, the next launch or server finds the user's setting here.
    if back {
        let _ = fs::remove_file(wpf_marker());
    }
}

/// Put back what a server left on when it ended during a launch. Called when a server starts.
pub fn restore_wpf_setting() {
    restore_wpf_setting_of(AVALON)
}

fn restore_wpf_setting_of(key: &str) {
    if !wpf_marker().exists() {
        return;
    }
    // No lock: a launch is going on, and it puts the setting back itself.
    let Some(_alone) = wpf_lock(0) else { return };
    if let Some(before) = wpf_left_behind(key) {
        put_wpf_switch_back(key, &before);
    }
}

/// Check a program against the allowlist and the Store-app rule, and build its command line.
pub fn command_line(command: &str, args: &[String], allow: &crate::Permissions) -> Result<String> {
    let exe = crate::program(command)?;
    allow.check_app(exe)?;
    // Also catch aliases given by short name, such as python.exe found in ...\WindowsApps on PATH.
    let resolved = if exe.contains('\\') || exe.contains('/') { None } else { crate::profile::find_program(exe) };
    if crate::store_alias(exe) || resolved.map(|p| crate::store_alias(&p.to_string_lossy())).unwrap_or(false) {
        bail!("{exe} is a Microsoft Store app alias; Store apps open on the user's own desktop, not in the workspace. Use the classic program instead.");
    }
    crate::line_for(exe, args)
}

const START_ENV: &str = "AGENT_WORKSPACE_START";

/// A checked program, handed to the short-lived `start program` command in START_ENV.
#[derive(Serialize, Deserialize)]
struct ProgramStart {
    line: String,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    out: PathBuf,
    err: PathBuf,
}

/// The `start` command: start the daemon, the viewer or a program, and return its pid (0 = no).
pub fn start_command(args: &[String]) -> u32 {
    let [what, id] = args else { return 0 };
    if what != "program" {
        return win::start_self(what, id).unwrap_or(0);
    }
    let Some(s) = std::env::var(START_ENV).ok().and_then(|v| serde_json::from_str::<ProgramStart>(&v).ok()) else { return 0 };
    std::env::remove_var(START_ENV);
    let started = load(id).and_then(|m| {
        // A stop may have come after the server looked.
        if m.stopped {
            bail!(stopped_message(&m));
        }
        let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone; restart the workspace"))?;
        win::launch_logged(&m.desktop, &s.line, s.cwd.as_deref(), &job, &s.env, &s.out, &s.err)
    });
    match started {
        Ok(p) => p.pid,
        Err(e) => {
            let _ = fs::write(&s.err, e.to_string());
            0
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn launch(id: &str, command: &str, args: &[String], cwd: Option<&str>, name: Option<String>, software_render: bool, allow: &crate::Permissions, env: &[(String, String)]) -> Result<App> {
    let (m, _d) = open(id)?;
    let line = command_line(command, args, allow)?;
    let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone; restart the workspace"))?;
    let app_id = format!("app-{}", m.next_app);
    let (out, err) = log_paths(id, &app_id)?;
    let spec = ProgramStart { line: line.clone(), cwd: cwd.map(String::from), env: with_attach_env(&m, env), out: out.clone(), err: err.clone() };
    // Numbers start again in a fresh workspace: an old log must not pass for this start's error.
    let _ = fs::remove_file(&err);
    let start = [(START_ENV.into(), serde_json::to_string(&spec)?)];
    // WPF draws nothing on a desktop nobody looks at unless it renders in software. The switch is
    // per user and read when WPF starts, so it is on only around the launch: nothing between "on"
    // and "back" may return.
    let switch = if software_render { Some(software_rendering_on(AVALON, || still_wanted(id))?) } else { None };
    let res = win::start_apart("program", id, Some((&m.desktop, &job)), &start);
    // Before the wait below: a program that hands over to another one ends at once, and its pid may
    // soon be that of a program of the user.
    let (started, process_made) = (now(), res.as_ref().ok().and_then(|pid| win::made_in(&job, *pid)));
    if let Some(s) = switch {
        std::thread::sleep(Duration::from_secs(4));
        software_rendering_back(AVALON, s);
    }
    let pid = match res {
        Ok(pid) => pid,
        Err(e) => {
            let now = load(id)?;
            if now.stopped {
                bail!(stopped_message(&now));
            }
            let why = fs::read_to_string(&err).unwrap_or_default();
            bail!("{}", if why.is_empty() { e.to_string() } else { why });
        }
    };
    let app = App { app_id, name, pid, command: line.clone(), started, process_made, software_render, kind: "app".into(), stdout_log: Some(out), stderr_log: Some(err) };
    add_app(id, &app)?;
    event(id, "launch", json!({"app_id": app.app_id, "pid": pid, "command": line}));
    Ok(app)
}

/// The first window of a program that was just started; `before` are the windows from before. One
/// that ends without a window is told at once, and so is one that handed over to another program.
pub fn first_window(id: &str, app: &App, (before, running): (&[i64], &[u32]), wait_ms: u64) -> Result<Value> {
    let t0 = Instant::now();
    let mut ended: Option<Instant> = None;
    loop {
        let (m, d) = open(id)?;
        let windows = win::list_windows(&d, false);
        if let Some(w) = windows.iter().find(|w| w.pid == app.pid) {
            return Ok(json!({"window": w}));
        }
        if ended.is_none() && !app.runs() {
            ended = Some(Instant::now());
        }
        if let Some(t) = ended {
            if let Some(w) = windows.iter().find(|w| !before.contains(&w.window_id)) {
                let whose = if running.contains(&w.pid) { "gave its job to a copy that already ran" } else { "ended after it had started another program" };
                return Ok(json!({"window": w, "note": format!("{} {whose}, pid {}, which owns this window: name the window by window_id or title_contains, not by app", app.app_id, w.pid)}));
            }
            // What it started may need its time to load. A copy that already ran starts helpers of
            // its own, a browser one for the new tab: those are not waited for.
            let mut started: Vec<u32> = win::open_job(&m.job).map(|j| win::job_pids(&j)).unwrap_or_default().into_iter().filter(|p| *p != app.pid && !running.contains(p)).collect();
            if !started.is_empty() {
                let parents: HashMap<u32, u32> = win::processes().into_iter().map(|p| (p.pid, p.parent)).collect();
                started.retain(|p| !std::iter::successors(parents.get(p), |up| parents.get(up)).take(16).any(|up| running.contains(up)));
            }
            if !started.is_empty() && t0.elapsed() > Duration::from_millis(wait_ms) {
                return Ok(json!({"window": null, "ended": true, "started_pids": started, "note": format!("{} ended and left another program running (started_pids), which has shown no window within {wait_ms} ms. If it is still loading, use workspace_wait_window with its pid", app.app_id)}));
            }
            if started.is_empty() && t.elapsed() > Duration::from_secs(3) {
                let text = |p: &Option<PathBuf>| p.as_ref().map(|p| tail(p, 2000).0).unwrap_or_default();
                return Ok(json!({"window": null, "ended": true, "stdout": text(&app.stdout_log), "stderr": text(&app.stderr_log), "note": format!("the program ended and showed no window of its own. It may have given its job to a copy that already runs, as browsers and Office do: look at the windows before you start it again ({}). Otherwise check its arguments and cwd. A command that prints and ends belongs in workspace_run_app, a console program that stays in workspace_run_in_terminal", there_are(&d))}));
            }
        }
        if ended.is_none() && t0.elapsed() > Duration::from_millis(wait_ms) {
            let others: Vec<&WinInfo> = windows.iter().filter(|w| !before.contains(&w.window_id)).collect();
            return Ok(json!({"window": null, "new_windows_of_others": others, "note": format!("{} runs and has shown no window within {wait_ms} ms. If it is still loading, use workspace_wait_window; workspace_read_app_log shows what it printed", app.app_id)}));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn kill_app(id: &str, target: &str, dry_run: bool) -> Result<Value> {
    let m = load(id)?;
    let app = live_app(&m, target)?;
    if dry_run {
        return Ok(json!({"dry_run": true, "would_kill": app}));
    }
    let ok = app.end();
    event(id, "kill_app", json!({"app_id": app.app_id, "pid": app.pid, "ok": ok}));
    Ok(json!({"killed": ok, "app": app}))
}

// ---------------------------------------------------------------- window targeting

/// The fields may also come inside a "window" object, as in batch steps (see lasting_names).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(try_from = "MatchInput")]
#[schemars(!try_from)]
pub struct WindowMatch {
    /// Window handle from workspace_list_windows.
    pub window_id: Option<i64>,
    pub title_contains: Option<String>,
    pub class_contains: Option<String>,
    pub pid: Option<u32>,
    /// app_id or name given at launch.
    #[serde(alias = "app_id")]
    pub app: Option<String>,
}

/// Give the fields of a "window" object their own names ("title" is title_contains, "class_name"
/// is class_contains, "id" is window_id) and refuse any other: a target that is silently
/// ignored sends input to whatever window is on top.
pub fn plain_window(window: &mut Value) -> Result<()> {
    // "window": "Filter" reads as part of the title
    if let Some(t) = window.as_str().map(|t| t.trim().to_string()) {
        if t.is_empty() {
            bail!("window is blank; name a window or leave it out");
        }
        *window = json!({"title_contains": t});
    }
    let o = window.as_object_mut().ok_or_else(|| anyhow!("window must be an object such as {{\"title_contains\": \"...\"}}"))?;
    for (other, own) in [("id", "window_id"), ("title", "title_contains"), ("class", "class_contains"), ("class_name", "class_contains")] {
        if let Some(v) = o.remove(other) {
            if o.get(own).map(|x| x.is_null()).unwrap_or(true) {
                o.insert(own.into(), v);
            }
        }
    }
    const KNOWN: [&str; 6] = ["window_id", "title_contains", "class_contains", "pid", "app", "app_id"];
    if let Some(k) = o.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        bail!("window has no field {k:?}; it takes {}", KNOWN.join(", "));
    }
    Ok(())
}

#[derive(Deserialize)]
struct MatchInput {
    window_id: Option<i64>,
    title_contains: Option<String>,
    class_contains: Option<String>,
    pid: Option<u32>,
    #[serde(alias = "app_id")]
    app: Option<String>,
    window: Option<Value>,
}

impl TryFrom<MatchInput> for WindowMatch {
    type Error = anyhow::Error;

    fn try_from(m: MatchInput) -> Result<Self> {
        let n = match m.window.filter(|w| !w.is_null()) {
            Some(mut w) => {
                plain_window(&mut w)?;
                serde_json::from_value(w).map_err(|e| anyhow!("window: {e}"))?
            }
            None => WindowMatch::default(),
        };
        Ok(WindowMatch {
            window_id: m.window_id.or(n.window_id),
            title_contains: m.title_contains.or(n.title_contains),
            class_contains: m.class_contains.or(n.class_contains),
            pid: m.pid.or(n.pid),
            app: m.app.or(n.app),
        })
    }
}

impl WindowMatch {
    pub fn is_empty(&self) -> bool {
        self.window_id.is_none() && self.title_contains.is_none() && self.class_contains.is_none() && self.pid.is_none() && self.app.is_none()
    }
}

pub fn find_windows(m: &Manifest, d: &Desktop, wm: &WindowMatch) -> Result<Vec<WinInfo>> {
    find_windows_ext(m, d, wm, wm.window_id.is_some())
}

/// find_windows, optionally with hidden windows (to show them again).
pub fn find_windows_ext(m: &Manifest, d: &Desktop, wm: &WindowMatch, include_hidden: bool) -> Result<Vec<WinInfo>> {
    fitting(m, wm, win::list_windows(d, include_hidden))
}

/// Those of the windows that fit. An app this workspace never started is an error: its name must
/// neither fit every window nor pass for an app whose window has closed.
pub fn fitting(m: &Manifest, wm: &WindowMatch, windows: Vec<WinInfo>) -> Result<Vec<WinInfo>> {
    let app_pid = match &wm.app {
        Some(a) => Some(live_app(m, a)?.pid),
        None => None,
    };
    Ok(windows
        .into_iter()
        .filter(|w| wm.window_id.map(|id| id == w.window_id).unwrap_or(true))
        .filter(|w| wm.title_contains.as_ref().map(|t| w.title.to_lowercase().contains(&t.to_lowercase())).unwrap_or(true))
        .filter(|w| wm.class_contains.as_ref().map(|t| w.class.to_lowercase().contains(&t.to_lowercase())).unwrap_or(true))
        .filter(|w| wm.pid.map(|p| p == w.pid).unwrap_or(true))
        .filter(|w| app_pid.map(|p| p == w.pid).unwrap_or(true))
        .collect())
}

/// The window that a match means. A program's open menu or drop-down list lies on top of it, but
/// who names the program means its window or its dialog, and counts places from there.
pub fn meant(wm: &WindowMatch, mut found: Vec<WinInfo>) -> Option<WinInfo> {
    if found.len() > 1 {
        found.sort_by_key(|w| win::off_screen(win::hwnd(w.window_id)));
    }
    if wm.window_id.is_none() && wm.class_contains.is_none() && (wm.app.is_some() || wm.pid.is_some()) {
        found.sort_by_key(|w| {
            let h = win::hwnd(w.window_id);
            (!w.visible, win::off_screen(h), win::is_popup(h), !win::enabled(h))
        });
    }
    found.into_iter().next()
}

/// One window: the match, or the topmost window when the match is empty.
pub fn resolve(m: &Manifest, d: &Desktop, wm: &WindowMatch) -> Result<WinInfo> {
    meant(wm, find_windows(m, d, wm)?).ok_or_else(|| {
        if wm.is_empty() { anyhow!("the workspace has no visible window") } else { anyhow!("no window in the workspace matches {}; {}", serde_json::to_string(wm).unwrap_or_default(), there_are(d)) }
    })
}

/// The windows that are open, top first, for an error about one that is not or should not be: often
/// a message box in front tells why.
pub fn there_are(d: &win::Desktop) -> String {
    let titles: Vec<String> = win::list_windows(d, false).iter().filter(|w| !w.title.is_empty()).take(8).map(|w| format!("{:?}", w.title)).collect();
    if titles.is_empty() { "no window is open".into() } else { format!("open windows, top first: {}", titles.join(", ")) }
}

pub fn wait_window(id: &str, wm: &WindowMatch, timeout_ms: u64) -> Result<WinInfo> {
    let t0 = Instant::now();
    loop {
        let (m, d) = open(id)?;
        if let Some(w) = meant(wm, find_windows(&m, &d, wm)?) {
            return Ok(w);
        }
        if t0.elapsed() > Duration::from_millis(timeout_ms) {
            bail!("no matching window after {timeout_ms} ms; {}", there_are(&d));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------- screenshots

pub struct Shot {
    pub png: Vec<u8>,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    /// Image pixels per workspace pixel (1.0 unless max_width shrank it).
    pub scale: f64,
    pub origin: (i32, i32),
    pub notes: Vec<String>,
}

/// Composite every visible window bottom-up, the way a screen would show them.
/// The windows of a workspace (or one of them) in one picture, with another picture painted over
/// one window's drawing area; windows above it stay above.
pub fn composite_with(id: &str, only: Option<&WindowMatch>, fill: Option<&crate::look::Fill>) -> Result<(image::RgbaImage, (i32, i32), Vec<String>)> {
    let (m, d) = open(id)?;
    let mut notes = vec![];
    let (ox, oy, cw, ch, wins) = match only {
        Some(wm) if !wm.is_empty() => {
            let w = resolve(&m, &d, wm)?;
            (w.x, w.y, w.width, w.height, vec![w])
        }
        _ => (0, 0, m.width, m.height, win::list_windows(&d, false)),
    };
    let mut canvas = image::RgbaImage::from_pixel(cw.max(1) as u32, ch.max(1) as u32, image::Rgba([32, 36, 44, 255]));
    for w in wins.iter().rev() {
        if w.minimized {
            continue;
        }
        let h = win::hwnd(w.window_id);
        match win::capture_window(h) {
            Ok((ww, wh, bgra)) => {
                let mut blank = true;
                for yy in 0..wh {
                    let cy = w.y - oy + yy;
                    if cy < 0 || cy >= ch {
                        continue;
                    }
                    for xx in 0..ww {
                        let cx = w.x - ox + xx;
                        if cx < 0 || cx >= cw {
                            continue;
                        }
                        let i = ((yy * ww + xx) * 4) as usize;
                        let (b, g, r) = (bgra[i], bgra[i + 1], bgra[i + 2]);
                        if blank && !(r == 255 && g == 255 && b == 255) && !(r == 0 && g == 0 && b == 0) {
                            blank = false;
                        }
                        canvas.put_pixel(cx as u32, cy as u32, image::Rgba([r, g, b, 255]));
                    }
                }
                // A dialog centres itself on the real screen, which may be larger than the workspace.
                let hidden = (w.x < -16 || w.y < -16 || w.x + w.width > m.width + 16 || w.y + w.height > m.height + 16) && !w.title.is_empty();
                if hidden && only.is_none_or(WindowMatch::is_empty) {
                    notes.push(format!("window {:?} is partly outside this picture ({}, {}, {} x {} in a workspace of {} x {}): bring it in with move_window x=0 y=0, or maximize_window", w.title, w.x, w.y, w.width, w.height, m.width, m.height));
                }
                if blank {
                    notes.push(format!("window {:?} captured blank: if it is a WPF app, relaunch it with software_render=true", w.title));
                }
                match fill {
                    Some(f) if f.window_id == w.window_id => image::imageops::replace(&mut canvas, &f.image, (f.x - ox) as i64, (f.y - oy) as i64),
                    _ if crate::look::is_revit(w) && !crate::look::canvases(h).is_empty() => {
                        notes.push("Revit's drawing area is always blank in this picture; that says nothing about the drawing. See it with workspace_look, or a {\"action\":\"look\"} step at the end of a batch".into());
                    }
                    _ => {}
                }
            }
            Err(e) => notes.push(format!("window {:?}: {e}", w.title)),
        }
    }
    Ok((canvas, (ox, oy), notes))
}

pub fn screenshot(id: &str, only: Option<&WindowMatch>, max_width: Option<u32>, output_path: Option<String>) -> Result<Shot> {
    screenshot_with(id, only, max_width, output_path, None)
}

pub fn screenshot_with(id: &str, only: Option<&WindowMatch>, max_width: Option<u32>, output_path: Option<String>, fill: Option<&crate::look::Fill>) -> Result<Shot> {
    let (canvas, origin, notes) = composite_with(id, only, fill)?;
    save_shot(id, canvas, origin, 1.0, notes, max_width, output_path)
}

/// The file for one more picture. The cleanup keeps the last ones by name, so names sort by time,
/// and no two pictures share one, however fast they are taken.
pub fn next_shot(id: &str, kind: &str) -> Result<PathBuf> {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let mut last = LAST.load(Ordering::SeqCst);
    while let Err(newer) = LAST.compare_exchange(last, now.max(last + 1), Ordering::SeqCst, Ordering::SeqCst) {
        last = newer;
    }
    let sd = dir(id).join("screenshots");
    fs::create_dir_all(&sd)?;
    Ok(sd.join(format!("{}{kind}-{}.png", now.max(last + 1), std::process::id())))
}

/// Shrink a picture to max_width, write it as PNG and keep it with the workspace's screenshots.
/// scale is image pixels per workspace pixel before shrinking.
pub fn save_shot(id: &str, canvas: image::RgbaImage, (ox, oy): (i32, i32), scale: f64, notes: Vec<String>, max_width: Option<u32>, output_path: Option<String>) -> Result<Shot> {
    let mut img = image::DynamicImage::ImageRgba8(canvas);
    let mut scale = scale;
    if let Some(mw) = max_width {
        if img.width() > mw && mw >= 200 {
            let shrink = mw as f64 / img.width() as f64;
            let nh = (img.height() as f64 * shrink).round() as u32;
            scale *= shrink;
            img = img.resize_exact(mw, nh.max(1), image::imageops::FilterType::Triangle);
        }
    }
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    let path = match output_path {
        Some(p) => PathBuf::from(p),
        None => {
            let next = next_shot(id, "")?;
            // keep the last 50
            if let Ok(rd) = fs::read_dir(dir(id).join("screenshots")) {
                let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
                v.sort();
                if v.len() > 50 {
                    for p in &v[..v.len() - 50] {
                        let _ = fs::remove_file(p);
                    }
                }
            }
            next
        }
    };
    fs::write(&path, &png)?;
    Ok(Shot { width: img.width(), height: img.height(), png, path, scale, origin: (ox, oy), notes })
}

// ---------------------------------------------------------------- run_app

pub const TAIL_DEFAULT: u64 = 16 * 1024;

/// The end of an output file as text. The whole output is decoded first (UTF-8 or the console
/// code page), then cut on a character boundary, so a cut never turns UTF-8 into OEM text.
fn tail(path: &std::path::Path, max: u64) -> (String, u64, bool) {
    let bytes = fs::read(path).unwrap_or_default();
    let n = bytes.len() as u64;
    let text = win::decode_console(&bytes);
    let max = max as usize;
    if text.len() <= max {
        return (text, n, false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), n, true)
}

/// Run a command inside the workspace (its desktop and job), wait for it to end or time out,
/// and return its exit code and the tail of stdout and stderr.
#[allow(clippy::too_many_arguments)]
pub fn run_app(id: &str, command: &str, args: &[String], cwd: Option<&str>, env: &[(String, String)], name: Option<String>, timeout_ms: u64, tail_bytes: u64, kill_on_timeout: bool, allow: &crate::Permissions) -> Result<Value> {
    let (m, _d) = open(id)?;
    let line = command_line(command, args, allow)?;
    let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone; restart the workspace"))?;
    let runs = dir(id).join("runs");
    fs::create_dir_all(&runs)?;
    // keep the last 40 runs' output
    if let Ok(rd) = fs::read_dir(&runs) {
        let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        v.sort();
        if v.len() > 80 {
            for p in &v[..v.len() - 80] {
                let _ = fs::remove_file(p);
            }
        }
    }
    let app_id = format!("app-{}", m.next_app);
    let stamp = format!("{}-{}", now(), app_id);
    let (out, err) = (runs.join(format!("{stamp}.stdout")), runs.join(format!("{stamp}.stderr")));
    let t0 = Instant::now();
    let env = with_attach_env(&m, env);
    let p = win::spawn_captured(&m.desktop, &line, cwd, &job, &env, &out, &err)?;
    let app = App { app_id: app_id.clone(), name, pid: p.pid, command: line.clone(), started: now(), process_made: win::made(p.pid), kind: "run".into(), stdout_log: Some(out.clone()), stderr_log: Some(err.clone()), ..Default::default() };
    add_app(id, &app)?;
    let code = win::wait_exit(&p, timeout_ms);
    let mut killed = false;
    if code.is_none() && kill_on_timeout {
        killed = win::terminate_job(&p.job);
        win::wait_exit(&p, 2000);
    }
    let ms = t0.elapsed().as_millis() as u64;
    let (stdout, out_n, out_cut) = tail(&out, tail_bytes);
    let (stderr, err_n, err_cut) = tail(&err, tail_bytes);
    event(id, "run_app", json!({"app_id": app_id, "pid": p.pid, "command": line, "exit_code": code, "ms": ms, "killed_on_timeout": killed}));
    Ok(json!({
        "app": app,
        "completed": code.is_some(),
        "succeeded": code == Some(0),
        "exit_code": code,
        "timed_out": code.is_none(),
        "killed_on_timeout": killed,
        "still_running": code.is_none() && !killed && win::process_alive(p.pid),
        "ms": ms,
        "stdout": stdout,
        "stderr": stderr,
        "stdout_bytes": out_n,
        "stderr_bytes": err_n,
        "stdout_truncated": out_cut,
        "stderr_truncated": err_cut,
        "log_files": [out, err],
    }))
}

// ---------------------------------------------------------------- private clipboard

/// The workspace's own clipboard: a file in its state folder. The window-station clipboard is
/// shared with the user, so the agent never writes or reads it.
pub const CLIPBOARD_MAX: usize = 64 * 1024;

pub fn clipboard_path(id: &str) -> PathBuf {
    dir(id).join("clipboard.txt")
}

pub fn set_clipboard(id: &str, text: &str) -> Result<Value> {
    load(id)?;
    if text.len() > CLIPBOARD_MAX {
        bail!("clipboard text is capped at 64 KiB ({} bytes given)", text.len());
    }
    fs::write(clipboard_path(id), text)?;
    event(id, "set_clipboard", json!({"chars": text.chars().count(), "bytes": text.len()}));
    Ok(json!({"set": true, "chars": text.chars().count(), "scope": "workspace (private; the user's clipboard is untouched)"}))
}

pub fn get_clipboard(id: &str) -> Result<String> {
    load(id)?;
    Ok(fs::read_to_string(clipboard_path(id)).unwrap_or_default())
}

// ---------------------------------------------------------------- stale cleanup

/// Workspaces that are stopped, or whose desktop is gone with no app left, can have their
/// state folder removed. Live ones are skipped. Only folders with a manifest of ours are touched.
pub fn cleanup_stale(only: Option<&str>, dry_run: bool) -> Result<Value> {
    let mut candidates = vec![];
    let mut skipped = vec![];
    let mut removed = vec![];
    if let Ok(rd) = fs::read_dir(root()) {
        let id_of = |e: &fs::DirEntry| e.file_name().to_string_lossy().to_string();
        let folders: Vec<fs::DirEntry> = rd.flatten().filter(|e| e.path().is_dir() && only.is_none_or(|o| o == id_of(e))).collect();
        let going: Vec<String> = folders.iter().map(id_of).filter(|id| load(id).is_ok_and(|m| !m.stopped)).collect();
        // Asked once for all, and before the manifests are read, so a start meanwhile is seen.
        let served = crate::daemon::served(&going);
        for e in folders {
            let id = id_of(&e);
            let Ok(m) = load(&id) else {
                skipped.push(json!({"id": id, "reason": "no manifest: not a workspace folder, left alone"}));
                continue;
            };
            let desktop_live = win::open_desktop(&m.desktop).is_ok();
            let running: Vec<u32> = m.apps.iter().filter(|a| a.runs()).map(|a| a.pid).collect();
            let job_pids: Vec<u32> = win::open_job(&m.job).map(|j| win::job_pids(&j)).unwrap_or_default();
            let stale = m.stopped || (!desktop_live && running.is_empty() && job_pids.is_empty() && !served.contains(&id));
            if !stale {
                skipped.push(json!({"id": id, "reason": "live", "apps_running": running.len()}));
                continue;
            }
            let entry = json!({"id": id, "dir": e.path(), "stopped": m.stopped, "desktop_live": desktop_live, "leftover_processes": job_pids});
            candidates.push(entry.clone());
            if dry_run {
                continue;
            }
            if !job_pids.is_empty() {
                if let Some(j) = win::open_job(&m.job) {
                    win::terminate_job(&j);
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            keep().lock().unwrap().remove(&id);
            let gone = fs::remove_dir_all(e.path());
            crate::daemon::wake(&id);
            match gone {
                Ok(()) => removed.push(entry),
                Err(err) => skipped.push(json!({"id": id, "reason": format!("could not remove: {err}")})),
            }
        }
    }
    Ok(json!({"root": root(), "dry_run": dry_run, "candidates": candidates, "removed": removed, "skipped": skipped}))
}

// ---------------------------------------------------------------- attach info, logs, pointer

/// Variables every program started in the workspace gets, so tools it runs can find the
/// workspace (the same names as on Linux where they apply).
pub fn attach_env(m: &Manifest) -> Vec<(String, String)> {
    vec![
        ("AGENT_WORKSPACE_ID".into(), m.id.clone()),
        ("AGENT_WORKSPACE_SESSION_ID".into(), m.session_id.clone()),
        ("AGENT_WORKSPACE_RUNTIME_DIR".into(), dir(&m.id).display().to_string()),
        ("AGENT_WORKSPACE_DESKTOP".into(), format!("WinSta0\\{}", m.desktop)),
        ("AGENT_WORKSPACE_PIPE".into(), crate::daemon::pipe_name(&m.id)),
    ]
}

/// attach_env, then the caller's own variables (which win).
pub fn with_attach_env(m: &Manifest, env: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = attach_env(m);
    for (k, v) in env {
        out.retain(|(o, _)| !o.eq_ignore_ascii_case(k));
        out.push((k.clone(), v.clone()));
    }
    out
}

pub fn log_paths(id: &str, app_id: &str) -> Result<(PathBuf, PathBuf)> {
    let d = dir(id).join("logs");
    fs::create_dir_all(&d)?;
    Ok((d.join(format!("{app_id}.stdout.log")), d.join(format!("{app_id}.stderr.log"))))
}

/// Add an app started outside launch (a terminal) to the manifest.
pub fn register_app(id: &str, mut app: App) -> Result<App> {
    if app.app_id.is_empty() {
        app.app_id = next_app_id(id)?;
    }
    add_app(id, &app)?;
    event(id, "launch", json!({"app_id": app.app_id, "pid": app.pid, "command": app.command, "kind": app.kind}));
    Ok(app)
}

pub fn next_app_id(id: &str) -> Result<String> {
    Ok(format!("app-{}", load(id)?.next_app))
}

/// The app started last under this app_id, name or pid.
pub fn find_app(m: &Manifest, target: &str) -> Result<App> {
    called(m, target).next().cloned().ok_or_else(|| no_app(m, target))
}

/// The one of them that has windows and can be ended: the last that still runs. A program that
/// hands a second start over to its first one leaves the older app running.
pub fn live_app(m: &Manifest, target: &str) -> Result<App> {
    called(m, target).find(|a| a.runs()).cloned().map_or_else(|| find_app(m, target), Ok)
}

fn called<'a>(m: &'a Manifest, target: &'a str) -> impl Iterator<Item = &'a App> {
    m.apps.iter().rev().filter(move |a| a.app_id == target || a.name.as_deref() == Some(target) || a.pid.to_string() == target)
}

fn no_app(m: &Manifest, target: &str) -> anyhow::Error {
    let known: Vec<String> = m.apps.iter().rev().take(5).map(|a| a.name.as_ref().map(|n| format!("{n:?} ({})", a.app_id)).unwrap_or(a.app_id.clone())).collect();
    anyhow!("no app {target:?} in workspace {}; {}", m.id, if known.is_empty() { "it has started none".to_string() } else { format!("started last: {}", known.join(", ")) })
}

/// The end of an app's stdout or stderr log; works after the workspace stopped while its state folder exists.
pub fn read_app_log(id: &str, app: &str, stream: &str, tail_bytes: u64) -> Result<Value> {
    let m = load(id)?;
    let a = find_app(&m, app)?;
    let one = |p: &Option<PathBuf>| -> Value {
        match p {
            Some(p) if p.exists() => {
                let (text, bytes, cut) = tail(p, tail_bytes);
                json!({"path": p, "text": text, "bytes": bytes, "truncated": cut})
            }
            Some(p) => json!({"path": p, "text": "", "bytes": 0, "missing": true}),
            None => json!({"text": "", "note": "this app was started by an older version, without a log"}),
        }
    };
    let mut out = json!({"app_id": a.app_id, "name": a.name, "kind": a.kind, "running": a.runs(), "workspace_stopped": m.stopped});
    match stream {
        "stdout" => out["stdout"] = one(&a.stdout_log),
        "stderr" => out["stderr"] = one(&a.stderr_log),
        "both" | "" => {
            out["stdout"] = one(&a.stdout_log);
            out["stderr"] = one(&a.stderr_log);
        }
        other => bail!("stream must be stdout, stderr or both, not {other:?}"),
    }
    if a.kind == "terminal" {
        out["note"] = json!("a terminal's stdout log is its raw console output with VT sequences; workspace_terminal_read gives the screen as text");
    }
    Ok(out)
}

/// The agent's pointer: where the last posted pointer input went. A hidden desktop has no
/// cursor of its own and the real cursor is the user's, so this is kept per workspace.
pub fn set_pointer(id: &str, x: i32, y: i32) {
    let _ = fs::write(dir(id).join("pointer.json"), json!({"x": x, "y": y, "time": now()}).to_string());
}

pub fn pointer(id: &str) -> Value {
    fs::read_to_string(dir(id).join("pointer.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({"x": null, "y": null, "note": "no pointer input yet"}))
}

/// Files a workspace left in its state folder.
pub fn artifacts(id: &str, existing_only: bool) -> Result<Value> {
    valid_id(id)?;
    let d = dir(id);
    let mut items = vec![];
    let mut add = |kind: &str, p: PathBuf| {
        let exists = p.exists();
        if existing_only && !exists {
            return;
        }
        let bytes = fs::metadata(&p).ok().filter(|m| m.is_file()).map(|m| m.len());
        items.push(json!({"kind": kind, "path": p, "exists": exists, "bytes": bytes}));
    };
    add("manifest", d.join("manifest.json"));
    add("event_log", d.join("events.jsonl"));
    add("clipboard", d.join("clipboard.txt"));
    add("pointer", d.join("pointer.json"));
    add("browser_profile", d.join("browser-profile"));
    for (kind, sub) in [("app_log", "logs"), ("run_output", "runs"), ("screenshot", "screenshots")] {
        if let Ok(rd) = fs::read_dir(d.join(sub)) {
            let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            v.sort();
            for p in v {
                add(kind, p);
            }
        }
    }
    Ok(json!({"id": id, "dir": d, "artifacts": items}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{app, Workspace};

    fn window(pid: u32) -> WinInfo {
        WinInfo { window_id: 1, title: "Budget".into(), class: "XLMAIN".into(), pid, x: 0, y: 0, width: 10, height: 10, visible: true, minimized: false, z: 0 }
    }

    /// The pids of the windows that belong to an app, out of those of three programs.
    fn windows_of(ws: &Workspace, name: &str) -> Result<Vec<u32>> {
        let wm = WindowMatch { app: Some(name.into()), ..Default::default() };
        Ok(fitting(&load(&ws.id)?, &wm, [100, 200, 300].map(window).to_vec())?.iter().map(|w| w.pid).collect())
    }

    #[test]
    fn a_stop_that_was_written_over_is_written_again() {
        let ws = crate::testkit::Workspace::on_paper("writtenover", false, vec![]);
        let before = load(&ws.id).unwrap();
        let mut stopped = before.clone();
        stopped.stopped = true;
        mark_again(&stopped).unwrap();
        assert!(load(&ws.id).unwrap().stopped);
        save(&Manifest { session_id: "a new start".into(), ..before }).unwrap();
        mark_again(&stopped).unwrap();
        assert!(!load(&ws.id).unwrap().stopped);
    }

    #[test]
    fn an_app_the_workspace_does_not_know_has_no_windows() {
        let ws = Workspace::on_paper("unknown", false, vec![app("app-1", "excel", 100)]);
        assert_eq!(windows_of(&ws, "excel").unwrap(), [100]);
        assert_eq!(windows_of(&ws, "app-1").unwrap(), [100]);
        for name in ["excell", "Excel", "app-2"] {
            let e = windows_of(&ws, name).map_err(|e| e.to_string());
            assert!(e.as_ref().is_err_and(|e| e.contains(name) && e.contains("\"excel\" (app-1)")), "{name} fits {e:?}");
        }
    }

    #[test]
    fn a_name_used_again_means_the_app_started_last_that_runs() {
        const ENDED: u32 = 4_000_000_000;
        let me = std::process::id();
        let app = |app_id: &str, pid: u32| App { started: now(), process_made: win::made(pid), ..app(app_id, "excel", pid) };
        for (first, second, meant, why) in [
            (ENDED, me, me, "started again after the first one ended"),
            (me, ENDED, me, "the second start handed over to the first one and ended"),
            (ENDED, ENDED + 4, ENDED + 4, "both ended"),
        ] {
            let ws = Workspace::on_paper("again", false, vec![app("app-1", first), app("app-2", second)]);
            let wm = WindowMatch { app: Some("excel".into()), ..Default::default() };
            let found = fitting(&load(&ws.id).unwrap(), &wm, vec![window(first), window(second)]).unwrap();
            assert_eq!(found.iter().map(|w| w.pid).collect::<Vec<_>>(), [meant], "windows, when {why}");
            let r = kill_app(&ws.id, "excel", true).unwrap();
            assert_eq!(r["would_kill"]["pid"], meant, "the app to end, when {why}");
        }
    }

    #[derive(Deserialize)]
    struct Params {
        max_depth: Option<usize>,
        #[serde(flatten)]
        window: WindowMatch,
    }

    /// A program of the user, outside every workspace, waiting for input.
    struct Theirs(std::process::Child);

    impl Theirs {
        fn start() -> Theirs {
            let c = std::process::Command::new("cmd.exe").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
            Theirs(c)
        }

        fn alive(&mut self) -> bool {
            std::thread::sleep(Duration::from_millis(300));
            self.0.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Theirs {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Whether the process ends; Windows ends it a moment after it was told to.
    fn ends(pid: u32) -> bool {
        (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            !win::process_alive(pid)
        })
    }

    /// A workspace with a command of its own still running, and an app that ended long ago and
    /// whose pid now belongs to a program of the user.
    fn with_a_reused_pid(name: &str, theirs: &Theirs) -> (crate::testkit::Workspace, u32) {
        use crate::testkit::{app, Workspace};
        let ws = Workspace::start(name);
        let ping: Vec<String> = ["-n", "30", "127.0.0.1"].map(String::from).to_vec();
        let r = run_app(&ws.id, "ping.exe", &ping, None, &[], None, 300, 1000, false, &crate::Permissions::default()).unwrap();
        assert_eq!(r["still_running"], true, "{r}");
        let mut m = load(&ws.id).unwrap();
        let own = m.apps[0].pid;
        m.apps.push(app("app-9", "excel", theirs.0.id()));
        save(&m).unwrap();
        (ws, own)
    }

    #[test]
    fn stopping_ends_only_programs_of_the_workspace() {
        let mut theirs = Theirs::start();
        let (ws, own) = with_a_reused_pid("reusedstop", &theirs);
        assert!(theirs.alive());
        stop(&ws.id, false).unwrap();
        assert!(ends(own), "the workspace's own command still runs");
        assert!(theirs.alive(), "workspace_stop ended a program of the user that got the pid of an app that had ended");
    }

    #[test]
    fn killing_an_app_that_ended_leaves_its_pid_alone() {
        let mut theirs = Theirs::start();
        let (ws, own) = with_a_reused_pid("reusedkill", &theirs);
        let _ = kill_app(&ws.id, "excel", false);
        assert!(theirs.alive(), "workspace_kill_app ended a program of the user that got the pid of an app that had ended");
        kill_app(&ws.id, &own.to_string(), false).unwrap();
        assert!(ends(own), "the workspace's own command still runs");
    }

    #[test]
    fn a_program_that_got_the_pid_within_seconds_is_not_the_app() {
        let mut theirs = Theirs::start();
        let made = win::made(theirs.0.id()).unwrap();
        assert!(made > 0);
        let of = |process_made: Option<u64>| App { started: now(), process_made, ..app("app-1", "excel", theirs.0.id()) };
        assert!(of(Some(made)).runs() && of(None).runs());
        // The app was made a second earlier, or had ended before its time was noted.
        for other in [of(Some(made - 10_000_000)), of(Some(0))] {
            assert!(!other.runs() && !other.end(), "{:?} passes for a process made at {made}", other.process_made);
        }
        assert!(theirs.alive());
        // An app notes the time of its own process.
        let ws = Workspace::start("made");
        let job = win::open_job(&load(&ws.id).unwrap().job).unwrap();
        // Wine cannot tell which job a process is in.
        assert!(crate::testkit::on_wine() || win::made_in(&job, theirs.0.id()) == Some(0), "a program outside the workspace passes for the one just started");
        let r = run_app(&ws.id, "ping.exe", &["-n", "30", "127.0.0.1"].map(String::from), None, &[], None, 300, 1000, false, &crate::Permissions::default()).unwrap();
        let a = load(&ws.id).unwrap().apps[0].clone();
        assert_eq!((a.process_made, a.runs()), (win::made(a.pid), true), "{r}");
    }

    #[test]
    fn a_stop_while_a_launch_waits_for_its_turn_wins() {
        let key = Key::new("wpfstop");
        let ws = Workspace::on_paper("stopturn", false, vec![]);
        let id = ws.id.clone();
        let (held, is_held) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let lock = win::named_lock("Local\\agentws-wpf-setting");
            held.send(lock.is_some()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            update(&id, |m| m.stopped = true).unwrap();
        });
        assert!(is_held.recv().unwrap());
        let r = software_rendering_on(&key.path, || still_wanted(&ws.id));
        other.join().unwrap();
        let e = r.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("is stopped") && key.value().is_none(), "the program would start in a stopped workspace: {e:?}, {:?}", key.value());
    }

    #[test]
    fn no_program_starts_in_a_workspace_that_was_just_stopped() {
        let ws = Workspace::start("juststopped");
        update(&ws.id, |m| m.stopped = true).unwrap();
        let (out, err) = log_paths(&ws.id, "app-1").unwrap();
        let line = crate::line_for("ping.exe", &["-n", "30", "127.0.0.1"].map(String::from)).unwrap();
        std::env::set_var(START_ENV, serde_json::to_string(&ProgramStart { line, cwd: None, env: vec![], out, err: err.clone() }).unwrap());
        assert_eq!(start_command(&["program".into(), ws.id.clone()]), 0, "a program runs in a workspace that nobody watches");
        let why = fs::read_to_string(err).unwrap();
        assert!(why.contains("is stopped"), "{why}");
    }

    #[test]
    fn only_an_answer_of_reg_exe_says_that_a_value_is_not_set() {
        assert_eq!(reg_answer(Some(0), b"x").unwrap().as_deref(), Some("x"));
        assert_eq!(reg_answer(Some(1), b"").unwrap(), None);
        // It did not get to look: no room for another process, or ended from outside.
        assert!(reg_answer(Some(0xC000_0142u32 as i32), b"").is_err());
        assert!(reg_answer(None, b"").is_err());
    }

    #[test]
    fn a_stop_during_a_launch_leaves_a_program_of_the_user_alone() {
        let mut theirs = Theirs::start();
        let ws = Workspace::on_paper("stoppedlaunch", true, vec![]);
        assert!(add_app(&ws.id, &app("app-1", "excel", theirs.0.id())).is_err());
        assert!(theirs.alive(), "the pid of a program that had ended already belonged to one of the user");
    }

    #[test]
    fn the_program_is_always_quoted_and_arguments_stay_apart() {
        let p = crate::Permissions { configured: true, path: None, apps: vec!["revit.exe".into()], restricted: true };
        let line = |c: &str, a: &[&str]| command_line(c, &a.iter().map(|x| x.to_string()).collect::<Vec<_>>(), &p);
        assert_eq!(line(r"C:\nope\revit.exe", &[r"\..\..\Windows\System32\cmd.exe", "/c"]).unwrap(), r#""C:\nope\revit.exe" \..\..\Windows\System32\cmd.exe /c"#);
        assert_eq!(line(r#""C:\Program Files\Revit.exe""#, &[r"C:\My Files\", "x"]).unwrap(), r#""C:\Program Files\Revit.exe" "C:\My Files\\" x"#);
        assert!(line(r#""C:\Windows\cmd.exe" "C:\revit.exe""#, &[]).is_err());
        assert!(line("C:/Users/x/AppData/Local/Microsoft/WindowsApps/revit.exe", &[]).is_err());
    }

    #[test]
    fn a_program_that_ends_without_a_window_is_told_at_once() {
        let ws = crate::testkit::Workspace::start("nowindow");
        let log = dir(&ws.id).join("app-1.stderr");
        fs::write(&log, "no such project").unwrap();
        let open = crate::testkit::Window::open(&ws.desktop(), "Already open", true);
        let before = [open.hwnd as i64];
        // The copy that already runs starts a helper for what it was given, as a browser does.
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        let mut copy = std::process::Command::new("cmd.exe").arg("/q").creation_flags(0x0800_0000).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        let job = win::open_job(&load(&ws.id).unwrap().job).unwrap();
        assert_ne!(unsafe { windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job.0, copy.as_raw_handle()) }, 0);
        let running = win::job_pids(&job);
        copy.stdin.as_mut().unwrap().write_all(b"ping -n 40 127.0.0.1\r\n").unwrap();
        let t0 = Instant::now();
        while win::job_pids(&job).len() == running.len() {
            assert!(t0.elapsed() < Duration::from_secs(10), "no helper came");
            std::thread::sleep(Duration::from_millis(50));
        }
        let app = App { stderr_log: Some(log), ..crate::testkit::app("app-1", "form", 4_000_000_000) };
        let (id, t0) = (ws.id.clone(), Instant::now());
        let r = win::on_desktop(&ws.desktop(), move || first_window(&id, &app, (&before, &running), 20_000)).unwrap().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10), "waited {:?} for a window of a program that had ended", t0.elapsed());
        let note = r["note"].as_str().unwrap();
        assert!(note.contains("a copy that already runs") && note.contains(r#""Already open""#), "{note}");
        assert_eq!((&r["ended"], &r["stderr"]), (&json!(true), &json!("no such project")), "{r}");
        win::terminate_job(&job);
        let _ = copy.wait();
    }

    #[test]
    fn a_program_that_cannot_start_says_what_to_do() {
        let ws = crate::testkit::Workspace::start("nostart");
        let folder = crate::testkit::Folder::new("nostart");
        let text = folder.0.join("notes.txt");
        fs::write(&text, "x").unwrap();
        let start = |command: &str, cwd: Option<&str>| run_app(&ws.id, command, &[], cwd, &[], None, 1000, 1000, true, &crate::Permissions::default()).unwrap_err().to_string();
        let gone = start(r"C:\no\such\program.exe", None);
        assert!(gone.contains("no such program") && gone.contains("full path"), "{gone}");
        let document = start(&text.display().to_string(), None);
        assert!(document.contains("start its program"), "{document}");
        let folder = start("cmd.exe", Some(r"C:\no\such\folder"));
        assert!(folder.contains(r"cwd is not a folder: C:\no\such\folder"), "{folder}");
    }

    #[test]
    fn every_screenshot_keeps_its_own_file() {
        use crate::testkit::Workspace;
        let ws = Workspace::on_paper("shots", false, vec![]);
        // A name in the form used before, of the same second, counts as older.
        let mut names = vec![dir(&ws.id).join("screenshots").join(format!("{}-{}.png", now(), std::process::id()))];
        let take = |shade: u8| save_shot(&ws.id, image::RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255])), (0, 0), 1.0, vec![], None, None).unwrap();
        let shots: Vec<Shot> = (0..4).map(|n| take(n * 60)).collect();
        let lost = shots.iter().filter(|s| fs::read(&s.path).unwrap() != s.png).count();
        assert_eq!(lost, 0, "pictures of 4 overwritten by a later one: {:?}", shots.iter().map(|s| s.path.file_name().unwrap()).collect::<Vec<_>>());
        names.extend(shots.into_iter().map(|s| s.path));
        assert!(names.is_sorted(), "the cleanup would remove a newer picture first: {names:?}");
    }

    #[test]
    fn a_window_may_be_given_flat_or_nested() {
        let flat: Params = serde_json::from_value(json!({"title_contains": "Revit", "max_depth": 3})).unwrap();
        assert_eq!((flat.window.title_contains.as_deref(), flat.max_depth), (Some("Revit"), Some(3)));
        let nested: Params = serde_json::from_value(json!({"window": {"title": "Options", "class_name": "#32770"}})).unwrap();
        assert_eq!(nested.window.title_contains.as_deref(), Some("Options"));
        assert_eq!(nested.window.class_contains.as_deref(), Some("#32770"));
        let plain: Params = serde_json::from_value(json!({"window": "Filter"})).unwrap();
        assert_eq!(plain.window.title_contains.as_deref(), Some("Filter"));
        assert!(serde_json::from_value::<Params>(json!({"window": " "})).is_err());
        assert!(serde_json::from_value::<Params>(json!({"window": {"titel": "Options"}})).is_err());
        let none: Params = serde_json::from_value(json!({})).unwrap();
        assert!(none.window.is_empty());
    }

    /// A registry key of the test's own, in place of the one WPF reads. One test at a time has one,
    /// as there is one user setting.
    struct Key {
        path: String,
        _alone: std::sync::MutexGuard<'static, ()>,
    }

    impl Key {
        fn new(name: &str) -> Key {
            static ONE: Mutex<()> = Mutex::new(());
            let alone = ONE.lock().unwrap_or_else(|e| e.into_inner());
            crate::testkit::own_state();
            let k = Key { path: format!(r"HKCU\Software\agentws-test-{name}-{}", std::process::id()), _alone: alone };
            assert!(reg(&["add", &k.path, "/f"]));
            k
        }

        fn set(&self, value: &str) {
            assert!(reg(&["add", &self.path, "/v", "DisableHWAcceleration", "/t", "REG_DWORD", "/d", value, "/f"]));
        }

        fn value(&self) -> Option<String> {
            let out = std::process::Command::new("reg.exe").args(["query", &self.path, "/v", "DisableHWAcceleration"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).split_whitespace().find(|w| w.starts_with("0x")).map(String::from)
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            reg(&["delete", &self.path, "/f"]);
        }
    }

    #[test]
    fn the_user_s_own_wpf_setting_comes_back_as_it_was() {
        let key = Key::new("wpf");
        for before in [None, Some("1"), Some("0")] {
            if let Some(v) = before {
                key.set(v);
            }
            let old = key.value();
            let had = software_rendering_on(&key.path, || Ok(())).unwrap();
            assert_eq!(key.value().as_deref(), Some("0x1"));
            software_rendering_back(&key.path, had);
            assert_eq!(key.value(), old, "right: what the user had set");
        }
    }

    #[test]
    fn the_wpf_setting_is_left_alone_while_another_launch_has_it() {
        let key = Key::new("wpfheld");
        key.set("0");
        let ((held, is_held), (done, is_done)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let other = std::thread::spawn(move || {
            let lock = win::named_lock("Local\\agentws-wpf-setting");
            held.send(lock.is_some()).unwrap();
            let _ = is_done.recv();
        });
        assert!(is_held.recv().unwrap());
        let t0 = Instant::now();
        restore_wpf_setting_of(&key.path);
        fs::write(wpf_marker(), json!({"key": key.path, "before": null}).to_string()).unwrap();
        restore_wpf_setting_of(&key.path);
        let start = t0.elapsed();
        let _ = software_rendering_on(&key.path, || Ok(()));
        let value = key.value();
        done.send(()).unwrap();
        other.join().unwrap();
        let _ = fs::remove_file(wpf_marker());
        assert_eq!(value.as_deref(), Some("0x0"), "changed without the lock, so the other launch may take our value for the user's");
        assert!(start < Duration::from_secs(2), "a server that starts waits {start:?} for a launch of another one");
    }

    #[test]
    fn the_user_s_wpf_setting_is_kept_until_it_is_back() {
        let key = Key::new("wpfkept");
        key.set("1");
        // reg.exe refuses this type, as it may refuse a write for another reason.
        let before = Some(("REG_NONSENSE".to_string(), "0".to_string()));
        fs::create_dir_all(root()).unwrap();
        fs::write(wpf_marker(), json!({"key": key.path, "before": before}).to_string()).unwrap();
        put_wpf_switch_back(&key.path, &before);
        let kept = wpf_marker().exists();
        let _ = fs::remove_file(wpf_marker());
        assert!(kept, "our value is still on, and nothing tells the next server what the user had");
    }

    #[test]
    fn a_server_that_ends_during_a_launch_does_not_leave_the_wpf_setting() {
        let key = Key::new("wpfend");
        // The server ends here, before it puts the setting back. The next launch is a new server's.
        drop(software_rendering_on(&key.path, || Ok(())).unwrap());
        let had = software_rendering_on(&key.path, || Ok(())).unwrap();
        software_rendering_back(&key.path, had);
        assert_eq!(key.value(), None, "every WPF program of the user now renders in software for good");
    }

    #[test]
    fn the_next_server_puts_the_wpf_setting_back_when_it_starts() {
        let key = Key::new("wpfstart");
        key.set("0");
        drop(software_rendering_on(&key.path, || Ok(())).unwrap());
        restore_wpf_setting_of(&key.path);
        assert_eq!((key.value().as_deref(), wpf_marker().exists()), (Some("0x0"), false));
        // The user turned it on after that: it is theirs, and stays.
        key.set("1");
        restore_wpf_setting_of(&key.path);
        assert_eq!(key.value().as_deref(), Some("0x1"));
        // They changed it before the next server came.
        key.set("0");
        drop(software_rendering_on(&key.path, || Ok(())).unwrap());
        assert!(reg(&["delete", &key.path, "/v", WPF_SWITCH, "/f"]));
        restore_wpf_setting_of(&key.path);
        assert_eq!((key.value(), wpf_marker().exists()), (None, false));
    }
}

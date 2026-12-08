//! Workspace profiles: a saved setup (size, cwd, env, setup commands, startup apps) that
//! workspace_open_profile turns into a running workspace in one call. Stored as JSON in
//! %LOCALAPPDATA%\agent-workspace-windows\profiles.json, shaped like the Linux version's.
//! In commands, cwd and env values, {workspace_dir} becomes the workspace's state folder.

use crate::ws;
use crate::Permissions;
use anyhow::{anyhow, bail, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProfileSetupCommand {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Program and arguments, for example ["cmd.exe", "/c", "mkdir", "{workspace_dir}\\out"].
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProfileStartupApp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Full path of a classic program, then its arguments.
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    /// WPF software rendering for this app (Windows only; see workspace_launch_app).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub software_render: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceProfile {
    /// 1-64 letters, digits, '-' or '_'.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    /// Default working folder for setup commands and startup apps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    /// Commands run (and waited for) before the startup apps, like workspace_run_app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup_commands: Vec<ProfileSetupCommand>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup_apps: Vec<ProfileStartupApp>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    profiles: Vec<WorkspaceProfile>,
}

pub fn path() -> PathBuf {
    ws::root().join("profiles.json")
}

fn read() -> Result<Store> {
    match std::fs::read_to_string(path()) {
        Ok(s) => Ok(serde_json::from_str(s.trim_start_matches('\u{feff}')).map_err(|e| anyhow!("{} is not valid profile JSON: {e}", path().display()))?),
        // Only a missing file is an empty store; any other error must not let a save wipe it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(anyhow!("cannot read {}: {e}", path().display())),
    }
}

fn write(s: &Store) -> Result<()> {
    std::fs::create_dir_all(ws::root())?;
    let tmp = path().with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
    std::fs::rename(tmp, path())?;
    Ok(())
}

pub fn valid_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("profile id must be 1-64 letters, digits, '-' or '_'");
    }
    Ok(())
}

/// Shape and permission checks: ids, non-empty commands, programs in the app allowlist.
pub fn validate(p: &WorkspaceProfile, perms: &Permissions) -> Result<Vec<String>> {
    valid_id(&p.id)?;
    let mut warnings = vec![];
    for (i, c) in p.setup_commands.iter().enumerate() {
        let exe = c.command.first().ok_or_else(|| anyhow!("setup_commands[{i}].command is empty"))?;
        perms.check_app(exe)?;
    }
    for (i, a) in p.startup_apps.iter().enumerate() {
        let exe = a.command.first().ok_or_else(|| anyhow!("startup_apps[{i}].command is empty"))?;
        perms.check_app(exe)?;
        if exe.to_ascii_lowercase().contains(r"\windowsapps\") {
            bail!("startup_apps[{i}] is a Microsoft Store app alias; Store apps open on the user's desktop");
        }
        if !exe.contains('\\') && !exe.contains('/') {
            warnings.push(format!("startup_apps[{i}] {exe:?} is not a full path; it must be on PATH"));
        }
    }
    if let (Some(w), Some(h)) = (p.width, p.height) {
        if w < 200 || h < 200 {
            bail!("width and height must be at least 200");
        }
    }
    Ok(warnings)
}

pub fn list() -> Result<Value> {
    let s = read()?;
    Ok(json!({"path": path(), "profiles": s.profiles}))
}

pub fn get(id: &str) -> Result<WorkspaceProfile> {
    valid_id(id)?;
    read()?.profiles.into_iter().find(|p| p.id == id).ok_or_else(|| anyhow!("profile {id:?} was not found (profile_list shows the saved ones)"))
}

pub fn put(p: WorkspaceProfile, replace: bool, dry_run: bool, perms: &Permissions) -> Result<Value> {
    let warnings = validate(&p, perms)?;
    let mut s = read()?;
    let exists = s.profiles.iter().any(|x| x.id == p.id);
    if exists && !replace {
        bail!("profile {:?} exists; pass replace=true to overwrite it", p.id);
    }
    let action = if exists { "replace" } else { "create" };
    if dry_run {
        return Ok(json!({"dry_run": true, "would": action, "path": path(), "profile": p, "warnings": warnings}));
    }
    s.profiles.retain(|x| x.id != p.id);
    s.profiles.push(p.clone());
    s.profiles.sort_by(|a, b| a.id.cmp(&b.id));
    write(&s)?;
    Ok(json!({"saved": true, "action": action, "path": path(), "profile": p, "warnings": warnings}))
}

pub fn delete(id: &str, dry_run: bool) -> Result<Value> {
    let p = get(id)?;
    if dry_run {
        return Ok(json!({"dry_run": true, "would_delete": p}));
    }
    let mut s = read()?;
    s.profiles.retain(|x| x.id != id);
    write(&s)?;
    Ok(json!({"deleted": true, "profile": p}))
}

fn s(v: &str) -> String {
    v.to_string()
}

/// A starter profile, not saved: edge, chrome, browser-session, project-dev or app.
pub fn template(kind: &str, id: Option<String>, host_path: Option<String>, browser_path: Option<String>, user_data_dir: Option<String>) -> Result<WorkspaceProfile> {
    let browser = |kind: &str, exe: Option<String>, udd: String, id: String, desc: String| -> Result<WorkspaceProfile> {
        let exe = match exe {
            Some(e) => e,
            None => {
                let env = |k: &str| std::env::var(k).unwrap_or_default();
                if kind == "chrome" {
                    format!(r"{}\Google\Chrome\Application\chrome.exe", env("ProgramFiles"))
                } else {
                    format!(r"{}\Microsoft\Edge\Application\msedge.exe", env("ProgramFiles(x86)"))
                }
            }
        };
        let mut command = vec![exe];
        command.extend(crate::browser::flags(std::path::Path::new(&udd), 1280, 800));
        command.push(s("about:blank"));
        Ok(WorkspaceProfile {
            id,
            description: Some(desc),
            width: Some(1280),
            height: Some(800),
            cwd: None,
            env: vec![],
            setup_commands: vec![],
            startup_apps: vec![ProfileStartupApp { name: Some(s("browser")), command, cwd: None, env: vec![], software_render: false }],
        })
    };
    match kind.trim() {
        "edge" | "chrome" => {
            let k = kind.trim();
            browser(
                k,
                browser_path,
                s(r"{workspace_dir}\browser-profile"),
                id.unwrap_or_else(|| s(k)),
                format!("{} on a fresh profile in the workspace state folder, with DevTools on a loopback port, so workspace_browser_* tools drive it.", if k == "edge" { "Microsoft Edge" } else { "Google Chrome" }),
            )
        }
        "browser-session" | "browser_session" => {
            let udd = user_data_dir.or(host_path).ok_or_else(|| anyhow!("browser-session needs user_data_dir: a browser profile folder (a copy, not the one the user's browser has open)"))?;
            browser(
                "edge",
                browser_path,
                udd.clone(),
                id.unwrap_or_else(|| s("browser-session")),
                format!("Browser on the profile folder {udd}, with its logins. A browser opens one profile in one process: close the user's browser first or use a copied profile."),
            )
        }
        "project-dev" | "project_dev" => {
            let dir = host_path.or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string())).ok_or_else(|| anyhow!("give host_path"))?;
            Ok(WorkspaceProfile {
                id: id.unwrap_or_else(|| s("project-dev")),
                description: Some(format!("Project QA profile: commands and apps start in {dir}.")),
                width: None,
                height: None,
                cwd: Some(dir),
                env: vec![],
                setup_commands: vec![],
                startup_apps: vec![],
            })
        }
        "app" => {
            let exe = host_path.ok_or_else(|| anyhow!("app needs host_path: the full path of the program"))?;
            let name = std::path::Path::new(&exe).file_stem().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_else(|| s("app"));
            Ok(WorkspaceProfile {
                id: id.unwrap_or_else(|| name.clone()),
                description: Some(format!("Starts {exe} in the workspace.")),
                width: None,
                height: None,
                cwd: None,
                env: vec![],
                setup_commands: vec![],
                startup_apps: vec![ProfileStartupApp { name: Some(name), command: vec![exe], cwd: None, env: vec![], software_render: false }],
            })
        }
        other => bail!("unknown template {other:?}; use edge, chrome, browser-session, project-dev or app"),
    }
}

/// Replace {workspace_dir} with the workspace's state folder.
pub fn expand(v: &str, id: &str) -> String {
    v.replace("{workspace_dir}", &ws::dir(id).display().to_string())
}

pub fn env_pairs(global: &[EnvVar], own: &[EnvVar], id: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for e in global.iter().chain(own.iter()) {
        out.retain(|(k, _): &(String, String)| !k.eq_ignore_ascii_case(&e.name));
        out.push((e.name.clone(), expand(&e.value, id)));
    }
    out
}

pub fn find_program(exe: &str) -> Option<PathBuf> {
    let p = PathBuf::from(exe);
    if p.is_absolute() || exe.contains('\\') || exe.contains('/') {
        return p.is_file().then_some(p);
    }
    let exts: Vec<String> = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into()).split(';').map(|s| s.to_ascii_lowercase()).collect();
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let c = dir.join(exe);
        if c.is_file() {
            return Some(c);
        }
        for e in &exts {
            let c = dir.join(format!("{exe}{e}"));
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// Preflight a profile against this machine: programs found, allowed, not Store apps, browser
/// profile folders, session readiness and what must be acknowledged.
pub fn check(p: &WorkspaceProfile, perms: &Permissions) -> Value {
    let mut warnings: Vec<String> = vec![];
    let shape = match validate(p, perms) {
        Ok(w) => {
            warnings.extend(w);
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    };
    let entry = |kind: &str, i: usize, name: &Option<String>, cmd: &[String], warnings: &mut Vec<String>| -> Value {
        let exe = cmd.first().cloned().unwrap_or_default();
        // A program inside the workspace state folder can only be checked once the workspace exists.
        let in_workspace = exe.contains("{workspace_dir}");
        let found = if in_workspace { None } else { find_program(&exe) };
        let allowed = perms.check_app(&exe).is_ok();
        // Store app aliases are often short names on PATH: look at the resolved path too.
        let store = exe.to_ascii_lowercase().contains(r"\windowsapps\") || found.as_ref().map(|p| p.to_string_lossy().to_ascii_lowercase().contains(r"\windowsapps\")).unwrap_or(false);
        let browser = cmd.iter().any(|a| a.starts_with("--remote-debugging-port"));
        let udd = cmd.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).map(String::from);
        if found.is_none() && !in_workspace {
            warnings.push(format!("{kind}[{i}] {exe:?} was not found on this PC"));
        }
        if store {
            warnings.push(format!("{kind}[{i}] {exe:?} is a Microsoft Store app alias: it would open on the user's own desktop, so it is refused"));
        }
        if let Some(u) = &udd {
            if browser && !u.contains("{workspace_dir}") {
                warnings.push(format!("{kind}[{i}] opens the browser profile folder {u}: a browser opens one profile in one process, so close the browser that uses it (or use a copy)"));
            }
        }
        let state = if !allowed || store { "blocked" } else if in_workspace { "checked_at_start" } else if found.is_none() { "missing" } else { "ready" };
        json!({"kind": kind, "index": i, "name": name, "program": exe, "resolved": found, "allowed": allowed, "store_app": store, "browser": browser, "user_data_dir": udd, "state": state})
    };
    let mut caps = vec![];
    for (i, c) in p.setup_commands.iter().enumerate() {
        caps.push(entry("setup_commands", i, &c.name, &c.command, &mut warnings));
    }
    for (i, a) in p.startup_apps.iter().enumerate() {
        caps.push(entry("startup_apps", i, &a.name, &a.command, &mut warnings));
    }
    if let Some(c) = &p.cwd {
        if !c.contains("{workspace_dir}") && !std::path::Path::new(c).is_dir() {
            warnings.push(format!("cwd {c:?} does not exist"));
        }
    }
    let session = crate::win::session_id();
    let ok = shape.is_ok() && caps.iter().all(|c| c["state"] == "ready" || c["state"] == "checked_at_start") && session != 0;
    json!({
        "id": p.id,
        "ok": ok,
        "shape": shape.err().map(|e| json!({"error": e})).unwrap_or(json!("valid")),
        "session": {"interactive": session != 0, "user_desktop": crate::win::input_desktop_name()},
        "policy": {"allowlist_configured": perms.restricted, "apps": perms.apps},
        "capabilities": caps,
        "warnings": warnings,
        "requires": {"acknowledge_hidden_workspace": true, "live_control": "active", "dry_run_available": true},
        "next": "workspace_open_profile with dry_run=true, then acknowledge_hidden_workspace=true"
    })
}

pub fn read_file(json_path: &str) -> Result<WorkspaceProfile> {
    let s = std::fs::read_to_string(json_path).map_err(|e| anyhow!("cannot read {json_path}: {e}"))?;
    // Windows PowerShell 5 writes UTF-8 with a byte order mark.
    serde_json::from_str(s.trim_start_matches('\u{feff}')).map_err(|e| anyhow!("{json_path} is not a valid profile: {e}"))
}

/// Validate a profile JSON file without saving it.
pub fn validate_file(json_path: &str, perms: &Permissions) -> Result<Value> {
    let p = read_file(json_path)?;
    let check = check(&p, perms);
    Ok(json!({"valid": check["shape"] == "valid", "path": json_path, "profile": p, "check": check}))
}

pub fn import(json_path: &str, replace: bool, dry_run: bool, perms: &Permissions) -> Result<Value> {
    let p = read_file(json_path)?;
    let mut v = put(p, replace, dry_run, perms)?;
    v["imported_from"] = json!(json_path);
    Ok(v)
}

/// Return a profile; with output_path, also write it as JSON there (a folder gets <id>.json).
pub fn export(id: &str, output_path: Option<&str>, replace: bool) -> Result<Value> {
    let p = get(id)?;
    let Some(out) = output_path else {
        return Ok(json!({"id": id, "wrote": false, "profile": p}));
    };
    let mut path = PathBuf::from(out);
    if path.is_dir() {
        path = path.join(format!("{id}.json"));
    }
    if path.exists() && !replace {
        bail!("{} exists; pass replace=true to overwrite it", path.display());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&p)?))?;
    Ok(json!({"id": id, "wrote": true, "output_path": path, "profile": p}))
}

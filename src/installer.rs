//! Double-click setup: when the exe is started with no arguments (from Explorer or an email
//! download), it installs itself for the current user and wires itself into Claude Desktop.
//! Claude Desktop starts the installed copy with "mcp", so the two never mix.

use crate::win;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The name of this server in Claude's settings.
const ENTRY: &str = "agent-workspace";

/// The variable that names the file with the limit on apps. Windows ignores case in such names.
const LIMIT: &str = "AGENT_WORKSPACE_PERMISSIONS";

/// What a build's setup says and sets up (AW_SETUP_PROFILE at build time; see build.rs).
struct Profile {
    apps: Vec<String>,
    recipes: String,
    rtl: bool,
    title: String,
    ask: String,
    done: String,
    done_reopen: String,
    apps_kept: String,
    failed: String,
}

fn profile() -> Profile {
    let p: Value = serde_json::from_str(crate::guides::SETUP_PROFILE).unwrap_or(json!({}));
    let s = |k: &str, d: &str| p[k].as_str().unwrap_or(d).to_string();
    Profile {
        apps: p["apps"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
        recipes: s("recipes", r"Documents\agent-recipes"),
        rtl: p["rtl"].as_bool().unwrap_or(false),
        title: s("title", "Claude"),
        ask: s("ask", "Install the agent workspace for Claude on this PC?\n\nClaude will be able to work in apps in a hidden window of its own, without moving your mouse.\nClaude will close and reopen by itself. Workspaces that are open now lose their viewer and their terminals."),
        done: s("done", "Installed. Claude has reopened and is ready."),
        done_reopen: s("done_reopen", "Installed.\nIf Claude is open, quit it (also from the icon by the clock) and open it again."),
        apps_kept: s("apps_kept", "Setup kept the list of allowed apps that was already on this PC:"),
        failed: s("failed", "Setup did not finish. Send a screenshot of this message to whoever set this up."),
    }
}

fn msg(text: &str, flags: u32) -> i32 {
    let p = profile();
    let t = win::wide(text);
    let c = win::wide(&p.title);
    let rtl = if p.rtl { MB_RTLREADING | MB_RIGHT } else { 0 };
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags | rtl | MB_SETFOREGROUND | MB_TOPMOST) }
}

fn env_path(k: &str) -> Result<PathBuf> {
    std::env::var(k).map(PathBuf::from).map_err(|_| anyhow!("{k} is not set"))
}

struct Proc {
    pid: u32,
    exe: String,
}

fn processes(name: &str) -> Vec<Proc> {
    win::processes().into_iter().filter(|p| p.name.eq_ignore_ascii_case(name)).map(|p| Proc { pid: p.pid, exe: win::process_image(p.pid) }).collect()
}

/// Claude's settings as they are on disk. Only a missing file is empty: one that cannot be read
/// holds settings of the user's, and setup stops instead of writing over them.
fn read_config(cfg_path: &Path) -> Result<Option<Value>> {
    let bytes = match std::fs::read(cfg_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("could not read {}", cfg_path.display())),
    };
    let s = String::from_utf8(bytes).map_err(|_| anyhow!("{} is not UTF-8 text and was left as it is. Open it in Notepad, save it with the encoding UTF-8 and run this again", cfg_path.display()))?;
    let cfg: Value = serde_json::from_str(s.trim_start_matches('\u{feff}')).with_context(|| format!("{} is not valid JSON", cfg_path.display()))?;
    if !cfg.is_object() {
        bail!("Claude settings are not a JSON object");
    }
    Ok(Some(cfg))
}

/// The file itself when the settings are a link, as in a folder of dotfiles: a link that is replaced
/// is one no more, and the file it led to keeps the old settings.
fn linked_file(cfg_path: &Path) -> Result<PathBuf> {
    if !cfg_path.is_symlink() {
        return Ok(cfg_path.to_path_buf());
    }
    cfg_path.canonicalize().with_context(|| format!("{} is a link, and the file it leads to cannot be opened. Correct or delete the link and run this again", cfg_path.display()))
}

/// A file that is marked read-only opens as any other and is refused only when it is replaced.
fn not_read_only(cfg_path: &Path) -> Result<()> {
    if std::fs::metadata(cfg_path).is_ok_and(|m| m.permissions().readonly()) {
        bail!("{} is marked read-only and was left as it is. Right-click it, choose Properties, clear Read-only and run this again", cfg_path.display());
    }
    Ok(())
}

/// Replace Claude's settings in one step, with a copy of the file as it was next to it.
fn save_config(cfg_path: &Path, cfg: &Value) -> Result<()> {
    let cfg_path = &linked_file(cfg_path)?;
    not_read_only(cfg_path)?;
    let text = serde_json::to_vec_pretty(cfg)?;
    let backup = cfg_path.exists().then(|| cfg_path.with_extension(format!("json.bak-{}", crate::ws::now())));
    let tmp = cfg_path.with_extension("json.tmp");
    let copied = backup.as_ref().map_or(Ok(0), |b| std::fs::copy(cfg_path, b));
    copied.and_then(|_| std::fs::write(&tmp, text)).and_then(|_| std::fs::rename(&tmp, cfg_path)).map_err(|e| {
        // Both hold the user's other servers, with their tokens.
        for half in backup.iter().chain([&tmp]) {
            let _ = std::fs::remove_file(half);
        }
        not_replaced(cfg_path, e)
    })
}

fn not_replaced(cfg_path: &Path, e: std::io::Error) -> anyhow::Error {
    anyhow!("could not replace {} ({e}), so it is as it was. Another program may have it open: quit Claude, also from the icon by the clock, close the file elsewhere and run this again", cfg_path.display())
}

fn write_config(cfg_path: &Path, exe: &Path, perm: &Path, recipes: &Path) -> Result<()> {
    std::fs::create_dir_all(cfg_path.parent().unwrap())?;
    save_config(cfg_path, &new_config(cfg_path, exe, perm, recipes)?)
}

/// Claude's settings with the server in them, or why setup cannot write them.
fn new_config(cfg_path: &Path, exe: &Path, perm: &Path, recipes: &Path) -> Result<Value> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    let mut cfg = read_config(cfg_path)?.unwrap_or_else(|| json!({}));
    let servers = cfg.as_object_mut().unwrap().entry("mcpServers").or_insert_with(|| Value::Object(Map::new()));
    let servers = servers.as_object_mut().ok_or_else(|| anyhow!("mcpServers is not an object"))?;
    let entry = servers.entry(ENTRY).or_insert_with(|| json!({}));
    set_up_entry(entry, exe, perm, recipes);
    check_entry(entry).with_context(|| format!("the server {ENTRY} in {} would not start. Correct that entry, or take it out, and run setup again. Nothing in Claude's settings was changed", cfg_path.display()))?;
    // To replace a file is to delete the old one, which a program that has it open may not allow.
    let file = linked_file(cfg_path)?;
    not_read_only(&file)?;
    match std::fs::OpenOptions::new().access_mode(DELETE).open(&file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(not_replaced(&file, e)),
        _ => Ok(cfg),
    }
}

/// Take the server's entry out of Claude's settings and leave the rest as it is. Returns false
/// when there is none.
fn remove_from_config(cfg_path: &Path) -> Result<bool> {
    let Some(mut cfg) = read_config(cfg_path)? else { return Ok(false) };
    // Not remove(): it moves the last server into the gap.
    if cfg.get_mut("mcpServers").and_then(|s| s.as_object_mut()).and_then(|s| s.shift_remove(ENTRY)).is_none() {
        return Ok(false);
    }
    save_config(cfg_path, &cfg)?;
    Ok(true)
}

/// Point the server's entry at this program. What the user set in it stays: a folder, a
/// permissions file and any other argument, variable or field.
fn set_up_entry(entry: &mut Value, exe: &Path, perm: &Path, recipes: &Path) {
    if !entry.is_object() {
        *entry = json!({});
    }
    entry["command"] = json!(exe);
    if !entry["env"].is_object() {
        entry["env"] = json!({});
    }
    let env = entry["env"].as_object_mut().unwrap();
    // A variable with no value is one that is not set, and keeps the server from starting.
    env.retain(|k, v| !k.eq_ignore_ascii_case(LIMIT) || v.as_str().is_some_and(|v| !v.trim().is_empty()));
    if !env.keys().any(|k| k.eq_ignore_ascii_case("AGENT_WORKSPACE_RECIPES")) {
        env.insert("AGENT_WORKSPACE_RECIPES".into(), json!(recipes));
    }
    let limit_in_env = env.keys().any(|k| k.eq_ignore_ascii_case(LIMIT));
    let is_limit = |a: &str| a == "--permissions" || a.starts_with("--permissions=");
    let mut args: Vec<Value> = entry["args"].as_array().cloned().unwrap_or_default();
    if args.first() != Some(&json!("mcp")) {
        // The arguments of another program that started the server, such as cmd /c. Only the limit is the server's.
        let at = args.iter().position(|a| a.as_str().is_some_and(is_limit));
        let limit = at.map_or(vec![], |at| args[at..].iter().take(if args[at] == "--permissions" { 2 } else { 1 }).cloned().collect());
        args = [vec![json!("mcp")], limit].concat();
    }
    // --permissions wins over the variable, so it must not join a limit the user set there.
    if !limit_in_env && !args.iter().filter_map(|a| a.as_str()).any(is_limit) {
        args.extend([json!("--permissions"), json!(perm)]);
    }
    entry["args"] = json!(args);
}

/// Would the server start with this entry? What the user set in it stays as it is, so a slip in it
/// is told, not repaired: repaired wrong, the limit on apps would be gone without a word.
fn check_entry(entry: &Value) -> Result<()> {
    let args = entry["args"].as_array().into_iter().flatten().map(|a| a.as_str().map(String::from).ok_or_else(|| anyhow!("argument {a} is not text")));
    let args: Vec<String> = std::iter::once(Ok("server".into())).chain(args).collect::<Result<_>>()?;
    let in_env = entry["env"].as_object().into_iter().flatten().find(|(k, _)| k.eq_ignore_ascii_case(LIMIT)).and_then(|(_, v)| v.as_str());
    let file = crate::permissions_arg(&args)?.or(in_env.map(String::from));
    if file.is_some() {
        crate::Permissions::load(file)?;
    }
    Ok(())
}

/// The app allowlist this build sets up (empty = no limit). A list already on this PC stays,
/// because it may be the user's; only one that is empty, so sets no limit, gets this build's.
/// Returns whether a list other than this build's was kept.
fn write_permissions(path: &Path, apps: &[String]) -> Result<bool> {
    let ours = json!({"apps": apps});
    match std::fs::read(path) {
        Ok(b) => {
            let there: Value = serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).unwrap_or_default();
            if there["apps"] == ours["apps"] {
                return Ok(false);
            }
            // One that cannot be read may hold a limit too.
            if there["apps"].as_array().is_none_or(|a| !a.is_empty()) {
                return Ok(true);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
    }
    std::fs::write(path, serde_json::to_vec_pretty(&ours)?)?;
    Ok(false)
}

/// Is this the program of Claude Desktop? Claude Code is a claude.exe too, in a folder that
/// depends on how it was installed, so only the places of Claude Desktop itself count:
/// ...\AnthropicClaude\[app-1.2.3\]claude.exe from the older installer, and
/// ...\WindowsApps\Claude_1.2.3_x64__id\app\claude.exe from the Windows package.
fn is_desktop(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    match exe.split('\\').collect::<Vec<_>>()[..] {
        [.., "anthropicclaude", "claude.exe"] => true,
        [.., "anthropicclaude", version, "claude.exe"] => version.starts_with("app-"),
        [.., "windowsapps", package, "app", "claude.exe"] => {
            let name = package.split('_').next().unwrap_or("");
            name == "claude" || name.ends_with(".claude")
        }
        _ => false,
    }
}

/// The processes of Claude Desktop among all those named claude.exe. One whose path Windows does
/// not tell is left alone.
fn desktop_processes(all: &[Proc]) -> Vec<&Proc> {
    all.iter().filter(|p| is_desktop(&p.exe)).collect()
}

/// The program to start again: Claude Desktop's own, not a helper below it.
fn desktop_exe(desktop: &[&Proc]) -> Option<String> {
    desktop.iter().map(|p| p.exe.clone()).min_by_key(|e| e.len())
}

/// Quit Claude Desktop and start it again so it loads the new server. Returns false if it could
/// not be restarted (then the user is asked to open it).
fn restart_claude() -> bool {
    let all = processes("claude.exe");
    let desktop = desktop_processes(&all);
    if desktop.is_empty() {
        return false;
    }
    let exe = desktop_exe(&desktop);
    for p in &desktop {
        win::kill_pid(p.pid);
    }
    std::thread::sleep(std::time::Duration::from_secs(3));
    match exe {
        Some(e) if !e.to_ascii_lowercase().contains(r"\windowsapps\") => std::process::Command::new(e).spawn().is_ok(),
        _ => false,
    }
}

fn hide_console() {
    unsafe {
        let h = windows_sys::Win32::System::Console::GetConsoleWindow();
        if !h.is_null() {
            ShowWindow(h, SW_HIDE);
        }
    }
}

pub fn run() -> Result<()> {
    hide_console();
    let p = profile();
    if msg(&p.ask, MB_OKCANCEL | MB_ICONQUESTION) != IDOK {
        return Ok(());
    }
    match install() {
        Ok(i) => {
            let mut text = if i.restarted { p.done } else { p.done_reopen };
            if let Some(list) = i.apps_kept {
                text += &format!("\n\n{}\n{}", p.apps_kept, list.display());
            }
            msg(&text, MB_OK | MB_ICONINFORMATION);
            Ok(())
        }
        Err(e) => {
            msg(&format!("{}\n\n{e:#}", p.failed), MB_OK | MB_ICONERROR);
            Err(e)
        }
    }
}

/// Claude Desktop's settings file.
fn claude_config() -> Result<PathBuf> {
    Ok(env_path("APPDATA")?.join("Claude").join("claude_desktop_config.json"))
}

/// Settings of a Claude Desktop from the Windows package, which may read a copy in a folder of its
/// own, that name this server.
fn packaged_configs(local: &Path) -> Vec<PathBuf> {
    let below = |dir: &str, rest: &str| -> Vec<PathBuf> {
        let folders = std::fs::read_dir(local.join(dir)).into_iter().flatten().flatten();
        folders.filter(|e| e.file_name().to_string_lossy().to_ascii_lowercase().contains("claude_")).map(|e| e.path().join(rest).join("claude_desktop_config.json")).collect()
    };
    let mut all = below("Packages", r"LocalCache\Roaming\Claude");
    all.extend(below("Claude-Data", ""));
    all.retain(|p| matches!(read_config(p), Ok(Some(c)) if !c["mcpServers"][ENTRY].is_null()));
    all
}

pub struct Uninstalled {
    pub config: PathBuf,
    /// Whether it had the server in it.
    pub removed: bool,
    /// Other settings of Claude Desktop that name the server. They are left as they are.
    pub others: Vec<PathBuf>,
}

/// Undo what setup did to Claude: its settings no longer name this server.
pub fn uninstall() -> Result<Uninstalled> {
    let config = claude_config()?;
    let removed = remove_from_config(&config)?;
    Ok(Uninstalled { config, removed, others: packaged_configs(&env_path("LOCALAPPDATA")?) })
}

pub struct Installed {
    /// Claude Desktop was closed and opened again.
    pub restarted: bool,
    /// The list of allowed apps that was on this PC and differs from this build's.
    pub apps_kept: Option<PathBuf>,
}

pub fn install() -> Result<Installed> {
    let dir = env_path("LOCALAPPDATA")?.join("AgentWorkspace");
    let target = dir.join("agent-workspace-windows.exe");
    let p = profile();
    let mut recipes = env_path("USERPROFILE")?;
    for part in p.recipes.split(['\\', '/']).filter(|x| !x.is_empty()) {
        recipes.push(part);
    }
    let cfg = claude_config()?;
    let mut guides = 0;
    let apps_kept = set_up(&std::env::current_exe()?, &target, &cfg, &recipes, &p.apps, || {
        guides = crate::guides::install_bundled()?;
        // Old copies started by Claude hold the file open; end them before replacing it.
        for p in processes("agent-workspace-windows.exe") {
            if p.pid != std::process::id() && Path::new(&p.exe) == target.as_path() {
                win::kill_pid(p.pid);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        Ok(())
    })?;
    let log = format!("installed {} at {}; config {}; skill files {} in {}\n", env!("CARGO_PKG_VERSION"), target.display(), cfg.display(), guides, crate::guides::skills_dir().display());
    let _ = std::fs::write(dir.join("install.log"), log);
    Ok(Installed { restarted: restart_claude(), apps_kept })
}

/// Put the program and its files in place and the server in Claude's settings. What can refuse comes
/// before `end_old`, which ends the copies that run: with them go open workspaces.
/// Returns the list of allowed apps when another one than this build's was kept.
fn set_up(me: &Path, target: &Path, cfg: &Path, recipes: &Path, apps: &[String], end_old: impl FnOnce() -> Result<()>) -> Result<Option<PathBuf>> {
    let dir = target.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    std::fs::create_dir_all(recipes)?;
    let perm = dir.join("permissions.json");
    let kept = write_permissions(&perm, apps)?.then(|| perm.clone());
    new_config(cfg, target, &perm, recipes)?;
    end_old()?;
    if me != target {
        std::fs::copy(me, target).with_context(|| format!("could not copy to {}", target.display()))?;
    }
    write_config(cfg, target, &perm, recipes)?;
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Folder;

    /// PERM and MINE in the old settings are two files that hold a list of apps.
    fn install_over(old: &[u8]) -> (Result<()>, Vec<u8>) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let f = Folder::new(&format!("config{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
        let (cfg, perm, mine) = (f.0.join("claude_desktop_config.json"), f.0.join("permissions.json"), f.0.join("mine.json"));
        std::fs::write(&perm, r#"{"apps": ["revit.exe"]}"#).unwrap();
        std::fs::write(&mine, r#"{"apps": ["excel.exe"]}"#).unwrap();
        let as_json = |p: &Path| p.display().to_string().replace('\\', r"\\");
        // Settings in another encoding stay byte for byte.
        let old = std::str::from_utf8(old).map(|s| s.replace("MINE", &as_json(&mine)).into_bytes()).unwrap_or(old.to_vec());
        std::fs::write(&cfg, &old).unwrap();
        let r = write_config(&cfg, Path::new(r"C:\new\aw.exe"), &perm, Path::new(r"C:\new\recipes"));
        let now = std::fs::read(&cfg).unwrap();
        (r, std::str::from_utf8(&now).map(|s| s.replace(&as_json(&mine), "MINE").replace(&as_json(&perm), "PERM").into_bytes()).unwrap_or(now.clone()))
    }

    #[test]
    fn a_config_that_cannot_be_read_as_utf8_is_not_replaced() {
        let old = r#"{"mcpServers":{"notes":{"command":"C:\\Users\\דנה\\notes.exe"}}}"#;
        // As a control, the same settings in UTF-8 keep the other server.
        let (r, now) = install_over(old.as_bytes());
        assert!(r.is_ok() && String::from_utf8(now).unwrap().contains("notes.exe"));

        let utf16: Vec<u8> = [0xff, 0xfe].into_iter().chain(old.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let ansi: Vec<u8> = old.chars().map(|c| if c.is_ascii() { c as u8 } else { (c as u32 - 0x5d0 + 0xe0) as u8 }).collect();
        for (kind, bytes) in [("UTF-16", utf16), ("ANSI", ansi)] {
            let (r, now) = install_over(&bytes);
            let kept = now == bytes || String::from_utf8_lossy(&now).contains("notes.exe");
            assert!(kept, "{kind}: the user's other server is gone, and setup said {r:?}. The file is now {}", String::from_utf8_lossy(&now));
            assert!(r.is_err(), "{kind}: setup did nothing and said that it worked");
        }
    }

    #[test]
    fn a_second_install_keeps_what_the_user_added_to_the_entry() {
        let old = r#"{"mcpServers":{"agent-workspace":{"command":"C:\\old\\aw.exe","args":["mcp"],"env":{"AGENT_WORKSPACE_NOTES":"D:\\notes"}}}}"#;
        let (r, now) = install_over(old.as_bytes());
        r.unwrap();
        let now: Value = serde_json::from_slice(&now).unwrap();
        let entry = &now["mcpServers"]["agent-workspace"];
        assert_eq!(entry["command"], r"C:\new\aw.exe");
        assert_eq!(entry["env"]["AGENT_WORKSPACE_NOTES"], r"D:\notes", "{entry}");
        // What this build needs and the entry did not have is added.
        assert_eq!((&entry["args"], &entry["env"]["AGENT_WORKSPACE_RECIPES"]), (&json!(["mcp", "--permissions", "PERM"]), &json!(r"C:\new\recipes")));
    }

    #[test]
    fn a_second_install_keeps_the_limit_and_the_folder_named_in_the_entry() {
        for (args, env) in [
            (json!(["mcp", "--permissions", "MINE"]), json!({"AGENT_WORKSPACE_RECIPES": r"D:\recipes"})),
            (json!(["mcp", "--permissions=MINE"]), json!({"AGENT_WORKSPACE_RECIPES": r"D:\recipes"})),
            (json!(["mcp"]), json!({"AGENT_WORKSPACE_PERMISSIONS": "MINE", "AGENT_WORKSPACE_RECIPES": r"D:\recipes"})),
            (json!(["mcp"]), json!({"agent_workspace_permissions": "MINE", "Agent_Workspace_Recipes": r"D:\recipes"})),
        ] {
            let old = json!({"mcpServers": {"agent-workspace": {"command": r"C:\old\aw.exe", "args": args, "env": env, "disabled": true}}});
            let (r, now) = install_over(old.to_string().as_bytes());
            r.unwrap();
            let now: Value = serde_json::from_slice(&now).unwrap();
            assert_eq!(now["mcpServers"]["agent-workspace"], json!({"command": r"C:\new\aw.exe", "args": args, "env": env, "disabled": true}));
        }
    }

    #[test]
    fn setup_never_leaves_an_entry_that_the_server_refuses() {
        let install = |args: Value, env: Value| {
            let old = json!({"mcpServers": {"agent-workspace": {"command": "old.exe", "args": args, "env": env}}}).to_string();
            let (r, now) = install_over(old.as_bytes());
            let now = String::from_utf8(now).unwrap();
            let entry = serde_json::from_str::<Value>(&now).unwrap()["mcpServers"]["agent-workspace"].clone();
            (r, now == old, entry)
        };
        // Started through cmd, with and without a limit; a variable that says nothing.
        for (args, env, then) in [
            (json!(["/c", "old.exe", "mcp"]), json!({}), json!(["mcp", "--permissions", "PERM"])),
            (json!(["/c", "old.exe", "mcp", "--permissions", "MINE"]), json!({}), json!(["mcp", "--permissions", "MINE"])),
            (json!(["/c", "old.exe", "mcp", "--permissions=MINE"]), json!({}), json!(["mcp", "--permissions=MINE"])),
            (json!(["mcp"]), json!({"AGENT_WORKSPACE_PERMISSIONS": ""}), json!(["mcp", "--permissions", "PERM"])),
            (json!(["mcp"]), json!({"AGENT_WORKSPACE_PERMISSIONS": null}), json!(["mcp", "--permissions", "PERM"])),
        ] {
            let (r, _, entry) = install(args.clone(), env);
            assert!(r.is_ok(), "{args}: {r:?}");
            assert_eq!(entry["args"], then, "from {args}");
        }
        // What only the user can put right is told, and their file stays as it was.
        for (args, env, says) in [
            (json!(["mcp", "--permissions", "MINE", "--permissions", "MINE"]), json!({}), "twice"),
            (json!(["mcp", "--verbose"]), json!({}), "--verbose"),
            (json!(["mcp", "--permissions"]), json!({}), "needs a file"),
            (json!(["mcp", "--permissions", r"D:\gone.json"]), json!({}), "gone.json"),
            (json!(["mcp"]), json!({"AGENT_WORKSPACE_PERMISSIONS": r"D:\gone.json"}), "gone.json"),
        ] {
            let (r, same, _) = install(args.clone(), env);
            let e = format!("{:#}", r.expect_err(&args.to_string()));
            assert!(e.contains(says) && e.contains("run setup again") && same, "{args}: {e}");
        }
    }

    #[test]
    fn a_second_install_keeps_the_user_s_app_limit() {
        let f = Folder::new("allowlist");
        let path = f.0.join("permissions.json");
        let load = || crate::Permissions::load(Some(path.display().to_string())).unwrap();
        write_permissions(&path, &["revit.exe".into()]).unwrap();
        assert!(load().check_app("cmd.exe").is_err(), "a first install sets this build's list");

        std::fs::write(&path, r#"{"apps": ["excel.exe"]}"#).unwrap();
        write_permissions(&path, &[]).unwrap();
        assert!(load().check_app("cmd.exe").is_err(), "the limit the user set is gone: {:?}", load());
    }

    #[test]
    fn setup_says_when_it_kept_another_list_of_apps() {
        let f = Folder::new("allowlist-kept");
        let path = f.0.join("permissions.json");
        let setup = |there: &str| {
            std::fs::write(&path, there).unwrap();
            let kept = write_permissions(&path, &["revit.exe".into()]).unwrap();
            (kept, std::fs::read_to_string(&path).unwrap())
        };
        // No limit yet: this build's list is set.
        for none in [r#"{"apps": []}"#, r#"{"apps": [], "note": "x"}"#] {
            let (kept, now) = setup(none);
            assert!(!kept && now.contains("revit.exe"), "{now}");
        }
        let (_, now) = setup(r#"{"apps": []}"#);
        assert!(!setup(&now).0, "the same list is nothing to report");
        for users in [r#"{"apps": ["excel.exe"]}"#, "\u{feff}{\"apps\": [\"excel.exe\"]}", r#"{"app": ["excel.exe"]}"#, r#"{"apps": ["excel.exe""#] {
            assert_eq!(setup(users), (true, users.to_string()));
        }
    }

    #[test]
    fn only_claude_desktop_is_closed_and_started_again() {
        const DESKTOP: &str = r"C:\Users\dana\AppData\Local\AnthropicClaude\app-1.2.3\claude.exe";
        let all: Vec<Proc> = [
            DESKTOP,
            r"C:\Users\dana\AppData\Roaming\Claude\claude-code\2.1.0\claude.exe",
            // Claude Code as its own installer, WinGet and the VS Code extension put it.
            r"C:\Users\dana\.local\bin\claude.exe",
            r"C:\Users\dana\AppData\Local\Microsoft\WinGet\Packages\Anthropic.ClaudeCode_x\claude.exe",
            r"C:\Users\dana\.vscode\extensions\anthropic.claude-code-2.1.0-win32-x64\resources\native-binary\claude.exe",
            // Another user's program: Windows does not tell its path.
            "",
        ]
        .iter()
        .enumerate()
        .map(|(n, exe)| Proc { pid: n as u32 + 1, exe: exe.to_string() })
        .collect();
        let closed = desktop_processes(&all);
        assert_eq!(
            (closed.iter().map(|p| p.exe.as_str()).collect::<Vec<_>>(), desktop_exe(&closed).as_deref()),
            (vec![DESKTOP], Some(DESKTOP)),
            "left: what setup closes, with the user's work in it, and what it starts again as Claude Desktop"
        );
        assert!(is_desktop(r"C:\Program Files\WindowsApps\Claude_1.2.3.0_x64__pzs8sxrjxfjjc\app\Claude.exe"));
        assert!(!is_desktop(r"C:\Users\dana\AppData\Local\Packages\Claude_pzs8sxrjxfjjc\LocalCache\Roaming\Claude\claude-code\2.1.0\claude.exe"));
        // What the Windows package brings besides its main program.
        assert!(!is_desktop(r"C:\Program Files\WindowsApps\Claude_1.2.3.0_x64__pzs8sxrjxfjjc\app\resources\claude-code\claude.exe"));
    }

    #[test]
    fn uninstall_names_the_settings_of_a_packaged_claude() {
        let f = Folder::new("packaged");
        let put = |dir: &str, text: &str| {
            let d = f.0.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("claude_desktop_config.json"), text).unwrap();
            d.join("claude_desktop_config.json")
        };
        let ours = r#"{"mcpServers":{"agent-workspace":{"command":"aw.exe"}}}"#;
        let a = put(r"Packages\Claude_x1\LocalCache\Roaming\Claude", ours);
        let b = put(r"Claude-Data\claude_x1", ours);
        put(r"Packages\Claude_x2\LocalCache\Roaming\Claude", r#"{"mcpServers":{}}"#);
        put(r"Packages\Other_x1\LocalCache\Roaming\Claude", ours);
        assert_eq!(packaged_configs(&f.0), [a, b]);
        assert!(packaged_configs(&f.0.join("none")).is_empty());
    }

    /// Settings with this server and another, held open by a program that lets others only read.
    fn held_config(f: &Folder) -> (PathBuf, std::fs::File) {
        use std::os::windows::fs::OpenOptionsExt;
        let cfg = f.0.join("claude_desktop_config.json");
        std::fs::write(&cfg, r#"{"mcpServers":{"agent-workspace":{"command":"aw.exe"},"b":{"command":"b.exe","env":{"TOKEN":"secret"}}}}"#).unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&cfg).unwrap();
        (cfg, held)
    }

    #[test]
    fn setup_ends_nothing_when_it_cannot_finish() {
        let f = Folder::new("cannotfinish");
        let (me, target, recipes) = (f.0.join("new.exe"), f.0.join(r"AgentWorkspace\aw.exe"), f.0.join("recipes"));
        std::fs::write(&me, "new").unwrap();
        let go = |cfg: &Path| {
            let mut ended = false;
            let r = set_up(&me, &target, cfg, &recipes, &[], || {
                ended = true;
                Ok(())
            });
            (r.map_err(|e| format!("{e:#}")), ended, target.exists())
        };
        let cfg = f.0.join("claude_desktop_config.json");
        for (settings, why) in [("{", "not valid JSON"), (r#"{"mcpServers":{"agent-workspace":{"command":"aw.exe","args":["mcp","--verbose"]}}}"#, "would not start")] {
            std::fs::write(&cfg, settings).unwrap();
            let (r, ended, copied) = go(&cfg);
            assert!(r.as_ref().is_err_and(|e| e.contains(why)) && !ended && !copied, "{settings}: {r:?}, ended the old copies: {ended}");
        }
        let (cfg, held) = held_config(&f);
        let (r, ended, copied) = go(&cfg);
        assert!(r.as_ref().is_err_and(|e| e.contains("quit Claude")) && !ended && !copied, "held open: {r:?}, ended the old copies: {ended}");
        drop(held);
        let read_only = |on| {
            let mut p = std::fs::metadata(&cfg).unwrap().permissions();
            p.set_readonly(on);
            std::fs::set_permissions(&cfg, p).unwrap();
        };
        read_only(true);
        let ((r, ended, copied), removed) = (go(&cfg), remove_from_config(&cfg).map_err(|e| e.to_string()));
        read_only(false);
        assert!(r.as_ref().is_err_and(|e| e.contains("marked read-only")) && !ended && !copied, "read-only: {r:?}, ended the old copies: {ended}");
        assert!(removed.as_ref().is_err_and(|e| e.contains("marked read-only")), "{removed:?}");
        assert_eq!(go(&cfg), (Ok(None), true, true));
        assert_eq!(go(&f.0.join(r"new\claude_desktop_config.json")), (Ok(None), true, true), "a first setup");
    }

    #[test]
    fn settings_that_are_held_open_are_named_and_no_copy_is_left() {
        let f = Folder::new("heldconfig");
        let (cfg, held) = held_config(&f);
        let e = format!("{:#}", remove_from_config(&cfg).unwrap_err());
        assert!(e.contains("claude_desktop_config.json") && e.contains("quit Claude"), "{e}");
        let files = || std::fs::read_dir(&f.0).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>();
        assert_eq!(files(), ["claude_desktop_config.json"]);
        drop(held);
        assert!(remove_from_config(&cfg).unwrap());
        assert_eq!(files().len(), 2, "the settings and a copy of them as they were");
    }

    #[test]
    fn settings_that_are_a_link_stay_one() {
        let f = Folder::new("linkedconfig");
        let (file, cfg) = (f.0.join("mine.json"), f.0.join("claude_desktop_config.json"));
        std::fs::write(&file, r#"{"mcpServers":{"agent-workspace":{"command":"aw.exe"},"b":{"command":"b.exe"}}}"#).unwrap();
        let link = std::os::windows::fs::symlink_file(&file, &cfg).and_then(|()| std::fs::read(&cfg));
        if let Err(e) = link {
            println!("skipped: no links here, as under Wine or without the right to make them ({e})");
            return;
        }
        assert!(remove_from_config(&cfg).unwrap());
        assert!(cfg.is_symlink(), "the link was replaced by a file");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), std::fs::read_to_string(&cfg).unwrap());
        assert!(!std::fs::read_to_string(&file).unwrap().contains("aw.exe"));
        std::fs::remove_file(&file).unwrap();
        let e = save_config(&cfg, &json!({})).unwrap_err().to_string();
        assert!(cfg.is_symlink() && e.contains("is a link"), "{e}");
    }

    #[test]
    fn uninstall_takes_out_its_own_entry_only() {
        let f = Folder::new("uninstall");
        let cfg = f.0.join("claude_desktop_config.json");
        let files = || std::fs::read_dir(&f.0).unwrap().count();
        assert!(!remove_from_config(&cfg).unwrap(), "no config, nothing to remove");
        assert_eq!(files(), 0);

        let old = r#"{"theme":"dark","mcpServers":{"a":{"command":"a.exe"},"agent-workspace":{"command":"aw.exe"},"b":{"command":"b.exe"},"c":{"command":"c.exe"}},"last":1}"#;
        std::fs::write(&cfg, old).unwrap();
        assert!(remove_from_config(&cfg).unwrap());
        let now: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        // As text, so that the order counts too.
        assert_eq!(now.to_string(), r#"{"theme":"dark","mcpServers":{"a":{"command":"a.exe"},"b":{"command":"b.exe"},"c":{"command":"c.exe"}},"last":1}"#);
        let backup = std::fs::read_dir(&f.0).unwrap().flatten().map(|e| e.path()).find(|p| *p != cfg).unwrap();
        assert_eq!(std::fs::read_to_string(backup).unwrap(), old);

        // Nothing more to remove: no write and no further copy.
        assert!(!remove_from_config(&cfg).unwrap());
        assert_eq!(files(), 2);
        let unreadable = [0xff, 0xfe, b'{', 0, b'}', 0];
        std::fs::write(&cfg, unreadable).unwrap();
        assert!(remove_from_config(&cfg).is_err());
        assert_eq!((std::fs::read(&cfg).unwrap(), files()), (unreadable.to_vec(), 2));
    }
}

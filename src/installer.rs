//! Double-click setup: when the exe is started with no arguments (from Explorer or an email
//! download), it installs itself for the current user and wires itself into Claude Desktop.
//! Claude Desktop starts the installed copy with "mcp", so the two never mix.

use crate::win;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// What a build's setup says and sets up (AW_SETUP_PROFILE at build time; see build.rs).
struct Profile {
    apps: Vec<String>,
    recipes: String,
    rtl: bool,
    title: String,
    ask: String,
    done: String,
    done_reopen: String,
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
        ask: s("ask", "Install the agent workspace for Claude on this PC?\n\nClaude will be able to work in apps in a hidden window of its own, without moving your mouse.\nClaude will close and reopen by itself."),
        done: s("done", "Installed. Claude has reopened and is ready."),
        done_reopen: s("done_reopen", "Installed.\nIf Claude is open, quit it (also from the icon by the clock) and open it again."),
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
    let mut out = vec![];
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let n = String::from_utf16_lossy(&e.szExeFile[..end]);
            if n.eq_ignore_ascii_case(name) {
                out.push(Proc { pid: e.th32ProcessID, exe: win::process_image(e.th32ProcessID) });
            }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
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

/// Replace Claude's settings in one step, with a copy of the file as it was next to it.
fn save_config(cfg_path: &Path, cfg: &Value) -> Result<()> {
    if cfg_path.exists() {
        let stamp = crate::ws::now();
        std::fs::copy(cfg_path, cfg_path.with_extension(format!("json.bak-{stamp}")))?;
    }
    let tmp = cfg_path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    std::fs::rename(tmp, cfg_path)?;
    Ok(())
}

fn write_config(cfg_path: &Path, exe: &Path, perm: &Path, recipes: &Path) -> Result<()> {
    std::fs::create_dir_all(cfg_path.parent().unwrap())?;
    let mut cfg = read_config(cfg_path)?.unwrap_or_else(|| json!({}));
    let servers = cfg.as_object_mut().unwrap().entry("mcpServers").or_insert_with(|| Value::Object(Map::new()));
    let servers = servers.as_object_mut().ok_or_else(|| anyhow!("mcpServers is not an object"))?;
    servers.insert(
        "agent-workspace".into(),
        json!({
            "command": exe,
            "args": ["mcp", "--permissions", perm],
            "env": {"AGENT_WORKSPACE_RECIPES": recipes}
        }),
    );
    save_config(cfg_path, &cfg)
}

/// Quit Claude Desktop and start it again so it loads the new server. Returns false if it could
/// not be restarted (then the user is asked to open it).
fn restart_claude() -> bool {
    let all = processes("claude.exe");
    // Claude Code ships its own claude.exe under ...\claude-code\...; leave it alone.
    let desktop: Vec<&Proc> = all.iter().filter(|p| !p.exe.to_ascii_lowercase().contains(r"\claude-code\")).collect();
    if desktop.is_empty() {
        return false;
    }
    let mut main = desktop.iter().map(|p| p.exe.clone()).filter(|e| !e.is_empty()).collect::<Vec<_>>();
    main.sort_by_key(|e| e.len());
    let exe = main.first().cloned();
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
        Ok(restarted) => {
            msg(if restarted { &p.done } else { &p.done_reopen }, MB_OK | MB_ICONINFORMATION);
            Ok(())
        }
        Err(e) => {
            msg(&format!("{}\n\n{e:#}", p.failed), MB_OK | MB_ICONERROR);
            Err(e)
        }
    }
}

pub fn install() -> Result<bool> {
    let dir = env_path("LOCALAPPDATA")?.join("AgentWorkspace");
    std::fs::create_dir_all(&dir)?;
    let target = dir.join("agent-workspace-windows.exe");
    let me = std::env::current_exe()?;
    // Old copies started by Claude hold the file open; end them before replacing it.
    for p in processes("agent-workspace-windows.exe") {
        if p.pid != std::process::id() && Path::new(&p.exe) == target.as_path() {
            win::kill_pid(p.pid);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    if me != target {
        std::fs::copy(&me, &target).with_context(|| format!("could not copy to {}", target.display()))?;
    }
    let p = profile();
    let perm = dir.join("permissions.json");
    std::fs::write(&perm, serde_json::to_vec_pretty(&json!({"apps": p.apps}))?)?;
    let mut recipes = env_path("USERPROFILE")?;
    for part in p.recipes.split(['\\', '/']).filter(|x| !x.is_empty()) {
        recipes.push(part);
    }
    std::fs::create_dir_all(&recipes)?;
    let guides = crate::guides::install_bundled()?;
    let cfg = env_path("APPDATA")?.join("Claude").join("claude_desktop_config.json");
    write_config(&cfg, &target, &perm, &recipes)?;
    let log = format!("installed {} at {}; config {}; skill files {} in {}\n", env!("CARGO_PKG_VERSION"), target.display(), cfg.display(), guides, crate::guides::skills_dir().display());
    let _ = std::fs::write(dir.join("install.log"), log);
    Ok(restart_claude())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Folder;

    fn install_over(old: &[u8]) -> (Result<()>, Vec<u8>) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let f = Folder::new(&format!("config{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
        let cfg = f.0.join("claude_desktop_config.json");
        std::fs::write(&cfg, old).unwrap();
        let r = write_config(&cfg, Path::new(r"C:\new\aw.exe"), Path::new(r"C:\new\permissions.json"), Path::new(r"C:\new\recipes"));
        (r, std::fs::read(&cfg).unwrap())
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
}

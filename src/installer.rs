//! Double-click setup: when the exe is started with no arguments (from Explorer or an email
//! download), it installs itself for the current user and wires itself into Claude Desktop.
//! Claude Desktop starts the installed copy with "mcp", so the two never mix.

use crate::win;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const APPS: &[&str] = &["revit.exe"];

fn msg(text: &str, flags: u32) -> i32 {
    let t = win::wide(text);
    let c = win::wide("Claude");
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags | MB_RTLREADING | MB_RIGHT | MB_SETFOREGROUND | MB_TOPMOST) }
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

fn write_config(cfg_path: &Path, exe: &Path, perm: &Path, recipes: &Path) -> Result<()> {
    std::fs::create_dir_all(cfg_path.parent().unwrap())?;
    let mut cfg: Value = match std::fs::read_to_string(cfg_path) {
        Ok(s) => {
            let stamp = crate::ws::now();
            std::fs::copy(cfg_path, cfg_path.with_extension(format!("json.bak-{stamp}")))?;
            serde_json::from_str(s.trim_start_matches('\u{feff}')).with_context(|| format!("{} is not valid JSON", cfg_path.display()))?
        }
        Err(_) => json!({}),
    };
    let obj = cfg.as_object_mut().ok_or_else(|| anyhow!("Claude settings are not a JSON object"))?;
    let servers = obj.entry("mcpServers").or_insert_with(|| Value::Object(Map::new()));
    let servers = servers.as_object_mut().ok_or_else(|| anyhow!("mcpServers is not an object"))?;
    servers.insert(
        "agent-workspace".into(),
        json!({
            "command": exe,
            "args": ["mcp", "--permissions", perm],
            "env": {"AGENT_WORKSPACE_RECIPES": recipes}
        }),
    );
    let tmp = cfg_path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&cfg)?)?;
    std::fs::rename(tmp, cfg_path)?;
    Ok(())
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
    let ask = "להתקין את סביבת העבודה של Claude במחשב?\n\nClaude יוכל לעבוד ב-Revit בחלון נסתר משלו, בלי להזיז לך את העכבר.\nClaude ייסגר וייפתח מחדש לבד.";
    if msg(ask, MB_OKCANCEL | MB_ICONQUESTION) != IDOK {
        return Ok(());
    }
    match install() {
        Ok(restarted) => {
            let done = if restarted {
                "ההתקנה הסתיימה. Claude נפתח מחדש ומוכן."
            } else {
                "ההתקנה הסתיימה.\nאם Claude פתוח: סגרי אותו (גם מהסמל ליד השעון) ופתחי מחדש."
            };
            msg(done, MB_OK | MB_ICONINFORMATION);
            Ok(())
        }
        Err(e) => {
            msg(&format!("ההתקנה לא הצליחה. שלחי צילום מסך של ההודעה הזו לאבי.\n\n{e:#}"), MB_OK | MB_ICONERROR);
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
    let perm = dir.join("permissions.json");
    std::fs::write(&perm, serde_json::to_vec_pretty(&json!({"apps": APPS}))?)?;
    let recipes = env_path("USERPROFILE")?.join("Documents").join("Claude-Notes").join("recipes");
    std::fs::create_dir_all(&recipes)?;
    let guides = crate::guides::install_bundled()?;
    let cfg = env_path("APPDATA")?.join("Claude").join("claude_desktop_config.json");
    write_config(&cfg, &target, &perm, &recipes)?;
    let log = format!("installed {} at {}; config {}; skill files {} in {}\n", env!("CARGO_PKG_VERSION"), target.display(), cfg.display(), guides, crate::guides::skills_dir().display());
    let _ = std::fs::write(dir.join("install.log"), log);
    Ok(restart_claude())
}

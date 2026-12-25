//! Per-workspace daemon. It runs inside the hidden desktop (and inside the workspace's job), so
//! input and UI Automation happen from a process that belongs to that desktop, the way the
//! Linux version runs a daemon inside its display. The MCP server talks to it over a named pipe:
//! one JSON request per line, one JSON answer per line.

use crate::actions::{self, Ctx};
use crate::{win, ws, Permissions};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::*;

pub fn pipe_name(id: &str) -> String {
    format!(r"\\.\pipe\agentws-{id}")
}

/// Steps the daemon runs; everything else stays in the server.
pub fn routed(action: &str) -> bool {
    matches!(
        action,
        "click" | "double_click" | "right_click" | "move" | "drag" | "scroll" | "key" | "keys" | "command" | "type" | "type_text" | "set_text" | "paste" | "paste_text" | "focus_window" | "active_window" | "run_in_terminal" | "terminal_run" | "terminal_read" | "terminal_input" | "raise_window" | "minimize_window" | "show_window" | "ui_invoke" | "ui_set_value" | "ui_read" | "ui_focus" | "ui_find" | "ui_wait"
    )
}

pub fn serve(id: &str) -> Result<()> {
    let m = ws::load(id)?;
    // One daemon per workspace: a second one (started while the first was between pipe
    // clients) would split terminals and state between two processes.
    let mutex_name = win::wide(&format!("Local\\agentws-daemon-{id}"));
    let _single = unsafe { windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    // Hold the workspace job open: a job with no open handle can no longer be found by name,
    // so a restarted MCP server could not end the workspace's processes.
    let _job = win::open_job(&m.job);
    let name = win::wide(&pipe_name(id));
    let perms = Permissions::default();
    let mut ctx = Ctx::default();
    loop {
        if ws::load(id).map(|m| m.stopped).unwrap_or(true) {
            return Ok(());
        }
        let h = unsafe {
            CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, PIPE_UNLIMITED_INSTANCES, 1 << 20, 1 << 16, 0, std::ptr::null())
        };
        if h == INVALID_HANDLE_VALUE {
            bail!("CreateNamedPipeW failed: {}", unsafe { GetLastError() });
        }
        let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
        if !ok {
            unsafe { CloseHandle(h) };
            continue;
        }
        let f = unsafe { std::fs::File::from_raw_handle(h as _) };
        let mut reader = BufReader::new(f.try_clone()?);
        let mut writer = f;
        let mut line = String::new();
        while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let mut reply = match serde_json::from_str::<Value>(line.trim()) {
                Ok(req) if req.get("ping").is_some() => json!({"ok": true, "pid": std::process::id(), "desktop": win::input_desktop_name()}),
                // The server checked the program against its allowlist and built the line.
                Ok(req) if req.get("launch").is_some() => match serde_json::from_value(req["launch"].clone()).map_err(anyhow::Error::from).and_then(|s| ws::start_program(&m, &s)) {
                    Ok(pid) => json!({"ok": true, "pid": pid}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                // A panic in one step must not end the daemon (it owns the workspace's terminals).
                Ok(req) => {
                    if let Some(w) = req.get("last_window") {
                        ctx.last_window = w.as_i64();
                    }
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| actions::run(id, &req["step"], &mut ctx, &perms))) {
                        Ok(Ok(v)) => json!({"ok": true, "detail": v}),
                        Ok(Err(e)) => json!({"ok": false, "error": e.to_string()}),
                        Err(_) => json!({"ok": false, "error": "the step failed inside the workspace daemon (panic); the daemon keeps running"}),
                    }
                }
                Err(e) => json!({"ok": false, "error": format!("bad request: {e}")}),
            };
            reply["last_window"] = json!(ctx.last_window);
            if writeln!(writer, "{reply}").is_err() {
                break;
            }
            let _ = writer.flush();
            line.clear();
        }
        // dropping the File closes the pipe instance; loop for the next client
    }
}

fn connect(id: &str, wait: Duration) -> Result<std::fs::File> {
    let t0 = Instant::now();
    loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(pipe_name(id)) {
            Ok(f) => return Ok(f),
            Err(e) => {
                if t0.elapsed() > wait {
                    return Err(anyhow!("workspace daemon not reachable: {e}"));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

/// Send one request to the daemon and read its answer.
pub fn call(id: &str, req: &Value, wait: Duration) -> Result<Value> {
    let f = connect(id, wait)?;
    let mut w = f.try_clone()?;
    writeln!(w, "{req}")?;
    w.flush()?;
    let mut r = BufReader::new(f);
    let mut line = String::new();
    r.read_line(&mut line)?;
    Ok(serde_json::from_str(line.trim())?)
}

/// Make sure the workspace has a running daemon; start one inside the workspace if not.
pub fn ensure(m: &ws::Manifest) -> Result<()> {
    // The daemon has no pipe instance listening for a moment between clients: wait a little
    // before deciding it is not there.
    if call(&m.id, &json!({"ping": 1}), Duration::from_millis(400)).is_ok() {
        return Ok(());
    }
    let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone"))?;
    let exe = std::env::current_exe()?;
    let line = format!("\"{}\" start daemon {}", exe.display(), m.id);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    win::launch_flags(&m.desktop, &line, None, &job, CREATE_NO_WINDOW, false)?;
    let up = call(&m.id, &json!({"ping": 1}), Duration::from_secs(5)).map_err(|e| anyhow!("the daemon did not answer: {e}"))?;
    ws::event(&m.id, "daemon_start", json!({"pid": up["pid"]}));
    Ok(())
}

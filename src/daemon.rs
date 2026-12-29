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

/// The routed steps that only look. They stay allowed while the user has paused the agent or set it
/// to read_only.
fn only_looks(step: &Value) -> bool {
    let action = step["action"].as_str().unwrap_or("").to_ascii_lowercase();
    matches!(action.as_str(), "terminal_read" | "active_window" | "ui_read" | "ui_find" | "ui_wait")
}

/// Whether the workspace is stopped or gone. A manifest that cannot be read just now, as another
/// process may be writing it, is read again: a daemon that ends takes the terminals with it.
fn over(id: &str, job: Option<&win::Job>) -> bool {
    for _ in 0..10 {
        if let Ok(m) = ws::load(id) {
            // Programs that a stop from another Windows session could not reach. Once this handle
            // of the job is closed nobody can find them by its name.
            if let Some(j) = job.filter(|_| m.stopped) {
                win::terminate_job(j);
            }
            return m.stopped;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let gone = ws::dir(id).join("manifest.json").try_exists().is_ok_and(|there| !there);
    if let Some(j) = job.filter(|_| gone) {
        win::terminate_job(j);
    }
    gone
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
    let job = win::open_job(&m.job);
    let name = win::wide(&pipe_name(id));
    let perms = Permissions::default();
    let mut ctx = Ctx::default();
    loop {
        if over(id, job.as_ref()) {
            return Ok(());
        }
        let h = unsafe {
            CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, PIPE_UNLIMITED_INSTANCES, 1 << 20, 1 << 16, 0, std::ptr::null())
        };
        if h == INVALID_HANDLE_VALUE {
            bail!("CreateNamedPipeW failed: {}", unsafe { GetLastError() });
        }
        // Looked at again now that there is a pipe: a stop before it found nothing to wake.
        if over(id, job.as_ref()) {
            unsafe { CloseHandle(h) };
            return Ok(());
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
                // A panic in one step must not end the daemon (it owns the workspace's terminals).
                Ok(req) => {
                    // The daemon before this one may have been ended in the middle of a search.
                    let running = crate::recipes::halted(id).is_none();
                    let left = running.then(|| win::open_desktop(&m.desktop).ok()).flatten().and_then(|d| win::close_left_menus(&d));
                    ctx.forget_after_launch(id);
                    if let Some(w) = req.get("last_window") {
                        ctx.last_window = w.as_i64();
                    }
                    // A look apart from the job neither uses nor changes what its steps used last.
                    let mut apart = Ctx::default();
                    let ctx = if req["apart"] == true { &mut apart } else { &mut ctx };
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &left {
                        Some(title) if !only_looks(&req["step"]) => Err(anyhow!("{title:?} is busy, nothing was pressed; use wait_ready and try again")),
                        _ => actions::run(id, &req["step"], ctx, &perms),
                    })) {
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

/// Let the daemon of a workspace that was stopped or removed see it. A stop ends the job of the
/// workspace, but a job is found by name only from the same Windows session: a stop from another
/// one, such as over SSH, leaves the daemon waiting for a client. Any client makes it look again.
/// Without a daemon, or with one at work, which looks by itself afterwards, this does nothing.
pub fn wake(id: &str) {
    let _ = std::fs::OpenOptions::new().read(true).write(true).open(pipe_name(id));
}

/// The workspaces out of these that a daemon serves, seen from any Windows session: pipes have no
/// session. Between two clients there is no pipe for a moment, so one look is not enough for a no.
pub fn served(ids: &[String]) -> Vec<String> {
    let (mut yes, mut open) = (vec![], ids.to_vec());
    let t0 = Instant::now();
    loop {
        let (found, rest) = open.into_iter().partition(|id| unsafe { WaitNamedPipeW(win::wide(&pipe_name(id)).as_ptr(), 1) != 0 || GetLastError() != ERROR_FILE_NOT_FOUND });
        yes.extend::<Vec<String>>(found);
        open = rest;
        if open.is_empty() || t0.elapsed() > Duration::from_millis(400) {
            return yes;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long a step waits for its turn while the daemon runs the step of another client (a second
/// server on the same workspace). Longer than a step that waits for a window, and well below what
/// a client waits for a tool.
const TURN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

/// The daemon runs, and is at work: for another client, or on a step that this one gave up on.
#[derive(Debug)]
struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the workspace is still busy with a step of another client (a second agent or server), or with an earlier step of yours that has not ended, so nothing was sent; try again when that step is done. If every step fails like this, workspace_stop ends it")
    }
}

impl std::error::Error for Busy {}

/// Nothing has been sent before this returns, so to try again does no step twice.
fn connect(id: &str, wait: Duration, turn: Duration) -> Result<std::fs::File> {
    let t0 = Instant::now();
    // Between two clients there is no pipe for a moment, also after a long wait for the turn.
    let mut seen = t0;
    loop {
        let e = match std::fs::OpenOptions::new().read(true).write(true).open(pipe_name(id)) {
            Ok(f) => return Ok(f),
            Err(e) => e,
        };
        if e.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            if seen.elapsed() > wait {
                bail!("workspace daemon not reachable: {e}");
            }
            std::thread::sleep(Duration::from_millis(40));
        } else if t0.elapsed() > turn.max(wait) {
            return Err(Busy.into());
        } else {
            // Ends as soon as the daemon is free. Not longer, so that a stop is seen.
            unsafe { WaitNamedPipeW(win::wide(&pipe_name(id)).as_ptr(), 40) };
            seen = Instant::now();
        }
    }
}

/// How long an answer may take. A ping is answered at once. The longest step known is a walk
/// through all controls of a large program, more than a minute; one that takes much longer, and
/// was not told to wait, will not end by itself.
fn patience(req: &Value) -> Duration {
    let Some(step) = req.get("step") else { return Duration::from_secs(10) };
    let told = |k: &str| step.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(0);
    let keys = step["keys"].as_array().map_or(0, |k| k.len() as u64);
    Duration::from_secs(180) + Duration::from_millis(told("timeout_ms").saturating_add(told("wait_ms")).saturating_add(told("delay_ms").saturating_mul(keys)))
}

/// Send one request to the daemon and read its answer.
pub fn call(id: &str, req: &Value, wait: Duration) -> Result<Value> {
    call_within(id, req, wait, patience(req))
}

fn call_within(id: &str, req: &Value, wait: Duration, patience: Duration) -> Result<Value> {
    let step = req.get("step");
    let f = connect(id, wait, if step.is_some() { TURN } else { wait })?;
    // The user may have paused or stopped the workspace while the step waited for its turn.
    if step.is_some_and(|s| !only_looks(s)) {
        if let Some(why) = crate::recipes::halted(id) {
            bail!("nothing was done: {why}");
        }
    }
    let mut w = f.try_clone()?;
    writeln!(w, "{req}")?;
    w.flush()?;
    // A pipe has no read timeout. A thread that is left behind ends with the daemon's answer, or
    // with the daemon.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = tx.send(BufReader::new(f).read_line(&mut line).map(|_| line));
    });
    let line = rx.recv_timeout(patience).map_err(|_| anyhow!("the workspace daemon did not answer within {} s; the step may still be running. If every step fails like this, workspace_stop ends it", patience.as_secs()))??;
    Ok(serde_json::from_str(line.trim())?)
}

/// Make sure the workspace has a running daemon; start one inside the workspace if not.
pub fn ensure(m: &ws::Manifest) -> Result<()> {
    // The daemon has no pipe instance listening for a moment between clients: wait a little
    // before deciding it is not there.
    match call(&m.id, &json!({"ping": 1}), Duration::from_millis(400)) {
        Ok(_) => return Ok(()),
        // It is there: a second one would end at once.
        Err(e) if e.is::<Busy>() => return Ok(()),
        Err(_) => {}
    }
    let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone"))?;
    let pid = win::start_apart("daemon", &m.id, Some((&m.desktop, &job)), &[])?;
    call(&m.id, &json!({"ping": 1}), Duration::from_secs(5)).map_err(|e| anyhow!("daemon (pid {pid}) did not answer: {e}"))?;
    ws::event(&m.id, "daemon_start", json!({"pid": pid}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::within;

    #[test]
    fn a_daemon_that_never_answers_is_given_up() {
        let id = format!("silent{}", std::process::id());
        let name = win::wide(&pipe_name(&id));
        let pipe = unsafe { CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1, 1 << 16, 1 << 16, 0, std::ptr::null()) };
        assert_ne!(pipe, INVALID_HANDLE_VALUE);
        let req = json!({"ping": 1});
        let r = within(Duration::from_secs(5), move || call_within(&id, &req, Duration::from_secs(1), Duration::from_millis(300)));
        unsafe { CloseHandle(pipe) };
        assert!(r.as_ref().is_some_and(|r| r.as_ref().is_err_and(|e| e.to_string().contains("did not answer"))), "{r:?}");
    }

    /// The daemon runs outside the job here, as one that the stop cannot reach.
    #[test]
    fn a_daemon_that_the_job_does_not_end_goes_with_its_workspace() {
        let ends = |name: &str, end: fn(&str)| {
            let ws = crate::testkit::Workspace::on_paper(name, false, vec![]);
            let id = ws.id.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(serve(&id).is_ok()));
            assert_eq!(call(&ws.id, &json!({"ping": 1}), Duration::from_secs(5)).unwrap()["ok"], true);
            // It waits for the next client by now.
            std::thread::sleep(Duration::from_millis(300));
            assert!(rx.try_recv().is_err(), "ended before the stop");
            end(&ws.id);
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "{name}: the daemon stayed");
        };
        ends("stopapart", |id| drop(ws::stop(id, false).unwrap()));
        ends("cleanapart", |id| {
            let mut m = ws::load(id).unwrap();
            m.stopped = true;
            ws::save(&m).unwrap();
            ws::cleanup_stale(Some(id), false).unwrap();
        });
    }

    /// A stop from another Windows session finds no job by its name, so only the daemon can end what
    /// a launcher left running.
    #[test]
    fn a_daemon_that_ends_takes_the_programs_of_the_job_with_it() {
        for (name, removed) in [("leftstopped", false), ("leftremoved", true)] {
            let ws = crate::testkit::Workspace::start(name);
            let m = ws::load(&ws.id).unwrap();
            let job = win::open_job(&m.job).unwrap();
            let log = std::env::temp_dir().join(format!("leftover-{}-{removed}.log", std::process::id()));
            let line = "cmd.exe /c ping -n 60 127.0.0.1";
            let _program = win::launch_logged(&m.desktop, line, None, &job, &[], &log, &log).unwrap();
            let id = ws.id.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(serve(&id).is_ok()));
            assert_eq!(call(&ws.id, &json!({"ping": 1}), Duration::from_secs(5)).unwrap()["ok"], true);
            assert!(!win::job_pids(&job).is_empty());
            std::thread::sleep(Duration::from_millis(300));
            if removed {
                std::fs::remove_dir_all(ws::dir(&ws.id)).unwrap();
            } else {
                let mut m = m;
                m.stopped = true;
                ws::save(&m).unwrap();
            }
            wake(&ws.id);
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
            let t0 = Instant::now();
            while !win::job_pids(&job).is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(5), "removed {removed}, still running: {:?}", win::job_pids(&job));
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = std::fs::remove_file(log);
        }
    }

    /// Its desktop and job cannot be seen from another Windows session.
    #[test]
    fn a_cleanup_leaves_a_workspace_with_a_daemon_alone() {
        let ws = crate::testkit::Workspace::on_paper("elsewhere", false, vec![]);
        let id = ws.id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(serve(&id).is_ok()));
        assert_eq!(call(&ws.id, &json!({"ping": 1}), Duration::from_secs(5)).unwrap()["ok"], true);
        std::thread::sleep(Duration::from_millis(300));
        let r = ws::cleanup_stale(Some(&ws.id), false).unwrap();
        assert_eq!(r["skipped"][0]["reason"], "live", "{r}");
        assert!(ws::load(&ws.id).is_ok());
        ws::stop(&ws.id, false).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn a_step_waits_for_its_turn_and_is_sent_once() {
        let ws = crate::testkit::Workspace::on_paper("turn", false, vec![]);
        let name = win::wide(&pipe_name(&ws.id));
        let listen = move || {
            let pipe = unsafe { CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1, 1 << 16, 1 << 16, 0, std::ptr::null()) };
            assert_ne!(pipe, INVALID_HANDLE_VALUE);
            pipe
        };
        let pipe = listen();
        let other = std::fs::OpenOptions::new().read(true).write(true).open(pipe_name(&ws.id)).unwrap();
        // A daemon at work for another client is there: no second one is started.
        assert!(ensure(&ws::load(&ws.id).unwrap()).is_ok());

        let send = |id: String| std::thread::spawn(move || call_within(&id, &json!({"step": {"action": "key", "key": "a"}}), Duration::from_millis(500), Duration::from_secs(5)));
        let late = send(ws.id.clone()).join().unwrap().unwrap_err().to_string();
        assert!(["another client", "an earlier step of yours", "nothing was sent", "workspace_stop"].iter().all(|w| late.contains(w)), "{late}");

        let step = send(ws.id.clone());
        std::thread::sleep(Duration::from_millis(900));
        // The daemon closes the pipe of one client before it makes the next.
        drop(other);
        unsafe { CloseHandle(pipe) };
        let seen = within(Duration::from_secs(5), move || {
            std::thread::sleep(Duration::from_millis(100));
            let pipe = listen();
            assert!(unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED);
            let mut f = unsafe { std::fs::File::from_raw_handle(pipe as _) };
            let mut reader = BufReader::new(f.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            writeln!(f, "{{\"ok\": true}}").unwrap();
            // The client is done and goes: nothing more came.
            let mut more = String::new();
            let _ = reader.read_line(&mut more);
            (line.contains("\"key\""), more)
        });
        assert_eq!(seen, Some((true, String::new())));
        assert_eq!(step.join().unwrap().unwrap()["ok"], true);
    }

    #[test]
    fn the_menu_of_a_search_whose_daemon_was_ended_takes_nothing() {
        use crate::testkit::{alone, on_wine, Window, Workspace, KEEPS_MENU, MENUS, WPF};
        use std::sync::atomic::Ordering;
        if on_wine() || !alone("daemon::tests::the_menu_of_a_search_whose_daemon_was_ended_takes_nothing") {
            return;
        }
        let ws = Workspace::start("ended");
        let (window, own) = (Window::open(&ws.desktop(), WPF, true), Window::open(&ws.desktop(), "Menus", true));
        let (id, raw, own) = (ws.id.clone(), window.hwnd, own.hwnd);
        win::on_desktop(&ws.desktop(), move || {
            let h = raw as windows_sys::Win32::Foundation::HWND;
            let step = |s: Value| call(&id, &json!({"step": s}), Duration::from_secs(5)).unwrap();
            // A menu that a step opened is not touched.
            step_menu(own);
            KEEPS_MENU.store(true, Ordering::SeqCst);
            win::SystemMenu::open(h).unwrap().leave_open();
            assert!(win::in_menu(h));
            let daemon = std::thread::spawn({
                let (id, desktop) = (id.clone(), ws::load(&id).unwrap().desktop);
                move || win::on_desktop(&desktop, move || serve(&id))
            });
            // While it stays open, a key would go to it.
            let r = step(json!({"action": "key", "key": "m", "window_id": raw}));
            assert!(r["error"].as_str().is_some_and(|e| e.contains("is busy, nothing was pressed")), "{r}");
            assert_eq!(step(json!({"action": "active_window"}))["ok"], true);
            assert!(win::in_menu(h));
            KEEPS_MENU.store(false, Ordering::SeqCst);
            // Move is only in that menu.
            let r = step(json!({"action": "ui_invoke", "name": "Move", "window_id": raw}));
            assert!(r["error"].as_str().is_some_and(|e| e.contains("no element matches")), "{r}");
            assert!(!win::in_menu(h) && win::is_window(h));
            assert_eq!(MENUS.load(Ordering::SeqCst), 2);
            assert!(win::in_menu(own as _), "the menu of a step was closed");

            let mut m = ws::load(&id).unwrap();
            m.stopped = true;
            ws::save(&m).unwrap();
            let _ = call(&id, &json!({"ping": 1}), Duration::from_secs(1));
            daemon.join().unwrap().unwrap().unwrap();
        })
        .unwrap();
    }

    /// Open the system menu of a window as a step does, with Alt and the space bar.
    fn step_menu(raw: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_KEYMENU, WM_SYSCOMMAND};
        unsafe { PostMessageW(raw as _, WM_SYSCOMMAND, SC_KEYMENU as _, ' ' as _) };
        let t0 = Instant::now();
        while !win::in_menu(raw as _) {
            assert!(t0.elapsed() < Duration::from_secs(5), "no menu");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_step_that_was_told_to_wait_gets_that_time_too() {
        let s = |step: Value| patience(&json!({"step": step})).as_secs();
        assert_eq!(s(json!({"action": "click"})), 180);
        assert_eq!(s(json!({"action": "ui_wait", "timeout_ms": 600_000})), 780);
        assert_eq!(s(json!({"action": "ui_wait", "timeout_ms": "60000"})), 240);
        assert_eq!(s(json!({"action": "terminal_input", "keys": ["Up", "Up", "Enter"], "delay_ms": 2000})), 186);
        assert_eq!(patience(&json!({"ping": 1})).as_secs(), 10);
    }
}

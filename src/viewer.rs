//! A small window on the user's own screen that mirrors a workspace, with Pause, Resume and
//! Stop. It is the user's handle on what the agent does: P pauses (agent actions are refused),
//! R resumes, S stops the workspace after a confirmation.

use crate::{server, win, ws};
use anyhow::{bail, Result};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

struct Frame {
    w: i32,
    h: i32,
    bgra: Vec<u8>,
    status: String,
}

static FRAME: Mutex<Option<Frame>> = Mutex::new(None);
static ID: Mutex<String> = Mutex::new(String::new());

pub fn spawn(id: &str) -> Result<u32> {
    let exe = std::env::current_exe()?;
    ws::load(id)?;
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new(exe)
        .arg("viewer")
        .arg(id)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0000_0008) // DETACHED_PROCESS
        .spawn()?;
    let reg = ws::root().join("viewers");
    let _ = std::fs::create_dir_all(&reg);
    let exe = std::env::current_exe()?.display().to_string();
    let _ = std::fs::write(reg.join(format!("{id}-{}.json", child.id())), serde_json::json!({"id": id, "pid": child.id(), "exe": exe, "started": ws::now()}).to_string());
    Ok(child.id())
}

/// Registered viewers (started by this program), with whether each still runs. A pid counts as
/// the viewer only while it still runs the recorded program.
pub fn registry(id: Option<&str>) -> Vec<(std::path::PathBuf, serde_json::Value)> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(ws::root().join("viewers")) {
        for e in rd.flatten() {
            let Ok(s) = std::fs::read_to_string(e.path()) else { continue };
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&s) else { continue };
            if id.map(|i| v["id"] != i).unwrap_or(false) {
                continue;
            }
            let pid = v["pid"].as_u64().unwrap_or(0) as u32;
            let image = win::process_image(pid);
            let live = win::process_alive(pid) && image.eq_ignore_ascii_case(v["exe"].as_str().unwrap_or(""));
            v["running"] = serde_json::json!(live);
            v["stale"] = serde_json::json!(!live);
            out.push((e.path(), v));
        }
    }
    out
}

/// Close registered viewers of a workspace (or all); stale rows are removed.
pub fn close(id: Option<&str>, all: bool, dry_run: bool) -> anyhow::Result<serde_json::Value> {
    if id.is_none() && !all {
        anyhow::bail!("give id, or all=true");
    }
    let mut closed = vec![];
    for (path, v) in registry(if all { None } else { id }) {
        let pid = v["pid"].as_u64().unwrap_or(0) as u32;
        let running = v["running"] == true;
        if !dry_run {
            if running {
                win::kill_pid(pid);
            }
            let _ = std::fs::remove_file(&path);
        }
        closed.push(serde_json::json!({"id": v["id"], "pid": pid, "was_running": running, "action": if running { "close" } else { "remove stale entry" }}));
    }
    let mut out = serde_json::json!({"dry_run": dry_run});
    out[if dry_run { "would_close" } else { "closed" }] = serde_json::json!(closed);
    Ok(out)
}

fn refresh() {
    let id = ID.lock().unwrap().clone();
    let mode = server_mode();
    let frame = match ws::composite(&id, None) {
        Ok((img, _, _)) => {
            let (w, h) = (img.width() as i32, img.height() as i32);
            let mut bgra = img.into_raw();
            for px in bgra.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            Frame { w, h, bgra, status: format!("{id}: {mode}   P pause  R resume  S stop") }
        }
        Err(e) => Frame { w: 1, h: 1, bgra: vec![40, 36, 32, 255], status: format!("{id}: {e}") },
    };
    *FRAME.lock().unwrap() = Some(frame);
}

fn server_mode() -> String {
    std::fs::read_to_string(ws::root().join("control.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["mode"].as_str().map(String::from))
        .unwrap_or_else(|| "active".into())
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            refresh();
            InvalidateRect(h, null(), 0);
            0
        }
        WM_KEYDOWN => {
            let id = ID.lock().unwrap().clone();
            match wp as u16 {
                k if k == b'P' as u16 => {
                    let _ = server::set_control("paused", Some("paused from the viewer".into()));
                }
                k if k == b'R' as u16 => {
                    let _ = server::set_control("active", Some("resumed from the viewer".into()));
                }
                k if k == b'S' as u16 => {
                    let t = win::wide(&format!("Stop workspace {id}? Every app in it will close."));
                    let c = win::wide("Agent workspace");
                    if MessageBoxW(h, t.as_ptr(), c.as_ptr(), MB_OKCANCEL | MB_ICONWARNING) == IDOK {
                        let _ = server::set_control("paused", Some("stopped from the viewer".into()));
                        let _ = ws::stop(&id, false);
                    }
                }
                _ => {}
            }
            refresh();
            InvalidateRect(h, null(), 0);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            let (cw, ch) = (rc.right, rc.bottom - 24);
            if let Some(f) = FRAME.lock().unwrap().as_ref() {
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = f.w;
                bmi.bmiHeader.biHeight = -f.h;
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;
                // keep aspect ratio
                let s = (cw as f64 / f.w as f64).min(ch as f64 / f.h as f64);
                let (dw, dh) = ((f.w as f64 * s) as i32, (f.h as f64 * s) as i32);
                SetStretchBltMode(dc, HALFTONE);
                StretchDIBits(dc, 0, 0, dw, dh, 0, 0, f.w, f.h, f.bgra.as_ptr() as *const _, &bmi, DIB_RGB_COLORS, SRCCOPY);
                let mut bar = RECT { left: 0, top: ch, right: rc.right, bottom: rc.bottom };
                FillRect(dc, &bar, GetStockObject(WHITE_BRUSH) as HBRUSH);
                let t = win::wide(&f.status);
                bar.left = 8;
                DrawTextW(dc, t.as_ptr(), -1, &mut bar, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }
            EndPaint(h, &ps);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

pub fn run(id: &str) -> Result<()> {
    ws::load(id)?;
    *ID.lock().unwrap() = id.to_string();
    unsafe {
        let inst = GetModuleHandleW(null());
        let cls = win::wide("AgentWorkspaceViewer");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(proc_);
        wc.hInstance = inst;
        wc.lpszClassName = cls.as_ptr();
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hbrBackground = GetStockObject(BLACK_BRUSH) as HBRUSH;
        RegisterClassW(&wc);
        let title = win::wide(&format!("Agent workspace: {id}"));
        let px = |v: i32| v * windows_sys::Win32::UI::HiDpi::GetDpiForSystem() as i32 / 96;
        let h = CreateWindowExW(WS_EX_TOPMOST, cls.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, CW_USEDEFAULT, CW_USEDEFAULT, px(640), px(400), null_mut(), null_mut(), inst, null());
        if h.is_null() {
            bail!("could not create the viewer window");
        }
        refresh();
        SetTimer(h, 1, 700, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let _ = VK_ESCAPE;
    Ok(())
}

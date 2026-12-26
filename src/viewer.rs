//! A small window on the user's own screen that mirrors a workspace, with Pause and Stop. It
//! opens with the workspace, in a corner, without taking the keyboard; it remembers where the
//! user put it and goes away with the workspace. Keys: P pause, R resume, S stop.

use crate::{look, server, win, ws};
use anyhow::{bail, Result};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

struct Frame {
    w: i32,
    h: i32,
    bgra: Vec<u8>,
}

static FRAME: Mutex<Option<Frame>> = Mutex::new(None);
static STATUS: Mutex<String> = Mutex::new(String::new());
static ID: Mutex<String> = Mutex::new(String::new());

const NEW_FRAME: u32 = WM_APP + 1;
const BAR: i32 = 40; // height of the button bar, before scaling

/// What the window says, in the user's Windows language where we have it.
struct Words {
    rtl: bool,
    title: &'static str,
    working: &'static str,
    paused: &'static str,
    looking: &'static str,
    pause: &'static str,
    resume: &'static str,
    stop: &'static str,
    confirm: &'static str,
}

const ENGLISH: Words = Words {
    rtl: false,
    title: "Agent at work",
    working: "Working",
    paused: "Paused",
    looking: "Looking only",
    pause: "Pause",
    resume: "Continue",
    stop: "Stop",
    confirm: "Stop the agent's work here? Its programs close, and what it has not saved is lost.",
};

const HEBREW: Words = Words {
    rtl: true,
    title: "העוזר עובד כאן",
    working: "עובד",
    paused: "בהשהיה",
    looking: "רק מסתכל",
    pause: "השהיה",
    resume: "המשך",
    stop: "עצירה",
    confirm: "לעצור את העבודה של העוזר? התוכנות שלו ייסגרו, ומה שלא נשמר יימחק.",
};

fn words() -> &'static Words {
    const LANG_HEBREW: u16 = 0x0d;
    match unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() } & 0x3ff {
        LANG_HEBREW => &HEBREW,
        _ => &ENGLISH,
    }
}

/// Open the viewer of a workspace, or find the one that is already open.
pub fn spawn(id: &str) -> Result<u32> {
    ws::load(id)?;
    for (row, v) in registry(Some(id)) {
        if v["running"] == true {
            return Ok(v["pid"].as_u64().unwrap_or(0) as u32);
        }
        let _ = std::fs::remove_file(row);
    }
    let exe = std::env::current_exe()?.display().to_string();
    let pid = win::start_apart("viewer", id, None, &[])?;
    let _ = std::fs::create_dir_all(ws::root().join("viewers"));
    let _ = std::fs::write(registry_row(id, pid), serde_json::json!({"id": id, "pid": pid, "exe": exe, "started": ws::now(), "process_made": win::made(pid)}).to_string());
    Ok(pid)
}

/// The viewer of this workspace ended without the user closing it (a shutdown, an update): a
/// viewer that closes removes its own row.
pub fn was_lost(id: &str) -> bool {
    let rows = registry(Some(id));
    !rows.is_empty() && rows.iter().all(|(_, v)| v["running"] != true)
}

fn registry_row(id: &str, pid: u32) -> std::path::PathBuf {
    ws::root().join("viewers").join(format!("{id}-{pid}.json"))
}

fn start_of(row: &serde_json::Value) -> win::Start {
    win::Start { noted: row["started"].as_u64().unwrap_or(0), made: row["process_made"].as_u64() }
}

/// Registered viewers (started by this program), with whether each still runs. A pid counts as
/// the viewer only while it still is the recorded start of the recorded program: the MCP server
/// and the daemon are the same program.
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
            let live = win::started_runs(pid, start_of(&v)) && image.eq_ignore_ascii_case(v["exe"].as_str().unwrap_or(""));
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
                win::kill_started(pid, start_of(&v));
            }
            let _ = std::fs::remove_file(&path);
        }
        closed.push(serde_json::json!({"id": v["id"], "pid": pid, "was_running": running, "action": if running { "close" } else { "remove stale entry" }}));
    }
    let mut out = serde_json::json!({"dry_run": dry_run});
    out[if dry_run { "would_close" } else { "closed" }] = serde_json::json!(closed);
    Ok(out)
}

/// The workspace as it looks now, with the last picture of Revit's drawing in its place.
fn capture(id: &str, drawing: &mut look::Drawing) -> Result<Frame> {
    let (_, d) = ws::open(id)?;
    let revit = win::list_windows(&d, false).into_iter().filter(|w| look::is_revit(w) && !w.minimized).find(|w| drawing.fill(id, w).is_some());
    let fill = revit.and_then(|w| drawing.fill(id, &w));
    let (img, _, _) = ws::composite_with(id, None, fill)?;
    let (w, h) = (img.width() as i32, img.height() as i32);
    let mut bgra = img.into_raw();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Ok(Frame { w, h, bgra })
}

/// Captures on a thread of its own: a busy program answers late, and the window must not hang
/// with it. Ends the window when the workspace is stopped or gone.
fn watch(id: String, h: isize) {
    let h = h as HWND;
    let mut drawing = look::Drawing::default();
    let mut unread = 0;
    while unsafe { IsWindow(h) } != 0 {
        // One failed read is not the end: another process may be writing the file just now.
        let stopped = match ws::load(&id) {
            Ok(m) => {
                unread = 0;
                m.stopped
            }
            Err(_) => {
                unread += 1;
                unread > 5
            }
        };
        // While the user's pause holds, the last window stays: it is where they lift it.
        if stopped && (server::control_mode() == "active" || others_live(&id)) {
            // Off the list first, so a quick restart opens a new window instead of finding this one.
            let _ = std::fs::remove_file(registry_row(&id, std::process::id()));
            unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
            return;
        }
        let t0 = Instant::now();
        if unsafe { IsIconic(h) } == 0 {
            if let Ok(f) = capture(&id, &mut drawing) {
                *FRAME.lock().unwrap() = Some(f);
            }
            unsafe { PostMessageW(h, NEW_FRAME, 0, 0) };
        }
        // Stay a small load next to the work itself.
        std::thread::sleep((t0.elapsed() * 4).clamp(Duration::from_millis(800), Duration::from_secs(5)));
    }
}

fn others_live(id: &str) -> bool {
    ws::list().iter().any(|w| w["live"] == true && w["id"] != id)
}

fn update_status() {
    let w = words();
    let state = match server::control_mode().as_str() {
        "paused" => w.paused,
        "read_only" => w.looking,
        _ => w.working,
    };
    let purpose = ws::load(&ID.lock().unwrap()).ok().and_then(|m| m.purpose).unwrap_or_default();
    *STATUS.lock().unwrap() = if purpose.is_empty() { state.to_string() } else { format!("{state}: {purpose}") };
}

fn px(h: HWND, v: i32) -> i32 {
    v * unsafe { GetDpiForWindow(h) }.max(96) as i32 / 96
}

/// The pause and stop buttons, and what is left of the bar for the status.
fn layout(h: HWND) -> (RECT, RECT, RECT) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(h, &mut rc) };
    let (gap, bw) = (px(h, 6), px(h, 84));
    let (top, bottom) = (rc.bottom - px(h, BAR) + gap, rc.bottom - gap);
    let at = |x: i32| RECT { left: x, top, right: x + bw, bottom };
    if words().rtl {
        (at(gap), at(2 * gap + bw), RECT { left: 4 * gap + 2 * bw, top, right: rc.right - 2 * gap, bottom })
    } else {
        (at(rc.right - 2 * (gap + bw)), at(rc.right - gap - bw), RECT { left: 2 * gap, top, right: rc.right - 4 * gap - 2 * bw, bottom })
    }
}

fn toggle_pause(to_paused: bool) {
    let _ = if to_paused { server::set_control("paused", Some("paused from the viewer".into())) } else { server::set_control("active", Some("resumed from the viewer".into())) };
}

fn ask_stop(h: HWND) {
    let w = words();
    let (t, c) = (win::wide(w.confirm), win::wide(&title()));
    let style = MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | if w.rtl { MB_RTLREADING | MB_RIGHT } else { 0 };
    if unsafe { MessageBoxW(h, t.as_ptr(), c.as_ptr(), style) } == IDOK {
        let id = ID.lock().unwrap().clone();
        let _ = ws::stop_as(&id, false, true);
        if !others_live(&id) {
            toggle_pause(false); // nothing left to hold; the stop itself keeps the agent out
        }
    }
}

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    r | (g << 8) | (b << 16)
}

const GROUND: COLORREF = rgb(0x20, 0x24, 0x2c);
const BUTTON: COLORREF = rgb(0x3a, 0x41, 0x4d);
const INK: COLORREF = rgb(0xec, 0xee, 0xf2);
const WAITING: COLORREF = rgb(0xf2, 0xc1, 0x4e);

unsafe fn fill_rect(dc: HDC, r: &RECT, color: COLORREF) {
    let b = CreateSolidBrush(color);
    FillRect(dc, r, b);
    DeleteObject(b);
}

unsafe fn text(dc: HDC, r: &RECT, s: &str, color: COLORREF, align: u32) {
    let (t, mut r) = (win::wide(s), *r);
    SetTextColor(dc, color);
    let rtl = if words().rtl { DT_RTLREADING } else { 0 };
    DrawTextW(dc, t.as_ptr(), -1, &mut r, align | rtl | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
}

unsafe fn paint(h: HWND, dc: HDC, rc: &RECT) {
    fill_rect(dc, rc, GROUND);
    let (cw, ch) = (rc.right, rc.bottom - px(h, BAR));
    if let Some(f) = FRAME.lock().unwrap().as_ref().filter(|_| cw > 0 && ch > 0) {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = f.w;
        bmi.bmiHeader.biHeight = -f.h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let s = (cw as f64 / f.w as f64).min(ch as f64 / f.h as f64);
        let (dw, dh) = ((f.w as f64 * s) as i32, (f.h as f64 * s) as i32);
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(dc, (cw - dw) / 2, (ch - dh) / 2, dw, dh, 0, 0, f.w, f.h, f.bgra.as_ptr() as *const _, &bmi, DIB_RGB_COLORS, SRCCOPY);
    }
    let w = words();
    let face = win::wide("Segoe UI");
    let font = CreateFontW(-px(h, 13), 0, 0, 0, FW_SEMIBOLD as i32, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32, 0, face.as_ptr());
    let before = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as i32);
    let (pause, stop, status) = layout(h);
    let paused = server::control_mode() != "active";
    for (r, label) in [(&pause, if paused { w.resume } else { w.pause }), (&stop, w.stop)] {
        let b = CreateSolidBrush(BUTTON);
        let (old_brush, old_pen) = (SelectObject(dc, b), SelectObject(dc, GetStockObject(NULL_PEN)));
        RoundRect(dc, r.left, r.top, r.right, r.bottom, px(h, 8), px(h, 8));
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(b);
        text(dc, r, label, INK, DT_CENTER);
    }
    let line = STATUS.lock().unwrap().clone();
    text(dc, &status, &line, if paused { WAITING } else { INK }, if w.rtl { DT_RIGHT } else { DT_LEFT });
    SelectObject(dc, before);
    DeleteObject(font);
}

fn place_file() -> std::path::PathBuf {
    ws::root().join("viewer-place.json")
}

/// The workspace is named only when it is not the usual one.
fn title() -> String {
    let id = ID.lock().unwrap().clone();
    if id == ws::DEFAULT_ID { words().title.to_string() } else { format!("{} ({id})", words().title) }
}

/// Where the user last left the window, when that is still on a screen; else the lower corner
/// of the main screen.
fn place() -> (i32, i32, i32, i32) {
    let saved = std::fs::read_to_string(place_file()).ok().and_then(|s| serde_json::from_str::<[i32; 4]>(&s).ok());
    unsafe {
        if let Some([x, y, w, h]) = saved {
            let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
            if w >= 200 && h >= 150 && !MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_null() {
                return (x, y, w, h);
            }
        }
        let mut area: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut _ as *mut _, 0);
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem() as i32;
        let (w, h, gap) = (520 * dpi / 96, 365 * dpi / 96, 16 * dpi / 96);
        (area.right - w - gap, area.bottom - h - gap, w, h)
    }
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let redraw = || {
        update_status();
        InvalidateRect(h, null(), 0);
    };
    match msg {
        NEW_FRAME | WM_SIZE => redraw(),
        WM_ERASEBKGND => return 1,
        WM_KEYDOWN => {
            match wp as u8 {
                b'P' => toggle_pause(true),
                b'R' => toggle_pause(false),
                b'S' => ask_stop(h),
                _ => {}
            }
            redraw();
        }
        WM_LBUTTONUP => {
            let p = POINT { x: (lp & 0xffff) as i16 as i32, y: ((lp >> 16) & 0xffff) as i16 as i32 };
            let (pause, stop, _) = layout(h);
            if PtInRect(&pause, p) != 0 {
                toggle_pause(server::control_mode() == "active");
            } else if PtInRect(&stop, p) != 0 {
                ask_stop(h);
            }
            redraw();
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(lp as *mut MINMAXINFO);
            m.ptMinTrackSize = POINT { x: px(h, 320), y: px(h, 230) };
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(h, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        WM_EXITSIZEMOVE if IsZoomed(h) == 0 && IsIconic(h) == 0 => {
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(h, &mut r);
            let _ = std::fs::write(place_file(), serde_json::json!([r.left, r.top, r.right - r.left, r.bottom - r.top]).to_string());
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            // Drawn off screen first, so a new picture does not flicker.
            let mem = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, rc.right.max(1), rc.bottom.max(1));
            let before = SelectObject(mem, bmp);
            paint(h, mem, &rc);
            BitBlt(dc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, before);
            DeleteObject(bmp);
            DeleteDC(mem);
            EndPaint(h, &ps);
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    0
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
        RegisterClassW(&wc);
        let w = words();
        let title = win::wide(&title());
        let (x, y, cx, cy) = place();
        // Several workspaces: a step aside for each, so no window hides another.
        let me = std::process::id() as u64;
        let step = registry(None).iter().filter(|(_, v)| v["running"] == true && v["pid"] != me).count() as i32 * 36 * windows_sys::Win32::UI::HiDpi::GetDpiForSystem() as i32 / 96;
        let (x, y) = (x - step, y - step);
        let ex = WS_EX_TOPMOST | if w.rtl { WS_EX_RTLREADING } else { 0 };
        let h = CreateWindowExW(ex, cls.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW, x, y, cx, cy, null_mut(), null_mut(), inst, null());
        if h.is_null() {
            bail!("could not create the viewer window");
        }
        let dark = 1i32;
        const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
        DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        // The user may be typing: show it, but leave the keyboard where it is.
        ShowWindow(h, SW_SHOWNOACTIVATE);
        let (id_, raw) = (id.to_string(), h as isize);
        std::thread::spawn(move || watch(id_, raw));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let _ = std::fs::remove_file(registry_row(id, std::process::id()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pid_that_went_to_another_copy_of_this_program_is_no_viewer() {
        let ws = crate::testkit::Workspace::on_paper("reusedviewer", false, vec![]);
        let me = std::process::id();
        let row = registry_row(&ws.id, me);
        std::fs::create_dir_all(row.parent().unwrap()).unwrap();
        let running = |started: u64| {
            let v = serde_json::json!({"id": ws.id, "pid": me, "exe": std::env::current_exe().unwrap(), "started": started});
            std::fs::write(&row, v.to_string()).unwrap();
            registry(Some(&ws.id))[0].1["running"] == true
        };
        let (now, long_ago) = (running(ws::now()), running(1));
        std::fs::remove_file(&row).unwrap();
        assert!(now && !long_ago, "started now: {now}, started long ago: {long_ago}");
    }
}

//! Thin Win32 layer: desktops, job objects, processes, windows, capture and posted input.
#![allow(clippy::missing_safety_doc)]

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

const GENERIC_ALL_RIGHTS: u32 = 0x1000_0000;
const JOB_OBJECT_ALL_ACCESS: u32 = 0x001F_001F;
const MK_LBUTTON: u32 = 0x0001;
const MK_RBUTTON: u32 = 0x0002;
const MK_MBUTTON: u32 = 0x0010;
type BOOL = i32;

/// An owned desktop handle.
pub struct Desktop(pub HDESK);
unsafe impl Send for Desktop {}
unsafe impl Sync for Desktop {}
impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe { CloseDesktop(self.0) };
    }
}

/// Create (or open, when it already exists) a desktop in the caller's window station.
pub fn create_desktop(name: &str) -> Result<Desktop> {
    let w = wide(name);
    let h = unsafe { CreateDesktopW(w.as_ptr(), null(), null(), 0, GENERIC_ALL_RIGHTS, null()) };
    if h.is_null() {
        bail!("CreateDesktopW({name}) failed: error {}", last_error());
    }
    Ok(Desktop(h))
}

pub fn open_desktop(name: &str) -> Result<Desktop> {
    let w = wide(name);
    let h = unsafe { OpenDesktopW(w.as_ptr(), 0, 0, GENERIC_ALL_RIGHTS) };
    if h.is_null() {
        bail!("desktop {name} is not open (error {}); start the workspace first", last_error());
    }
    Ok(Desktop(h))
}

pub fn desktop_name(h: HDESK) -> String {
    let mut buf = [0u16; 256];
    let mut need = 0u32;
    unsafe {
        GetUserObjectInformationW(h as HANDLE, UOI_NAME, buf.as_mut_ptr() as *mut c_void, (buf.len() * 2) as u32, &mut need)
    };
    from_wide(&buf)
}

/// Name of the desktop the user currently sees and types into.
pub fn input_desktop_name() -> String {
    unsafe {
        let h = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h.is_null() {
            return "unknown (locked or secure desktop)".into();
        }
        let n = desktop_name(h);
        CloseDesktop(h);
        n
    }
}

pub fn session_id() -> u32 {
    let mut s = 0u32;
    unsafe { windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(GetCurrentProcessId(), &mut s) };
    s
}

/// Move the calling thread onto a desktop. Fails if the thread already owns windows or hooks.
pub fn set_thread_desktop(d: &Desktop) -> Result<()> {
    if unsafe { SetThreadDesktop(d.0) } == 0 {
        bail!("SetThreadDesktop failed: error {}", last_error());
    }
    Ok(())
}

// ---------------------------------------------------------------- job objects

pub struct Job(pub HANDLE);
unsafe impl Send for Job {}
unsafe impl Sync for Job {}
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn create_job(name: &str) -> Result<Job> {
    let w = wide(name);
    let h = unsafe { CreateJobObjectW(null(), w.as_ptr()) };
    if h.is_null() {
        bail!("CreateJobObjectW failed: error {}", last_error());
    }
    Ok(Job(h))
}

pub fn open_job(name: &str) -> Option<Job> {
    let w = wide(name);
    let h = unsafe { OpenJobObjectW(JOB_OBJECT_ALL_ACCESS, 0, w.as_ptr()) };
    if h.is_null() { None } else { Some(Job(h)) }
}

#[repr(C)]
struct PidList {
    assigned: u32,
    in_list: u32,
    ids: [usize; 1024],
}

pub fn job_pids(job: &Job) -> Vec<u32> {
    let mut list: PidList = unsafe { std::mem::zeroed() };
    let mut ret = 0u32;
    let ok = unsafe {
        QueryInformationJobObject(job.0, JobObjectBasicProcessIdList, &mut list as *mut _ as *mut c_void, std::mem::size_of::<PidList>() as u32, &mut ret)
    };
    if ok == 0 {
        return vec![];
    }
    list.ids[..(list.in_list as usize).min(1024)].iter().map(|&p| p as u32).collect()
}

pub fn terminate_job(job: &Job) -> bool {
    unsafe { TerminateJobObject(job.0, 1) != 0 }
}

// ---------------------------------------------------------------- processes

/// Start a program on a desktop, inside a job. The command line goes to CreateProcessW as is.
pub fn launch(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job) -> Result<u32> {
    launch_flags(desktop_name, command_line, cwd, job, 0, true)
}

/// Same as launch, with extra creation flags (CREATE_NO_WINDOW for helpers) and an optional wait for input idle.
pub fn launch_flags(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job, extra_flags: u32, wait_idle: bool) -> Result<u32> {
    let mut desk = wide(&format!("WinSta0\\{desktop_name}"));
    let mut cmd = wide(command_line);
    let cwd_w = cwd.map(wide);
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desk.as_mut_ptr();
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_SHOWNORMAL as u16;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | extra_flags,
            null(),
            cwd_w.as_ref().map(|w| w.as_ptr()).unwrap_or(null()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        bail!("CreateProcessW failed for {command_line:?}: error {}", last_error());
    }
    unsafe {
        if AssignProcessToJobObject(job.0, pi.hProcess) == 0 {
            let e = last_error();
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            bail!("AssignProcessToJobObject failed: error {e}");
        }
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
        if wait_idle {
            WaitForInputIdle(pi.hProcess, 5000);
        }
        CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

pub fn process_alive(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

pub fn kill_pid(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = TerminateProcess(h, 1);
        CloseHandle(h);
        ok != 0
    }
}

pub fn process_image(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 { String::new() } else { String::from_utf16_lossy(&buf[..n as usize]) }
    }
}

// ---------------------------------------------------------------- windows

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct WinInfo {
    /// Window handle as a decimal number; pass it back as window_id.
    pub window_id: i64,
    pub title: String,
    pub class: String,
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub minimized: bool,
    /// Position in stacking order, 0 = top.
    pub z: usize,
}

pub fn hwnd(id: i64) -> HWND {
    id as isize as HWND
}

pub fn rect(h: HWND) -> RECT {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(h, &mut r) };
    r
}

pub fn title(h: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn class(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn window_pid(h: HWND) -> (u32, u32) {
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(h, &mut pid) };
    (pid, tid)
}

pub fn info(h: HWND, z: usize) -> WinInfo {
    let r = rect(h);
    let (pid, _) = window_pid(h);
    WinInfo {
        window_id: h as isize as i64,
        title: title(h),
        class: class(h),
        pid,
        x: r.left,
        y: r.top,
        width: r.right - r.left,
        height: r.bottom - r.top,
        visible: unsafe { IsWindowVisible(h) } != 0,
        minimized: unsafe { IsIconic(h) } != 0,
        z,
    }
}

unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
    let v = &mut *(l as *mut Vec<HWND>);
    v.push(h);
    1
}

/// Top-level windows on a desktop, top of the stack first.
pub fn top_windows(d: &Desktop) -> Vec<HWND> {
    let mut v: Vec<HWND> = Vec::new();
    unsafe { EnumDesktopWindows(d.0, Some(collect), &mut v as *mut _ as LPARAM) };
    v
}

pub fn child_windows(h: HWND) -> Vec<HWND> {
    let mut v: Vec<HWND> = Vec::new();
    unsafe { EnumChildWindows(h, Some(collect), &mut v as *mut _ as LPARAM) };
    v
}

/// Visible, non-empty top-level windows with their info, top first.
pub fn list_windows(d: &Desktop, include_hidden: bool) -> Vec<WinInfo> {
    top_windows(d)
        .into_iter()
        .enumerate()
        .map(|(z, h)| info(h, z))
        .filter(|w| include_hidden || (w.visible && w.width > 0 && w.height > 0))
        .filter(|w| !(w.class == "IME" || w.class == "MSCTFIME UI" || w.class.starts_with("GDI+ Hook")))
        .collect()
}

pub fn is_window(h: HWND) -> bool {
    unsafe { IsWindow(h) != 0 }
}

pub fn move_window(h: HWND, x: i32, y: i32, w: i32, hh: i32) -> bool {
    unsafe { MoveWindow(h, x, y, w, hh, 1) != 0 }
}

pub fn show_window(h: HWND, cmd: i32) {
    unsafe { ShowWindow(h, cmd as SHOW_WINDOW_CMD) };
}

pub fn close_window(h: HWND) -> bool {
    unsafe { PostMessageW(h, WM_CLOSE, 0, 0) != 0 }
}

pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

// ---------------------------------------------------------------- capture

/// BGRA pixels of one window, captured with PrintWindow(PW_RENDERFULLCONTENT).
pub fn capture_window(h: HWND) -> Result<(i32, i32, Vec<u8>)> {
    let r = rect(h);
    let (w, hh) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || hh <= 0 {
        bail!("window has no size");
    }
    unsafe {
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -hh;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB as u32;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(mem);
            ReleaseDC(null_mut(), screen);
            bail!("CreateDIBSection failed");
        }
        let old = SelectObject(mem, bmp as HGDIOBJ);
        let ok = PrintWindow(h, mem, 2 as PRINT_WINDOW_FLAGS);
        let n = (w * hh * 4) as usize;
        let data = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        if ok == 0 {
            bail!("PrintWindow failed");
        }
        Ok((w, hh, data))
    }
}

// ---------------------------------------------------------------- input

fn make_lparam(x: i32, y: i32) -> LPARAM {
    (((y as u32 & 0xffff) << 16) | (x as u32 & 0xffff)) as i32 as LPARAM
}

/// Deepest visible, enabled child window under a screen point, starting from a top-level window.
pub fn deepest_child_at(top: HWND, sx: i32, sy: i32) -> HWND {
    let mut cur = top;
    loop {
        let mut p = POINT { x: sx, y: sy };
        unsafe { ScreenToClient(cur, &mut p) };
        let next = unsafe { ChildWindowFromPointEx(cur, p, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT) };
        if next.is_null() || next == cur {
            return cur;
        }
        cur = next;
    }
}

/// Topmost visible top-level window on the desktop containing a screen point.
pub fn top_window_at(d: &Desktop, sx: i32, sy: i32) -> Option<HWND> {
    for h in top_windows(d) {
        if unsafe { IsWindowVisible(h) } == 0 || unsafe { IsIconic(h) } != 0 {
            continue;
        }
        let r = rect(h);
        if sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom {
            return Some(h);
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// Post a click at a screen point of the hidden desktop to whatever window is there.
pub fn post_click(d: &Desktop, sx: i32, sy: i32, button: Button, count: u32) -> Result<HWND> {
    let top = top_window_at(d, sx, sy).ok_or_else(|| anyhow!("no window at {sx},{sy} in the workspace"))?;
    let target = deepest_child_at(top, sx, sy);
    let mut p = POINT { x: sx, y: sy };
    unsafe { ScreenToClient(target, &mut p) };
    let lp = make_lparam(p.x, p.y);
    let (down, up, dbl, mk) = match button {
        Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON),
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, MK_MBUTTON),
    };
    unsafe {
        let hit = SendMessageW(target, WM_NCHITTEST, 0, make_lparam(sx, sy));
        PostMessageW(target, WM_SETCURSOR, target as WPARAM, ((down as isize) << 16) | (hit & 0xffff));
        PostMessageW(target, WM_MOUSEMOVE, 0, lp);
        for i in 0..count.max(1) {
            PostMessageW(target, if i == 1 { dbl } else { down }, mk as WPARAM, lp);
            PostMessageW(target, up, 0, lp);
        }
    }
    Ok(target)
}

pub fn post_move(d: &Desktop, sx: i32, sy: i32) -> Result<()> {
    let top = top_window_at(d, sx, sy).ok_or_else(|| anyhow!("no window at {sx},{sy}"))?;
    let target = deepest_child_at(top, sx, sy);
    let mut p = POINT { x: sx, y: sy };
    unsafe { ScreenToClient(target, &mut p) };
    unsafe { PostMessageW(target, WM_MOUSEMOVE, 0, make_lparam(p.x, p.y)) };
    Ok(())
}

pub fn post_drag(d: &Desktop, from: (i32, i32), to: (i32, i32), steps: u32) -> Result<()> {
    let top = top_window_at(d, from.0, from.1).ok_or_else(|| anyhow!("no window at {},{}", from.0, from.1))?;
    let target = deepest_child_at(top, from.0, from.1);
    let client = |sx: i32, sy: i32| {
        let mut p = POINT { x: sx, y: sy };
        unsafe { ScreenToClient(target, &mut p) };
        make_lparam(p.x, p.y)
    };
    unsafe {
        PostMessageW(target, WM_LBUTTONDOWN, MK_LBUTTON as WPARAM, client(from.0, from.1));
        let n = steps.max(1) as i32;
        for i in 1..=n {
            let x = from.0 + (to.0 - from.0) * i / n;
            let y = from.1 + (to.1 - from.1) * i / n;
            PostMessageW(target, WM_MOUSEMOVE, MK_LBUTTON as WPARAM, client(x, y));
        }
        PostMessageW(target, WM_LBUTTONUP, 0, client(to.0, to.1));
    }
    Ok(())
}

pub fn post_scroll(d: &Desktop, sx: i32, sy: i32, clicks: i32) -> Result<()> {
    let top = top_window_at(d, sx, sy).ok_or_else(|| anyhow!("no window at {sx},{sy}"))?;
    let target = deepest_child_at(top, sx, sy);
    let delta = (clicks * 120) as i16 as u16 as usize;
    unsafe { PostMessageW(target, WM_MOUSEWHEEL, delta << 16, make_lparam(sx, sy)) };
    Ok(())
}

/// The control that has keyboard focus in a window's thread, or the window itself.
pub fn focus_of(h: HWND) -> HWND {
    let (_, tid) = window_pid(h);
    let mut gi: GUITHREADINFO = unsafe { std::mem::zeroed() };
    gi.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    if unsafe { GetGUIThreadInfo(tid, &mut gi) } != 0 && !gi.hwndFocus.is_null() {
        gi.hwndFocus
    } else {
        h
    }
}

/// Run f on a fresh thread attached to a desktop. Needed for anything that shares input state
/// with the workspace's threads (AttachThreadInput refuses threads on different desktops).
pub fn on_desktop<R: Send + 'static>(desktop: &str, f: impl FnOnce() -> R + Send + 'static) -> Result<R> {
    let name = desktop.to_string();
    std::thread::spawn(move || -> Result<R> {
        let d = open_desktop(&name)?;
        set_thread_desktop(&d)?;
        Ok(f())
    })
    .join()
    .map_err(|_| anyhow!("desktop thread panicked"))?
}

/// Move keyboard focus to a control in another thread (call on a thread of the same desktop).
pub fn focus_control(h: HWND) -> bool {
    let (_, ttid) = window_pid(h);
    let me = unsafe { GetCurrentThreadId() };
    unsafe {
        let attached = AttachThreadInput(me, ttid, 1) != 0;
        let prev = SetFocus(h);
        if attached {
            AttachThreadInput(me, ttid, 0);
        }
        !prev.is_null() || GetLastError() == 0
    }
}

/// Root (top-level) window of a control.
pub fn root_of(h: HWND) -> HWND {
    unsafe { GetAncestor(h, GA_ROOT) }
}

pub fn is_text_input(h: HWND) -> bool {
    let c = class(h).to_ascii_lowercase();
    c.contains("edit") || c.starts_with("richedit") || c == "combobox" || c.contains("textbox")
}

/// Press a classic Win32 button (push, check box or radio) without UI Automation.
pub fn press_button(h: HWND) -> bool {
    unsafe {
        let root = root_of(h);
        SendMessageW(root, WM_ACTIVATE, WA_ACTIVE as WPARAM, 0);
        PostMessageW(h, 0x00F5, 0, 0) != 0 // BM_CLICK
    }
}

/// Give a top-level window activation and focus without touching the user's desktop.
pub fn activate(h: HWND) {
    unsafe {
        SendMessageW(h, WM_ACTIVATE, WA_ACTIVE as WPARAM, 0);
        SendMessageW(h, WM_SETFOCUS, 0, 0);
    }
}

pub fn post_chars(target: HWND, text: &str) {
    for u in text.encode_utf16() {
        let ch = if u == b'\n' as u16 { 13 } else { u };
        unsafe { PostMessageW(target, WM_CHAR, ch as WPARAM, 1) };
    }
}

/// Virtual-key code for a key name such as "enter", "f5", "a", "ctrl".
pub fn vk(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_lowercase();
    let v = match n.as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        "backspace" | "back" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" | "menu" => VK_MENU,
        "win" | "meta" => VK_LWIN,
        "apps" | "contextmenu" => VK_APPS,
        "-" | "minus" => VK_OEM_MINUS,
        "=" | "plus" | "equal" => VK_OEM_PLUS,
        "," | "comma" => VK_OEM_COMMA,
        "." | "period" => VK_OEM_PERIOD,
        _ => {
            if let Some(f) = n.strip_prefix('f').and_then(|s| s.parse::<u16>().ok()) {
                if (1..=24).contains(&f) {
                    return Some(VK_F1 + f - 1);
                }
            }
            let mut chars = n.chars();
            let c = chars.next()?;
            if chars.next().is_none() && c.is_ascii_alphanumeric() {
                return Some(c.to_ascii_uppercase() as u16);
            }
            return None;
        }
    };
    Some(v)
}

fn key_lparam(vk: u16, up: bool, alt: bool) -> LPARAM {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } & 0xff;
    let mut l: u32 = 1 | (scan << 16);
    if alt {
        l |= 1 << 29;
    }
    if up {
        l |= (1 << 30) | (1 << 31);
    }
    l as i32 as LPARAM
}

/// Post a key press (with modifiers) to a window's focused control. Modifier state is made
/// visible to the target thread by attaching input queues and setting the shared key state.
pub fn post_key(window: HWND, key: u16, mods: &[u16], repeat: u32) -> Result<HWND> {
    let target = focus_of(window);
    let (_, ttid) = window_pid(target);
    let me = unsafe { GetCurrentThreadId() };
    let alt = mods.contains(&VK_MENU);
    let attached = !mods.is_empty() && unsafe { AttachThreadInput(me, ttid, 1) } != 0;
    let mut saved = [0u8; 256];
    unsafe {
        if attached {
            GetKeyboardState(saved.as_mut_ptr());
            let mut st = saved;
            for &m in mods {
                st[m as usize] |= 0x80;
                if m == VK_CONTROL { st[VK_LCONTROL as usize] |= 0x80; }
                if m == VK_SHIFT { st[VK_LSHIFT as usize] |= 0x80; }
                if m == VK_MENU { st[VK_LMENU as usize] |= 0x80; }
            }
            SetKeyboardState(st.as_ptr());
        }
        let (down_msg, up_msg) = if alt { (WM_SYSKEYDOWN, WM_SYSKEYUP) } else { (WM_KEYDOWN, WM_KEYUP) };
        for &m in mods {
            PostMessageW(target, down_msg, m as WPARAM, key_lparam(m, false, alt));
        }
        for _ in 0..repeat.max(1) {
            PostMessageW(target, down_msg, key as WPARAM, key_lparam(key, false, alt));
            PostMessageW(target, up_msg, key as WPARAM, key_lparam(key, true, alt));
        }
        for &m in mods.iter().rev() {
            PostMessageW(target, up_msg, m as WPARAM, key_lparam(m, true, alt));
        }
        if attached {
            std::thread::sleep(std::time::Duration::from_millis(60));
            SetKeyboardState(saved.as_ptr());
            AttachThreadInput(me, ttid, 0);
        }
    }
    Ok(target)
}

/// Send WM_SETTEXT to a control (exact, no keyboard involved).
pub fn set_text(h: HWND, text: &str) -> bool {
    let w = wide(text);
    unsafe { SendMessageW(h, WM_SETTEXT, 0, w.as_ptr() as LPARAM) != 0 }
}

pub fn get_text(h: HWND) -> String {
    unsafe {
        let n = SendMessageW(h, WM_GETTEXTLENGTH, 0, 0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = SendMessageW(h, WM_GETTEXT, (n + 1) as WPARAM, buf.as_mut_ptr() as LPARAM) as usize;
        String::from_utf16_lossy(&buf[..got.min(n)])
    }
}

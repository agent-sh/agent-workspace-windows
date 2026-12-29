//! Thin Win32 layer: desktops, job objects, processes, windows, capture and posted input.
#![allow(clippy::missing_safety_doc)]

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};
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
#[allow(clippy::upper_case_acronyms)]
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

pub struct Listed {
    pub pid: u32,
    /// Who started it; that one may have ended since.
    pub parent: u32,
    pub name: String,
}

/// Every process of the machine.
pub fn processes() -> Vec<Listed> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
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
            out.push(Listed { pid: e.th32ProcessID, parent: e.th32ParentProcessID, name: from_wide(&e.szExeFile) });
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

pub fn terminate_job(job: &Job) -> bool {
    unsafe { TerminateJobObject(job.0, 1) != 0 }
}

// ---------------------------------------------------------------- processes

/// A Unicode environment block: the current environment with overrides, or None for no overrides.
pub fn env_block(overrides: &[(String, String)]) -> Option<Vec<u16>> {
    if overrides.is_empty() {
        return None;
    }
    let mut vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| !overrides.iter().any(|(o, _)| o.eq_ignore_ascii_case(k))).collect();
    vars.extend(overrides.iter().cloned());
    vars.sort_by_key(|a| a.0.to_uppercase());
    let mut out: Vec<u16> = Vec::new();
    for (k, v) in vars {
        out.extend(format!("{k}={v}").encode_utf16());
        out.push(0);
    }
    out.push(0);
    Some(out)
}

/// Start something through a short-lived copy of this program (`start WHAT ID`) and return the pid
/// it reports as its exit code. With that copy gone, the new process has no living parent: a client
/// that ends the MCP server with its process tree (taskkill /T) does not reach it. `place` is the
/// workspace's desktop and job; None is the user's desktop.
pub fn start_apart(what: &str, id: &str, place: Option<(&str, &Job)>, env: &[(String, String)]) -> Result<u32> {
    let line = crate::line_for(&std::env::current_exe()?.to_string_lossy(), &["start".into(), what.into(), id.into()])?;
    let mut cmd = wide(&line);
    let mut desk = place.map(|(d, _)| wide(&format!("WinSta0\\{d}")));
    let block = env_block(env);
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desk.as_mut().map(|d| d.as_mut_ptr()).unwrap_or(null_mut());
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS,
            block.as_ref().map(|e| e.as_ptr() as *const c_void).unwrap_or(null()),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        bail!("CreateProcessW failed for {line:?}: error {}", last_error());
    }
    let mut code = 0u32;
    let mut refused = 0u32;
    let mut late = false;
    unsafe {
        if place.is_some_and(|(_, job)| AssignProcessToJobObject(job.0, pi.hProcess) == 0) {
            refused = last_error();
            TerminateProcess(pi.hProcess, 1);
        } else {
            ResumeThread(pi.hThread);
        }
        // Up to 5 s of it is the wait until the new program is ready for input.
        if WaitForSingleObject(pi.hProcess, 30_000) == WAIT_OBJECT_0 {
            GetExitCodeProcess(pi.hProcess, &mut code);
        } else {
            // It must not start the program later, when nobody waits for it.
            late = true;
            TerminateProcess(pi.hProcess, 1);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    if refused != 0 {
        bail!("AssignProcessToJobObject failed: error {refused}");
    }
    if late {
        bail!("{what} did not start within 30 s");
    }
    // Process ids are multiples of 4; 1 is a copy that was ended, 101 one that panicked.
    if code == 0 || !code.is_multiple_of(4) {
        bail!("{what} did not start");
    }
    Ok(code)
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

/// Held until dropped: no other process of this program holds the same name meanwhile.
pub struct NamedLock(HANDLE);

impl Drop for NamedLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// None when Windows gives no lock within 5 s; the caller goes on without it.
pub fn named_lock(name: &str) -> Option<NamedLock> {
    named_lock_within(name, 5000)
}

pub fn named_lock_within(name: &str, ms: u32) -> Option<NamedLock> {
    let name = wide(name);
    unsafe {
        let h = CreateMutexW(null(), 0, name.as_ptr());
        if h.is_null() {
            return None;
        }
        match WaitForSingleObject(h, ms) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Some(NamedLock(h)),
            _ => {
                CloseHandle(h);
                None
            }
        }
    }
}

/// Start a program on this process's desktop that shares nothing with it: no pipes, no
/// console. It may outlive us, and a pipe it held would keep our client waiting.
pub fn start_detached(command_line: &str) -> Result<u32> {
    let mut cmd = wide(command_line);
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { CreateProcessW(null(), cmd.as_mut_ptr(), null(), null(), 0, DETACHED_PROCESS, null(), null(), &si, &mut pi) } == 0 {
        bail!("CreateProcessW failed for {command_line:?}: error {}", last_error());
    }
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// Start this program again as the daemon or the viewer of a workspace, on the same desktop and in
/// the same job as the caller.
pub fn start_self(what: &str, id: &str) -> Result<u32> {
    if !matches!(what, "daemon" | "viewer") {
        bail!("use: start daemon|viewer|program ID");
    }
    start_detached(&crate::line_for(&std::env::current_exe()?.to_string_lossy(), &[what.into(), id.into()])?)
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

/// What tells a process that this program started from a later one with the same pid.
#[derive(Clone, Copy)]
pub struct Start {
    /// When the start was noted, in seconds since 1970. It may take half a minute.
    pub noted: u64,
    /// When Windows made the process (see made), where that was noted too.
    pub made: Option<u64>,
}

/// The program that was started under this pid, if the pid is still its own. Windows gives the pid
/// of a program that ended to the next one, which may be the user's.
fn started_as(pid: u32, start: Start, access: u32) -> Option<ProcessHandle> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | access, 0, pid) };
    let h = (!h.is_null()).then_some(ProcessHandle(h))?;
    let made = times(h.0)?[0];
    if let Some(exactly) = start.made {
        return (made == exactly).then_some(h);
    }
    const TO_1970_S: u64 = 11_644_473_600;
    let made = (made / 10_000_000).checked_sub(TO_1970_S)?;
    (made <= start.noted + 5 && start.noted <= made + 120).then_some(h)
}

/// When the process that has this pid now was made (see times): 0 when there is none, None when
/// Windows does not say.
pub fn made(pid: u32) -> Option<u64> {
    made_where(pid, |_| true)
}

fn made_where(pid: u32, fits: impl FnOnce(HANDLE) -> bool) -> Option<u64> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return (last_error() == ERROR_INVALID_PARAMETER).then_some(0);
    }
    let h = ProcessHandle(h);
    if fits(h.0) {
        times(h.0).map(|t| t[0])
    } else {
        Some(0)
    }
}

/// The same for a program that was started in a job: 0 also when the pid is by now that of a
/// process outside it.
pub fn made_in(job: &Job, pid: u32) -> Option<u64> {
    let mut inside = 0;
    made_where(pid, |h| unsafe { IsProcessInJob(h, job.0, &mut inside) == 0 || inside != 0 })
}

struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn started_runs(pid: u32, start: Start) -> bool {
    let mut code = 0u32;
    started_as(pid, start, 0).is_some_and(|h| unsafe { GetExitCodeProcess(h.0, &mut code) != 0 } && code == STILL_ACTIVE as u32)
}

pub fn kill_started(pid: u32, start: Start) -> bool {
    started_as(pid, start, PROCESS_TERMINATE).is_some_and(|h| unsafe { TerminateProcess(h.0, 1) != 0 })
}

/// When a process was made and ended, and the processor time it used in the kernel and outside
/// it, in units of 100 ns (the first two since 1601).
fn times(h: HANDLE) -> Option<[u64; 4]> {
    let mut t: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [made, exit, kernel, user] = &mut t;
    let ok = unsafe { GetProcessTimes(h, made, exit, kernel, user) } != 0;
    ok.then(|| t.map(|f| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)))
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

/// Visible, non-empty top-level windows with their info, top first.
pub fn list_windows(d: &Desktop, include_hidden: bool) -> Vec<WinInfo> {
    top_windows(d)
        .into_iter()
        .enumerate()
        .map(|(z, h)| info(h, z))
        .filter(|w| include_hidden || (w.visible && w.width > 0 && w.height > 0))
        .filter(|w| !is_overlay(&w.class))
        .collect()
}

/// Windows' own marks that float above everything (the input indicator of protected sign-in
/// prompts, IME helpers). They are nobody's target and only hide what is under them.
pub fn is_overlay(class: &str) -> bool {
    matches!(class, "IME" | "MSCTFIME UI" | "UAC_InputIndicatorOverlayWnd" | "UAC Input Indicator" | "SysShadow") || class.starts_with("GDI+ Hook")
}

/// Every child window, at any depth.
pub fn children(h: HWND) -> Vec<HWND> {
    let mut v: Vec<HWND> = Vec::new();
    unsafe { EnumChildWindows(h, Some(collect), &mut v as *mut _ as LPARAM) };
    v
}

/// Visible, with every parent visible too.
pub fn shown(h: HWND) -> bool {
    unsafe { IsWindowVisible(h) != 0 }
}

pub fn owner(h: HWND) -> Option<HWND> {
    Some(unsafe { GetWindow(h, GW_OWNER) }).filter(|o| !o.is_null())
}

/// Whether the owner of this window, or an owner of that one, is `main`.
fn owned_by(h: HWND, main: HWND) -> bool {
    std::iter::successors(owner(h), |up| owner(*up)).take(8).any(|up| root_of(up) == main)
}

/// Whether a window without a title bar belongs to this one: a menu or a drop-down list of its
/// program, or of a program that draws a part of it, such as a web page inside the window.
pub fn belongs_to(h: HWND, main: HWND) -> bool {
    let pid = window_pid(h).0;
    if pid == window_pid(main).0 {
        return true;
    }
    owned_by(h, main) || children(main).into_iter().any(|c| window_pid(c).0 == pid)
}

pub fn is_menu(h: HWND) -> bool {
    matches!(class(h).as_str(), "#32768" | "ComboLBox" | "tooltips_class32")
}

/// A menu, a drop-down list or a tooltip: a window that comes and goes over the one it belongs to.
pub fn is_popup(h: HWND) -> bool {
    if has_caption(h) {
        return false;
    }
    let (style, ex) = unsafe { (GetClassLongW(h, GCL_STYLE), GetWindowLongW(h, GWL_EXSTYLE) as u32) };
    is_menu(h) || style & CS_DROPSHADOW != 0 || ex & (WS_EX_NOACTIVATE | WS_EX_TRANSPARENT) != 0
}

/// The window at the end of the owner chain: the main window for a dialog or a palette.
pub fn main_of(h: HWND) -> HWND {
    std::iter::successors(Some(root_of(h)), |up| owner(*up).map(root_of)).take(8).last().unwrap_or(h)
}

/// The dialog that a switched-off window waits for, best guess first: one that it owns, one of the
/// same main window (a palette is switched off with that), or one without an owner that has all the
/// other windows of its thread switched off. Another main window of a program that is at work is
/// none of these.
pub fn dialog_of(h: HWND) -> Option<HWND> {
    let (top, main) = (root_of(h), main_of(h));
    let after = |h: HWND, which| Some(unsafe { GetWindow(h, which) }).filter(|n| !n.is_null());
    let all: Vec<HWND> = std::iter::successors(after(top, GW_HWNDFIRST), |n| after(*n, GW_HWNDNEXT)).take(5000).filter(|n| *n != top && shown(*n)).collect();
    let open: Vec<HWND> = all.iter().copied().filter(|n| enabled(*n)).collect();
    let titled = |of: HWND| open.iter().copied().find(|n| has_caption(*n) && owned_by(*n, of));
    // One without a title bar may look like a menu, so Windows' own answer counts. It also names
    // helpers that nobody sees.
    let bare = |of: HWND| after(of, GW_ENABLEDPOPUP).filter(|n| open.contains(n) && !is_menu(*n)).or_else(|| open.iter().copied().find(|n| !is_popup(*n) && owned_by(*n, of)));
    let held_with = main != top && !enabled(main);
    titled(top).or_else(|| titled(main).filter(|_| held_with)).or_else(|| bare(top)).or_else(|| bare(main).filter(|_| held_with)).or_else(|| {
        let thread = |n: HWND| window_pid(n).1;
        let others_off = |d: HWND| all.iter().all(|n| *n == d || thread(*n) != thread(d) || !has_caption(*n) || !enabled(*n) || off_screen(*n));
        let no_main_window = |d: HWND| unsafe { GetWindowLongW(d, GWL_STYLE) } as u32 & WS_MINIMIZEBOX == 0;
        open.iter().copied().find(|d| owner(*d).is_none() && has_caption(*d) && thread(*d) == thread(top) && no_main_window(*d) && !off_screen(*d) && others_off(*d))
    })
}

/// Wholly outside the desktop, where some programs park a helper window with a title bar.
pub fn off_screen(h: HWND) -> bool {
    let r = rect(h);
    let (w, hh) = screen_size();
    r.right <= 0 || r.bottom <= 0 || r.left >= w || r.top >= hh
}

/// A window with a title bar: a main window or a dialog, not a menu or a drop-down list.
pub fn has_caption(h: HWND) -> bool {
    unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION }
}

/// False while a modal dialog holds the window.
pub fn enabled(h: HWND) -> bool {
    unsafe { IsWindowEnabled(h) != 0 }
}

/// Why a window takes no input from a user now: a dialog holds it, or its program switched it off.
pub fn held(h: HWND) -> Option<String> {
    let top = root_of(h);
    if enabled(top) {
        return None;
    }
    Some(match dialog_of(top).map(title) {
        Some(dialog) => format!("{:?} takes no input while its dialog {dialog:?} is open, so nothing was done; answer the dialog first", title(top)),
        None => format!("{:?} takes no input now, as its program is at work, so nothing was done; take a screenshot, and try again when it is done. If another window of the program asks something, name that window", title(top)),
    })
}

/// Client area as (x, y, width, height), x and y in workspace pixels.
pub fn client_rect(h: HWND) -> (i32, i32, i32, i32) {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let mut p = POINT { x: 0, y: 0 };
    unsafe {
        GetClientRect(h, &mut r);
        ClientToScreen(h, &mut p);
    }
    (p.x, p.y, r.right - r.left, r.bottom - r.top)
}

pub fn dlg_item(dialog: HWND, id: i32) -> Option<HWND> {
    let h = unsafe { GetDlgItem(dialog, id) };
    (!h.is_null()).then_some(h)
}

/// Click a classic button, radio button or check box and wait until the dialog has handled it.
pub fn send_click(h: HWND) {
    unsafe {
        ask(root_of(h), WM_ACTIVATE, WA_ACTIVE as WPARAM, 0);
        ask(h, 0x00F5, 0, 0); // BM_CLICK
    }
}

/// SendMessage that gives up on a program that hangs, instead of hanging with it.
unsafe fn ask(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<usize> {
    let mut out: usize = 0;
    (SendMessageTimeoutW(h, msg, wp, lp, SMTO_ABORTIFHUNG, ANSWER_MS, &mut out) != 0).then_some(out)
}

/// How long a program may take to answer: Windows itself calls one that takes longer "not responding".
const ANSWER_MS: u32 = 5_000;

/// Whether Windows keeps from a window what this process sends it, as it does for a program that runs
/// as administrator. WM_NULL reaches those too.
pub fn out_of_reach(h: HWND) -> bool {
    unsafe { ask(h, WM_QUERYUISTATE, 0, 0) }.is_none() && last_error() == ERROR_ACCESS_DENIED
}

/// For calls that wait for the program without a limit of their own.
pub fn answers(h: HWND) -> bool {
    unsafe { ask(h, WM_NULL, 0, 0) }.is_some()
}

/// Give a busy program time to answer. False when it did not within that time.
pub fn wait_answer(h: HWND, wait: Duration) -> bool {
    let t0 = Instant::now();
    loop {
        if answers(h) {
            return true;
        }
        if t0.elapsed() >= wait || !is_window(h) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Move, size or stack a window of another program. One that hangs does it once it goes on.
fn place(h: HWND, after: HWND, (x, y, w, hh): (i32, i32, i32, i32), flags: SET_WINDOW_POS_FLAGS) -> bool {
    let later = if answers(h) { 0 } else { SWP_ASYNCWINDOWPOS };
    unsafe { SetWindowPos(h, after, x, y, w, hh, SWP_NOACTIVATE | flags | later) != 0 }
}

/// Processor time a process has used, in milliseconds.
pub fn cpu_ms(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let t = times(h);
        CloseHandle(h);
        t.map(|[_, _, kernel, user]| kernel / 10_000 + user / 10_000)
    }
}

/// Wait until a program has finished what it was told: the window that `find` gives answers at
/// once and its process has been quiet for quiet_ms. Returns how long that took. It cannot see
/// work that another process or a server does for the program.
pub fn wait_ready(quiet_ms: u64, timeout_ms: u64, mut find: impl FnMut() -> Result<Option<HWND>>) -> Result<u64> {
    const TICK: u64 = 100;
    let t0 = Instant::now();
    let mut quiet = Instant::now();
    let mut seen = (0, Instant::now(), None);
    loop {
        let found = find()?;
        let mut ready = false;
        if let Some(h) = found {
            let (pid, _) = window_pid(h);
            let asked = Instant::now();
            let mut out: usize = 0;
            let answers = unsafe { SendMessageTimeoutW(h, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 1_000, &mut out) != 0 } && asked.elapsed() < Duration::from_millis(TICK);
            let now = (pid, Instant::now(), cpu_ms(pid));
            // Under a third of one core is a program at rest; Revit never goes to nothing.
            ready = answers
                && now.0 == seen.0
                && match (seen.2, now.2) {
                    (Some(a), Some(b)) => u128::from(b.saturating_sub(a)) * 3 < now.1.duration_since(seen.1).as_millis(),
                    _ => true,
                };
            seen = now;
        }
        if !ready {
            quiet = Instant::now();
        } else if quiet.elapsed() >= Duration::from_millis(quiet_ms) {
            return Ok(t0.elapsed().as_millis() as u64);
        }
        if t0.elapsed() > Duration::from_millis(timeout_ms) {
            match found {
                Some(_) => bail!("still working after {timeout_ms} ms"),
                None => bail!("no window to wait for after {timeout_ms} ms; name it with title_contains"),
            }
        }
        std::thread::sleep(Duration::from_millis(TICK));
    }
}

/// How many entries a classic list box has; 0 for a control that only calls itself one.
pub fn list_length(list: HWND) -> usize {
    const GETCOUNT: u32 = 0x018B;
    unsafe { ask(list, GETCOUNT, 0, 0) }.filter(|n| (*n as i32) > 0).unwrap_or(0)
}

/// Select one entry of a classic list box, bring it into view and tell the dialog, as a click
/// does. False when the list did not take it.
pub fn select_entry(list: HWND, index: usize) -> bool {
    const SETSEL: u32 = 0x0185;
    const SETCURSEL: u32 = 0x0186;
    const GETSEL: u32 = 0x0187;
    const GETCURSEL: u32 = 0x0188;
    const SELCHANGE: usize = 1;
    const NOTIFY: i32 = 0x0001; // LBS_NOTIFY
    const SEVERAL: i32 = 0x0008 | 0x0800; // LBS_MULTIPLESEL, LBS_EXTENDEDSEL
    unsafe {
        let style = GetWindowLongW(list, GWL_STYLE);
        let several = style & SEVERAL != 0;
        let took = if several {
            ask(list, SETSEL, 0, -1);
            ask(list, SETSEL, 1, index as LPARAM);
            ask(list, GETSEL, index, 0).is_some_and(|s| s as i32 > 0)
        } else {
            ask(list, SETCURSEL, index, 0);
            ask(list, GETCURSEL, 0, 0) == Some(index)
        };
        if took && style & NOTIFY != 0 {
            let id = GetDlgCtrlID(list) as u32 as usize & 0xFFFF;
            ask(GetParent(list), WM_COMMAND, id | (SELCHANGE << 16), list as LPARAM);
        }
        took
    }
}

pub fn checked(h: HWND) -> bool {
    unsafe { ask(h, 0x00F0, 0, 0) == Some(1) } // BM_GETCHECK
}

/// Pick a combo box entry by the start of its text and tell the dialog.
pub fn choose(dialog: HWND, combo: HWND, id: i32, text: &str) -> bool {
    let t = wide(text);
    unsafe {
        let ok = ask(combo, 0x014D, usize::MAX, t.as_ptr() as LPARAM).map(|n| n as isize >= 0).unwrap_or(false); // CB_SELECTSTRING
        ask(dialog, WM_COMMAND, ((1u32 << 16) | (id as u32 & 0xffff)) as WPARAM, combo as LPARAM); // CBN_SELCHANGE
        ok
    }
}

/// Whether the window's thread turns this key into this letter or digit. On a hidden desktop a
/// thread often has no keyboard layout at all, and a non-Latin layout types other letters.
pub fn key_types(h: HWND, c: char) -> bool {
    let (_, tid) = window_pid(h);
    let layout = unsafe { GetKeyboardLayout(tid) };
    if layout.is_null() {
        return false;
    }
    let k = unsafe { VkKeyScanExW(c.to_ascii_lowercase() as u16, layout) };
    // The high byte is the shift state the character needs.
    k == c.to_ascii_uppercase() as i16
}

pub fn is_window(h: HWND) -> bool {
    unsafe { IsWindow(h) != 0 }
}

pub fn move_window(h: HWND, x: i32, y: i32, w: i32, hh: i32) -> bool {
    place(h, null_mut(), (x, y, w, hh), SWP_NOZORDER)
}

pub fn close_window(h: HWND) -> bool {
    unsafe { PostMessageW(h, WM_CLOSE, 0, 0) != 0 }
}

pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

// ---------------------------------------------------------------- capture

type Picture = Result<(i32, i32, Vec<u8>)>;

/// BGRA pixels of one window. The window's program draws them, so the capture has a thread of its
/// own that is left behind when the program hangs, one for a window, until it goes on or ends.
pub fn capture_window(h: HWND) -> Picture {
    static LEFT: Mutex<Vec<isize>> = Mutex::new(vec![]);
    let left = || LEFT.lock().unwrap_or_else(|e| e.into_inner());
    let raw = h as isize;
    let hangs = || anyhow!("not in the picture, its program does not answer. If it is only busy, use wait_ready and take the picture again; if it hangs, workspace_kill_app ends it");
    if left().contains(&raw) {
        return Err(hangs());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) } as isize;
    std::thread::spawn(move || {
        unsafe { SetThreadDesktop(desktop as HDESK) };
        let _ = tx.send(print_window(raw as HWND));
        left().retain(|x| *x != raw);
    });
    if let Ok(r) = rx.recv_timeout(Duration::from_millis(ANSWER_MS.into())) {
        return r;
    }
    // It may have come just now: then its thread has passed, or will pass, the line that clears it.
    let mut left = left();
    rx.try_recv().unwrap_or_else(|_| {
        left.push(raw);
        Err(hangs())
    })
}

/// PrintWindow(PW_RENDERFULLCONTENT). It waits for the window's program.
fn print_window(h: HWND) -> Picture {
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
        bmi.bmiHeader.biCompression = BI_RGB;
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
        Ok((w, hh, to_full_size(w, hh, data, drawn_scale(h))))
    }
}

/// How large a window draws itself, against the size it has: less than 1 for a program that knows
/// nothing of display scaling. It draws for 96 dpi, and Windows stretches that on a real screen.
fn drawn_scale(h: HWND) -> f64 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    let (mut x, mut y) = (0u32, 0u32);
    let own = unsafe { GetDpiForWindow(h) };
    let screen = unsafe { GetDpiForMonitor(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    if screen < 0 || own == 0 || x == 0 {
        return 1.0;
    }
    f64::from(own) / f64::from(x)
}

/// A picture that fills only the top left part of its window, stretched to the whole of it, so
/// that everything stands where the window has it. One that is drawn beyond that part stays.
fn to_full_size(w: i32, h: i32, data: Vec<u8>, scale: f64) -> Vec<u8> {
    // Rounded up: a last row or column may be only partly drawn.
    let (dw, dh) = ((f64::from(w) * scale).ceil() as i32, (f64::from(h) * scale).ceil() as i32);
    if scale > 0.99 || dw < 1 || dh < 1 {
        return data;
    }
    let drawn = |x: i32, y: i32| data[((y * w + x) * 4) as usize..][..3] != [0, 0, 0];
    if (0..h).any(|y| (if y <= dh { dw + 1 } else { 0 }..w).any(|x| drawn(x, y))) {
        return data;
    }
    let part = |img: &image::RgbaImage| image::imageops::crop_imm(img, 0, 0, dw as u32, dh as u32).to_image();
    match image::RgbaImage::from_raw(w as u32, h as u32, data) {
        // The order of the colours does not matter here.
        Some(img) => image::imageops::resize(&part(&img), w as u32, h as u32, image::imageops::FilterType::Triangle).into_raw(),
        None => vec![0; (w * h * 4) as usize],
    }
}

// ---------------------------------------------------------------- input

fn make_lparam(x: i32, y: i32) -> LPARAM {
    (((y as u32 & 0xffff) << 16) | (x as u32 & 0xffff)) as i32 as LPARAM
}

/// Deepest visible, enabled child window under a screen point, starting from a top-level window.
/// A group box lies over the fields it frames and lets the mouse through; pressed itself, it tells
/// the dialog about a button nobody has, which has crashed Revit.
pub fn deepest_child_at(top: HWND, sx: i32, sy: i32) -> HWND {
    child_at(top, sx, sy).unwrap_or(top)
}

fn child_at(parent: HWND, sx: i32, sy: i32) -> Option<HWND> {
    // Children under a caption, a menu or a scroll bar of their parent are cut off there.
    if !client_holds(parent, sx, sy) {
        return None;
    }
    let mut h = unsafe { GetWindow(parent, GW_CHILD) };
    while !h.is_null() {
        if takes_mouse(h, sx, sy) {
            // A group box may also own its fields: only its empty places are passed over.
            let inner = child_at(h, sx, sy);
            let style = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32;
            if inner.is_some() || !is_group_box(&class(h), style) {
                return inner.or(Some(h));
            }
        }
        h = unsafe { GetWindow(h, GW_HWNDNEXT) };
    }
    None
}

fn client_holds(h: HWND, sx: i32, sy: i32) -> bool {
    let mut p = POINT { x: sx, y: sy };
    let mut r: RECT = unsafe { std::mem::zeroed() };
    unsafe { ScreenToClient(h, &mut p) != 0 && GetClientRect(h, &mut r) != 0 && PtInRect(&r, p) != 0 }
}

fn takes_mouse(h: HWND, sx: i32, sy: i32) -> bool {
    let r = rect(h);
    if sx < r.left || sx >= r.right || sy < r.top || sy >= r.bottom {
        return false;
    }
    let style = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32;
    let see_through = unsafe { GetWindowLongW(h, GWL_EXSTYLE) } as u32 & WS_EX_TRANSPARENT != 0;
    style & WS_VISIBLE != 0 && style & WS_DISABLED == 0 && !see_through && in_shape(h, sx - r.left, sy - r.top)
}

/// False in the cut-away parts of a window that was given a shape.
fn in_shape(h: HWND, x: i32, y: i32) -> bool {
    unsafe {
        let shape = CreateRectRgn(0, 0, 0, 0);
        let given = GetWindowRgn(h, shape) != 0;
        let inside = !given || PtInRegion(shape, x, y) != 0;
        DeleteObject(shape as _);
        inside
    }
}

fn is_group_box(class: &str, style: u32) -> bool {
    const TYPE: u32 = 0x0F; // BS_TYPEMASK
    const GROUPBOX: u32 = 0x07; // BS_GROUPBOX
    let c = class.to_ascii_lowercase();
    (c == "button" || (c.starts_with("windowsforms") && c.contains(".button."))) && style & TYPE == GROUPBOX
}

/// The window that takes mouse input at a point: the page of an embedded browser (WebView2, as in
/// Revit's Project Browser) when one is there, else the deepest child. The hosting layers around
/// such a page are see-through for the plain hit test, which would stop at the WPF frame.
pub fn target_at(top: HWND, sx: i32, sy: i32) -> HWND {
    let hit = deepest_child_at(top, sx, sy);
    if !class(hit).starts_with("HwndWrapper[") {
        return hit;
    }
    children(hit)
        .into_iter()
        .find(|h| {
            let r = rect(*h);
            sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom && class(*h) == "Chrome_RenderWidgetHostHWND" && shown(*h)
        })
        .unwrap_or(hit)
}

/// Topmost visible top-level window on the desktop containing a screen point.
pub fn top_window_at(d: &Desktop, sx: i32, sy: i32) -> Option<HWND> {
    for h in top_windows(d) {
        if unsafe { IsWindowVisible(h) } == 0 || unsafe { IsIconic(h) } != 0 || is_overlay(&class(h)) {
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
/// A left click on the menus and the title bar of a window, which posted clicks do not reach: they
/// belong to Windows, and its own loop for them asks where the real mouse is. False when the
/// place is none of them.
pub fn press_frame(target: HWND, sx: i32, sy: i32) -> Result<bool> {
    if class(target) == "#32768" {
        return pick_entry(target, sx, sy);
    }
    let hit = unsafe { ask(target, WM_NCHITTEST, 0, make_lparam(sx, sy)) }.unwrap_or(HTCLIENT as usize) as u32;
    let command = match title_button(target, hit, sx, sy)? {
        HTMENU => return open_menu(target, sx, sy),
        HTCLOSE => SC_CLOSE,
        HTMINBUTTON => SC_MINIMIZE,
        HTMAXBUTTON if unsafe { IsZoomed(target) } != 0 => SC_RESTORE,
        HTMAXBUTTON => SC_MAXIMIZE,
        _ => return Ok(false),
    };
    leave_menus(target);
    unsafe { PostMessageW(target, WM_SYSCOMMAND, command as WPARAM, make_lparam(sx, sy)) };
    Ok(true)
}

/// What lies at a place of the window's frame. The answer to WM_NCHITTEST counts with the narrow
/// buttons of older Windows, and takes Maximize as it is drawn today for Minimize.
fn title_button(h: HWND, hit: u32, sx: i32, sy: i32) -> Result<u32> {
    // A program that draws its title bar into its own area answers for itself.
    if !matches!(hit, HTCAPTION | HTMINBUTTON | HTMAXBUTTON | HTHELP | HTCLOSE | HTTOP | HTTOPRIGHT) || client_holds(h, sx, sy) {
        return Ok(hit);
    }
    let mut t: TITLEBARINFOEX = unsafe { std::mem::zeroed() };
    t.cbSize = std::mem::size_of::<TITLEBARINFOEX>() as u32;
    unsafe { ask(h, WM_GETTITLEBARINFOEX, 0, &mut t as *mut _ as LPARAM) };
    let buttons = [(2, HTMINBUTTON), (3, HTMAXBUTTON), (4, HTHELP), (5, HTCLOSE)];
    if buttons.iter().all(|(i, _)| t.rgrect[*i].right <= t.rgrect[*i].left) {
        return Ok(hit);
    }
    let holds = |x: i32, y: i32| buttons.iter().find(|(i, _)| x >= t.rgrect[*i].left && x < t.rgrect[*i].right && y >= t.rgrect[*i].top && y < t.rgrect[*i].bottom);
    // A program that knows nothing of display scaling answers in its own, smaller pixels.
    let (r, s) = (rect(h), drawn_scale(h));
    let its_own = s < 1.0 && f64::from(t.rcTitleBar.right - r.left) <= f64::from(r.right - r.left) * s + 2.0;
    let (x, y) = if its_own { (r.left + (f64::from(sx - r.left) * s) as i32, r.top + (f64::from(sy - r.top) * s) as i32) } else { (sx, sy) };
    match holds(x, y) {
        // Off, or not there.
        Some((i, _)) if t.rgstate[*i] & 0x8001 != 0 => bail!("that button of the title bar is switched off, so nothing was pressed"),
        Some((_, button)) => Ok(*button),
        None => Ok(HTCAPTION),
    }
}

/// Where an entry of a menu is; see entry_at.
pub fn entry_area(h: HWND, part: OBJECT_IDENTIFIER, i: i32) -> Option<RECT> {
    let mut b: MENUBARINFO = unsafe { std::mem::zeroed() };
    b.cbSize = std::mem::size_of::<MENUBARINFO>() as u32;
    (unsafe { GetMenuBarInfo(h, part, i + 1, &mut b) } != 0).then_some(b.rcBar)
}

/// The entry of a menu at a place on the screen; the menu is the bar of its window (OBJID_MENU) or
/// the window itself (OBJID_CLIENT).
fn entry_at(h: HWND, menu: HMENU, part: OBJECT_IDENTIFIER, (sx, sy): (i32, i32)) -> Result<Option<i32>> {
    let holds = |a: RECT| sx >= a.left && sx < a.right && sy >= a.top && sy < a.bottom;
    let Some(i) = (0..unsafe { GetMenuItemCount(menu) }).find(|i| entry_area(h, part, *i).is_some_and(holds)) else { return Ok(None) };
    let state = unsafe { GetMenuState(menu, i as u32, MF_BYPOSITION) };
    if state & (MF_GRAYED | MF_DISABLED) != 0 {
        bail!("this entry of the menu is greyed out, so nothing was pressed");
    }
    if state & MF_SEPARATOR != 0 && unsafe { GetSubMenu(menu, i) }.is_null() {
        bail!("there is only a line of the menu at this place, so nothing was pressed");
    }
    Ok(Some(i))
}

/// Wait until the window's program has a menu open, or none; false when it did not come to that.
fn menu_is(h: HWND, open: bool, ms: u64) -> bool {
    let t0 = Instant::now();
    while in_menu(h) != open && t0.elapsed() < Duration::from_millis(ms) {
        std::thread::sleep(Duration::from_millis(20));
    }
    in_menu(h) == open
}

/// Close the menus of a window: one Esc takes only the last of them, or leaves the bar waiting.
fn leave_menus(h: HWND) {
    for _ in 0..5 {
        if !in_menu(h) {
            break;
        }
        menu_key(h, VK_ESCAPE);
        menu_is(h, false, 200);
    }
}

fn menu_key(h: HWND, key: VIRTUAL_KEY) {
    unsafe {
        PostMessageW(h, WM_KEYDOWN, key as WPARAM, 1);
        PostMessageW(h, WM_KEYUP, key as WPARAM, 0xC000_0001u32 as i32 as LPARAM);
    }
}

pub fn in_menu(h: HWND) -> bool {
    input_of(h).is_some_and(|gi| gi.flags & GUI_INMENUMODE != 0)
}

/// What the thread of a window does with the mouse and the keyboard.
fn input_of(h: HWND) -> Option<GUITHREADINFO> {
    let mut gi: GUITHREADINFO = unsafe { std::mem::zeroed() };
    gi.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    (unsafe { GetGUIThreadInfo(window_pid(h).1, &mut gi) } != 0).then_some(gi)
}

/// Wait until the thread of a window has taken every message posted to it so far, and the letters
/// that it made of the keys among them. An answer to a sent message does not tell, as those are taken
/// first. So a posted one follows the others, which turns a flag that nothing looks at, and another
/// one, behind the letters, turns it back. One of a call that ran out of time may still be waiting
/// and turn it too early, once, so there is a third.
fn caught_up(h: HWND, wait: Duration) -> bool {
    let (t0, thread) = (Instant::now(), window_pid(h).1);
    let flag = |w| unsafe { ask(w, WM_QUERYUISTATE, 0, 0) }.map(|s| s as u32 & UISF_ACTIVE != 0);
    let to = |on: bool| (UISF_ACTIVE << 16 | if on { UIS_SET } else { UIS_CLEAR }) as WPARAM;
    // Any window of the thread will do that keeps the flag; those of WPF do not, and others may not.
    // It is turned back, as an old message may wait here too.
    let keeps = |w: &HWND| {
        let send = |on| unsafe { ask(*w, WM_UPDATEUISTATE, to(on), 0) };
        window_pid(*w).1 == thread
            && children(*w).is_empty()
            && flag(*w).is_some_and(|on| {
                send(!on);
                let kept = flag(*w) == Some(!on);
                send(on);
                kept
            })
    };
    let turns = |w| {
        let Some(on) = flag(w) else { return false };
        unsafe { PostMessageW(w, WM_UPDATEUISTATE, to(!on), 0) };
        while flag(w) == Some(on) {
            if t0.elapsed() > wait {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // One that has closed meanwhile tells nothing.
        is_window(w)
    };
    while t0.elapsed() <= wait {
        let Some(w) = std::iter::once(h).chain(children(h)).take_while(|_| t0.elapsed() <= wait).find(keeps) else { return false };
        if (0..3).all(|_| turns(w)) {
            return true;
        }
    }
    false
}

/// The keys of a window, for one process at a time: a menu that a search holds open would take the
/// letters that another one posts. It is a named object, so it ends with its process.
pub struct Turn(isize);

impl Turn {
    /// None when another has it for all of the wait, or when a menu that a search left open there
    /// does not close.
    pub fn take(h: HWND, wait: Duration) -> Option<Turn> {
        let (name, t0) = (wide(&format!("Local\\agentws-keys-{}", h as isize)), Instant::now());
        let turn = loop {
            let mutex = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
            if mutex.is_null() {
                return None;
            }
            let theirs = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            let turn = Turn(mutex as isize);
            if !theirs {
                break turn;
            }
            drop(turn);
            if t0.elapsed() >= wait {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if search_menu(h) {
            // Behind the message that opens the menu, if that has not been taken yet.
            unsafe { PostMessageW(h, WM_CANCELMODE, 0, 0) };
            if !caught_up(h, Duration::from_secs(2)) || in_menu(h) {
                return None;
            }
            unsafe { RemovePropW(h, SEARCH_MENU) };
        }
        Some(turn)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0 as HANDLE) };
    }
}

/// Marks a window whose system menu a search has opened, or is about to. The mark is on the window,
/// so it outlives a process that was ended before it closed the menu.
const SEARCH_MENU: *const u16 = windows_sys::w!("AgentWorkspaceSearchMenu");

/// Whether a menu of this window may be one that a search opened. Never one that a step opened.
pub fn search_menu(h: HWND) -> bool {
    !unsafe { GetPropW(h, SEARCH_MENU) }.is_null()
}

/// Close the menus that a search left open when its process was ended. Returns the title of a window
/// whose menu stays open: that would take what is sent next.
pub fn close_left_menus(d: &Desktop) -> Option<String> {
    let left = top_windows(d).into_iter().filter(|h| search_menu(*h) && Turn::take(*h, Duration::ZERO).is_none());
    left.filter(|h| search_menu(*h) && in_menu(*h)).last().map(title)
}

/// The system menu of a window, open until this is dropped. When it does not close then, the window
/// keeps its mark (see search_menu).
///
/// Revit does idle work after every message of its main window, and each call of UI Automation into
/// WPF is a message: a search made of thousands of them took 20 seconds in a sample project, and
/// minutes in others. While a menu is open Windows takes the messages, without that work, and the
/// same search takes one or two seconds. The selection, the running command and the focus stay.
/// Keys would go to the menu, so nothing else may be sent meanwhile.
pub struct SystemMenu {
    window: isize,
    opened: bool,
    _turn: Turn,
}

impl SystemMenu {
    /// None when the window has none, or is in the middle of something that a menu would end: a
    /// drag, an open list, another menu. Also when it has not taken all its keys yet: the menu would
    /// get the rest, and its letters move, size and close the window.
    pub fn open(h: HWND) -> Option<SystemMenu> {
        let turn = Turn::take(h, Duration::from_secs(1))?;
        let has_mouse = |who: HWND| input_of(h).is_some_and(|gi| gi.hwndCapture == who && gi.flags & (GUI_INMENUMODE | GUI_INMOVESIZE) == 0);
        let nobody = std::ptr::null_mut();
        let fit = || enabled(h) && unsafe { GetWindowLongW(h, GWL_STYLE) } as u32 & WS_SYSMENU != 0;
        if !fit() || !caught_up(h, Duration::from_secs(3)) {
            return None;
        }
        // After a list of WPF is closed with a key, its main window keeps the mouse, and no menu opens.
        let mut popups: Vec<HWND> = vec![];
        unsafe { EnumThreadWindows(window_pid(h).1, Some(collect), &mut popups as *mut _ as LPARAM) };
        if has_mouse(h) && !popups.into_iter().any(|p| shown(p) && is_popup(p)) {
            unsafe { PostMessageW(h, WM_CANCELMODE, 0, 0) };
            let t0 = Instant::now();
            while !has_mouse(nobody) && t0.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // The keys may have opened a dialog.
        if !has_mouse(nobody) || !fit() || unsafe { SetPropW(h, SEARCH_MENU, 1 as HANDLE) } == 0 {
            return None;
        }
        unsafe { PostMessageW(h, WM_SYSCOMMAND, SC_KEYMENU as WPARAM, ' ' as LPARAM) };
        let mut menu = SystemMenu { window: h as isize, opened: false, _turn: turn };
        menu.opened = menu_is(h, true, 3000);
        menu.opened.then_some(menu)
    }
}

#[cfg(test)]
impl SystemMenu {
    /// As when the process of the search is ended.
    pub fn leave_open(self) {
        unsafe { CloseHandle(std::mem::ManuallyDrop::new(self)._turn.0 as HANDLE) };
    }
}

impl Drop for SystemMenu {
    fn drop(&mut self) {
        let h = self.window as HWND;
        unsafe { PostMessageW(h, WM_CANCELMODE, 0, 0) };
        // One that did not open in time may still do so.
        if (self.opened || caught_up(h, Duration::from_secs(2))) && menu_is(h, false, 2000) {
            unsafe { RemovePropW(h, SEARCH_MENU) };
        }
    }
}

/// Open the menu of a menu bar that lies at this place, as F10 and the arrow keys do.
fn open_menu(h: HWND, sx: i32, sy: i32) -> Result<bool> {
    let bar = unsafe { GetMenu(h) };
    if bar.is_null() {
        return Ok(false);
    }
    let Some(i) = entry_at(h, bar, OBJID_MENU, (sx, sy))? else { return Ok(true) };
    leave_menus(h);
    unsafe { PostMessageW(h, WM_SYSCOMMAND, SC_KEYMENU as WPARAM, 0) };
    if !menu_is(h, true, 2000) {
        bail!("the menu did not open; open it with its Alt key instead, such as key alt+f");
    }
    let on = if unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 } & WS_EX_LAYOUTRTL != 0 { VK_LEFT } else { VK_RIGHT };
    for _ in 0..i {
        menu_key(h, on);
    }
    menu_key(h, if unsafe { GetSubMenu(bar, i) }.is_null() { VK_RETURN } else { VK_DOWN });
    std::thread::sleep(Duration::from_millis(150));
    Ok(true)
}

/// The open menu that hangs from this one, or from one that does.
fn menu_over(popup: HWND) -> Option<HWND> {
    let mut h = popup;
    loop {
        h = unsafe { GetWindow(h, GW_HWNDPREV) };
        if h.is_null() {
            return None;
        }
        if class(h) == "#32768" && unsafe { IsWindowVisible(h) } != 0 && window_pid(h) == window_pid(popup) {
            return Some(h);
        }
    }
}

/// Press the entry of an open menu at this place. One with a menu of its own opens that.
fn pick_entry(popup: HWND, sx: i32, sy: i32) -> Result<bool> {
    const MN_GETHMENU: u32 = 0x01E1;
    const MN_SELECTITEM: u32 = 0x01E5;
    let menu = unsafe { ask(popup, MN_GETHMENU, 0, 0) }.unwrap_or(0) as HMENU;
    if menu.is_null() {
        return Ok(false);
    }
    let Some(i) = entry_at(popup, menu, OBJID_CLIENT, (sx, sy))? else { bail!("there is no entry of the menu at this place, so nothing was pressed") };
    // The keys go to the last menu that is open, so one that hangs from this menu has to go first.
    for _ in 0..5 {
        let Some(last) = menu_over(popup) else { break };
        menu_key(popup, VK_ESCAPE);
        let t0 = Instant::now();
        while is_window(last) && unsafe { IsWindowVisible(last) } != 0 && t0.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    unsafe { ask(popup, MN_SELECTITEM, i as WPARAM, 0) };
    if menu_over(popup).is_some() || unsafe { GetMenuState(menu, i as u32, MF_BYPOSITION) } & MF_HILITE == 0 {
        bail!("the menu did not take the entry at this place, so nothing was pressed; open the menu again and take a screenshot");
    }
    menu_key(popup, VK_RETURN);
    std::thread::sleep(Duration::from_millis(100));
    Ok(true)
}

pub fn post_click(d: &Desktop, sx: i32, sy: i32, button: Button, count: u32) -> Result<HWND> {
    let top = top_window_at(d, sx, sy).ok_or_else(|| anyhow!("no window at {sx},{sy} in the workspace"))?;
    let target = target_at(top, sx, sy);
    if matches!(button, Button::Left) && count <= 1 && press_frame(target, sx, sy)? {
        return Ok(target);
    }
    let mut p = POINT { x: sx, y: sy };
    unsafe { ScreenToClient(target, &mut p) };
    let lp = make_lparam(p.x, p.y);
    let (down, up, dbl, mk) = match button {
        Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON),
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, MK_MBUTTON),
    };
    unsafe {
        let hit = ask(target, WM_NCHITTEST, 0, make_lparam(sx, sy)).unwrap_or(HTCLIENT as usize) as isize;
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
    let target = target_at(top, sx, sy);
    let mut p = POINT { x: sx, y: sy };
    unsafe { ScreenToClient(target, &mut p) };
    unsafe { PostMessageW(target, WM_MOUSEMOVE, 0, make_lparam(p.x, p.y)) };
    Ok(())
}

/// The key state a thread's windows read with GetKeyState, changed for as long as this lives.
/// Dropping it puts the old state back and detaches, also when the thread panics.
struct KeyState {
    me: u32,
    tid: u32,
    saved: [u8; 256],
}

impl KeyState {
    fn hold(h: HWND, keys: &[u16]) -> Option<KeyState> {
        let (_, tid) = window_pid(h);
        unsafe {
            let me = GetCurrentThreadId();
            if AttachThreadInput(me, tid, 1) == 0 {
                return None;
            }
            let mut k = KeyState { me, tid, saved: [0u8; 256] };
            GetKeyboardState(k.saved.as_mut_ptr());
            let mut st = k.saved;
            for &v in keys {
                st[v as usize] |= 0x80;
            }
            SetKeyboardState(st.as_ptr());
            Some(k)
        }
    }
}

impl Drop for KeyState {
    fn drop(&mut self) {
        unsafe {
            SetKeyboardState(self.saved.as_ptr());
            AttachThreadInput(self.me, self.tid, 0);
        }
    }
}

/// Give the app time to work through n posted messages: it answers a sent message only when it
/// is back at its queue, where it also takes the next posted one. Ends early on a hung app.
fn settle(h: HWND, n: u32) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(4);
    for _ in 0..n {
        if std::time::Instant::now() > until || unsafe { ask(h, WM_NULL, 0, 0) }.is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Drag with the left button. Returns the top window and the control that took it.
pub fn post_drag(d: &Desktop, from: (i32, i32), to: (i32, i32), steps: u32) -> Result<(isize, isize)> {
    let top = top_window_at(d, from.0, from.1).ok_or_else(|| anyhow!("no window at {},{}", from.0, from.1))?;
    let target = target_at(top, from.0, from.1);
    let client = |sx: i32, sy: i32| {
        let mut p = POINT { x: sx, y: sy };
        unsafe { ScreenToClient(target, &mut p) };
        make_lparam(p.x, p.y)
    };
    let pause = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
    let post = |msg: u32, held: u32, at: (i32, i32)| unsafe { PostMessageW(target, msg, held as WPARAM, client(at.0, at.1)) };
    post(WM_MOUSEMOVE, 0, from);
    settle(target, 3);
    // Drawing apps ask GetKeyState whether the button is still down, so the shared key state says
    // so while they handle the moves, which arrive at a hand's pace instead of in one burst.
    let held = KeyState::hold(target, &[VK_LBUTTON]);
    post(WM_LBUTTONDOWN, MK_LBUTTON, from);
    pause(120);
    let n = steps.clamp(1, 200) as i32;
    for i in 1..=n {
        post(WM_MOUSEMOVE, MK_LBUTTON, (from.0 + (to.0 - from.0) * i / n, from.1 + (to.1 - from.1) * i / n));
        pause(12);
    }
    pause(60);
    settle(target, n as u32 + 2);
    drop(held);
    post(WM_LBUTTONUP, 0, to);
    settle(target, 3);
    Ok((top as isize, target as isize))
}

/// Wheel clicks at a point; positive scrolls up (or right when horizontal).
pub fn post_scroll(d: &Desktop, sx: i32, sy: i32, clicks: i32, horizontal: bool) -> Result<()> {
    let top = top_window_at(d, sx, sy).ok_or_else(|| anyhow!("no window at {sx},{sy}"))?;
    let target = target_at(top, sx, sy);
    let msg = if horizontal { WM_MOUSEHWHEEL } else { WM_MOUSEWHEEL };
    // One message per notch, as a real wheel sends: web panels move one step per message however
    // large its delta is.
    let delta = (120 * clicks.signum()) as i16 as u16 as usize;
    for _ in 0..clicks.unsigned_abs() {
        unsafe { PostMessageW(target, msg, delta << 16, make_lparam(sx, sy)) };
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    Ok(())
}

/// The control that has keyboard focus in a window's thread, or the window itself.
pub fn focus_of(h: HWND) -> HWND {
    focused(h).unwrap_or(h)
}

/// The control that has keyboard focus in a window's thread, if one has it.
pub fn focused(h: HWND) -> Option<HWND> {
    input_of(h).map(|gi| gi.hwndFocus).filter(|f| !f.is_null())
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
    if !answers(h) {
        return false;
    }
    let (_, ttid) = window_pid(h);
    let me = unsafe { GetCurrentThreadId() };
    unsafe {
        let attached = AttachThreadInput(me, ttid, 1) != 0;
        // No focus before is a null answer too, and only the error tells the two apart.
        SetLastError(0);
        let prev = SetFocus(h);
        let ok = !prev.is_null() || GetLastError() == 0;
        if attached {
            AttachThreadInput(me, ttid, 0);
        }
        ok
    }
}

/// True while the program shows a text caret in this window: letters sent there become text.
pub fn has_caret(h: HWND) -> bool {
    unsafe {
        let mut g: GUITHREADINFO = std::mem::zeroed();
        g.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        GetGUIThreadInfo(GetWindowThreadProcessId(h, null_mut()), &mut g) != 0 && g.hwndCaret == h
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
        ask(root_of(h), WM_ACTIVATE, WA_ACTIVE as WPARAM, 0);
        PostMessageW(h, 0x00F5, 0, 0) != 0 // BM_CLICK
    }
}

/// Give a top-level window activation and focus without touching the user's desktop.
pub fn activate(h: HWND) {
    unsafe {
        if ask(h, WM_ACTIVATE, WA_ACTIVE as WPARAM, 0).is_some() {
            ask(h, WM_SETFOCUS, 0, 0);
        }
    }
}

pub fn post_chars(target: HWND, text: &str) {
    for ch in chars_of(text) {
        unsafe { PostMessageW(target, WM_CHAR, ch as WPARAM, 1) };
    }
}

/// What a keyboard would send for a text: a line break is one Enter, \r\n too.
fn chars_of(text: &str) -> Vec<u16> {
    text.replace("\r\n", "\n").encode_utf16().map(|u| if u == b'\n' as u16 { 13 } else { u }).collect()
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
    let alt = mods.contains(&VK_MENU);
    let mut down = mods.to_vec();
    for &m in mods {
        match m {
            VK_CONTROL => down.push(VK_LCONTROL),
            VK_SHIFT => down.push(VK_LSHIFT),
            VK_MENU => down.push(VK_LMENU),
            _ => {}
        }
    }
    let held = if mods.is_empty() { None } else { KeyState::hold(target, &down) };
    unsafe {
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
    }
    if held.is_some() {
        // long enough for a busy app to read the accelerator while the modifier is still down
        std::thread::sleep(std::time::Duration::from_millis(220));
    }
    drop(held);
    Ok(target)
}

/// Send WM_SETTEXT to a control (exact, no keyboard involved).
pub fn set_text(h: HWND, text: &str) -> bool {
    let w = wide(text);
    unsafe { ask(h, WM_SETTEXT, 0, w.as_ptr() as LPARAM).unwrap_or(0) != 0 }
}

/// Put text in an edit box the way a user does: select all, replace. WM_SETTEXT alone shows the
/// text, but a dialog that listens for edits keeps the old value; Revit's Save As then saved
/// under the name before.
pub fn enter_text(h: HWND, text: &str) -> bool {
    if class(h).to_ascii_lowercase().contains("edit") {
        const ES_PASSWORD_STYLE: i32 = 0x20;
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        let w = wide(&text);
        let before = get_text(h);
        let sent = unsafe {
            ask(h, 0x00B1, 0, -1).is_some() // EM_SETSEL
                && ask(h, 0x00C2, 1, w.as_ptr() as LPARAM).is_some() // EM_REPLACESEL
        };
        // A password box does not tell its text, and a box may change what it is given (capitals,
        // a limit). Only a box that kept its old text gets WM_SETTEXT after this.
        let hidden = unsafe { GetWindowLongW(h, GWL_STYLE) } & ES_PASSWORD_STYLE != 0;
        let now = get_text(h);
        if sent && (hidden || now == text || now != before) {
            return true;
        }
    }
    set_text(h, text)
}

pub fn get_text(h: HWND) -> String {
    unsafe {
        let n = ask(h, WM_GETTEXTLENGTH, 0, 0).unwrap_or(0);
        let mut buf = vec![0u16; n + 1];
        let got = ask(h, WM_GETTEXT, (n + 1) as WPARAM, buf.as_mut_ptr() as LPARAM).unwrap_or(0);
        String::from_utf16_lossy(&buf[..got.min(n)])
    }
}

// ---------------------------------------------------------------- captured runs

/// A job with no name, for one run (nested inside the workspace job).
pub fn create_anon_job() -> Result<Job> {
    let h = unsafe { CreateJobObjectW(null(), null()) };
    if h.is_null() {
        bail!("CreateJobObjectW failed: error {}", last_error());
    }
    Ok(Job(h))
}

pub struct Proc {
    pub pid: u32,
    pub handle: HANDLE,
    /// The run's own job (nested in the workspace job): ends the whole process tree on timeout.
    pub job: Job,
}
unsafe impl Send for Proc {}
impl Drop for Proc {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

fn inheritable_file(path: &std::path::Path, write: bool) -> Result<HANDLE> {
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::*;
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
    let w = wide(&path.to_string_lossy());
    let h = unsafe {
        if write {
            CreateFileW(w.as_ptr(), FILE_GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, null_mut())
        } else {
            CreateFileW(w.as_ptr(), FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut())
        }
    };
    if h == INVALID_HANDLE_VALUE {
        bail!("cannot open {}: error {}", path.display(), last_error());
    }
    Ok(h)
}

/// Start a console command on a desktop with stdout and stderr going to files. Only these
/// handles are inherited (PROC_THREAD_ATTRIBUTE_HANDLE_LIST), never the server's own pipes.
pub fn spawn_captured(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job, env: &[(String, String)], out: &std::path::Path, err: &std::path::Path) -> Result<Proc> {
    spawn_logged(desktop_name, command_line, cwd, job, env, out, err, true)
}

/// Start a program (GUI or console) on a desktop with stdout and stderr going to log files, and
/// wait until it is ready for input (as launch does). Its console, if any, stays on that desktop.
pub fn launch_logged(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job, env: &[(String, String)], out: &std::path::Path, err: &std::path::Path) -> Result<Proc> {
    let p = spawn_logged(desktop_name, command_line, cwd, job, env, out, err, false)?;
    unsafe { WaitForInputIdle(p.handle, 5000) };
    Ok(p)
}

/// Why Windows did not start a program, and what to do about it.
fn start_error(line: &str, cwd: Option<&str>, code: u32) -> String {
    let why = match code {
        2 | 3 => "there is no such program. Give its full path; workspace_run_app with where.exe finds one that is on PATH".to_string(),
        5 => "Windows does not allow it (access denied)".to_string(),
        193 | 216 => "this is no program that Windows can run here. To open a document, start its program and give the file in args".to_string(),
        267 => format!("cwd is not a folder: {}", cwd.unwrap_or("")),
        740 => "it needs administrator rights, which nothing in the workspace has. Tell the user; do not look for a way round it".to_string(),
        _ => "Windows did not start it".to_string(),
    };
    format!("{line} did not start: {why} (error {code})")
}

#[allow(clippy::too_many_arguments)]
fn spawn_logged(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job, env: &[(String, String)], out: &std::path::Path, err: &std::path::Path, no_window: bool) -> Result<Proc> {
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    let hout = inheritable_file(out, true)?;
    let herr = inheritable_file(err, true)?;
    let hin = inheritable_file(std::path::Path::new("NUL"), false)?;
    let close_all = || unsafe {
        CloseHandle(hout);
        CloseHandle(herr);
        CloseHandle(hin);
    };
    let handles = [hin, hout, herr];
    let mut size = 0usize;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    let mut attr_buf = vec![0u8; size];
    let attrs = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) } == 0 {
        close_all();
        bail!("InitializeProcThreadAttributeList failed: error {}", last_error());
    }
    if unsafe { UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles.as_ptr() as *const c_void, std::mem::size_of_val(&handles), null_mut(), null()) } == 0 {
        unsafe { DeleteProcThreadAttributeList(attrs) };
        close_all();
        bail!("UpdateProcThreadAttribute failed: error {}", last_error());
    }
    let mut desk = wide(&format!("WinSta0\\{desktop_name}"));
    let mut cmd = wide(command_line);
    let cwd_w = cwd.map(wide);
    let block = env_block(env);
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.lpDesktop = desk.as_mut_ptr();
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    si.StartupInfo.wShowWindow = SW_SHOWNORMAL as u16;
    si.StartupInfo.hStdInput = hin;
    si.StartupInfo.hStdOutput = hout;
    si.StartupInfo.hStdError = herr;
    si.lpAttributeList = attrs;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | if no_window { CREATE_NO_WINDOW } else { 0 } | EXTENDED_STARTUPINFO_PRESENT,
            block.as_ref().map(|e| e.as_ptr() as *const c_void).unwrap_or(null()),
            cwd_w.as_ref().map(|w| w.as_ptr()).unwrap_or(null()),
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        )
    };
    let e = last_error();
    unsafe { DeleteProcThreadAttributeList(attrs) };
    close_all();
    if ok == 0 {
        bail!("{}", start_error(command_line, cwd, e));
    }
    let run_job = match create_anon_job() {
        Ok(j) => j,
        Err(e) => {
            unsafe {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
            }
            return Err(e);
        }
    };
    unsafe {
        if AssignProcessToJobObject(job.0, pi.hProcess) == 0 || AssignProcessToJobObject(run_job.0, pi.hProcess) == 0 {
            let e = last_error();
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            bail!("{command_line} was started and ended at once: it cannot be kept inside the workspace (error {e}). Store programs run outside it; use the classic program");
        }
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
    }
    Ok(Proc { pid: pi.dwProcessId, handle: pi.hProcess, job: run_job })
}

/// Wait for a process; Some(exit code) when it ended within ms.
pub fn wait_exit(p: &Proc, ms: u64) -> Option<u32> {
    let r = unsafe { WaitForSingleObject(p.handle, ms.min(u32::MAX as u64 - 1) as u32) };
    if r != WAIT_OBJECT_0 {
        return None;
    }
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(p.handle, &mut code) };
    Some(code)
}

/// Console output as text: UTF-8 when it is, else the OEM code page console programs write.
pub fn decode_console(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => return s.to_string(),
        // Only cut off inside its last letter, as when the program is still writing. Without
        // another letter outside ASCII before it, it may as well be one of the code page.
        Err(e) if e.error_len().is_none() && !bytes[..e.valid_up_to()].is_ascii() => return String::from_utf8_lossy(bytes).to_string(),
        Err(_) => {}
    }
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};
    unsafe {
        let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), bytes.len() as i32, null_mut(), 0);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        let mut buf = vec![0u16; n as usize];
        MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), bytes.len() as i32, buf.as_mut_ptr(), n);
        String::from_utf16_lossy(&buf)
    }
}

// ---------------------------------------------------------------- window state

/// Put a window on top of the workspace's stacking order without activating it.
pub fn raise(h: HWND) -> bool {
    let stack = |after: HWND| place(h, after, (0, 0, 0, 0), SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
    let ok = stack(HWND_TOP);
    // Windows says yes and leaves it under the window of the program that has the foreground. To
    // pin it above all others and let go again is not refused.
    let pinned = unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0 };
    if ok && !pinned && covered(h) {
        return stack(HWND_TOPMOST) && stack(HWND_NOTOPMOST);
    }
    ok
}

/// Whether a window of another program lies above it. Its own dialogs and menus may, and so may a
/// window that stays on top of all.
fn covered(h: HWND) -> bool {
    let pid = window_pid(h).0;
    let mut above = unsafe { GetWindow(h, GW_HWNDPREV) };
    while !above.is_null() {
        let style = unsafe { GetWindowLongW(above, GWL_EXSTYLE) as u32 };
        if unsafe { IsWindowVisible(above) } != 0 && style & WS_EX_TOPMOST == 0 && window_pid(above).0 != pid {
            return true;
        }
        above = unsafe { GetWindow(above, GW_HWNDPREV) };
    }
    false
}

pub fn minimize(h: HWND) -> bool {
    unsafe { ShowWindowAsync(h, SW_SHOWMINNOACTIVE) != 0 || IsIconic(h) != 0 }
}

/// Show a minimized or hidden window again (restored, on top).
pub fn restore(h: HWND) -> bool {
    unsafe {
        let ok = if IsIconic(h) != 0 { ShowWindowAsync(h, SW_RESTORE) } else { ShowWindowAsync(h, SW_SHOWNA) };
        std::thread::sleep(std::time::Duration::from_millis(60));
        raise(h);
        ok != 0 || IsWindowVisible(h) != 0
    }
}

/// The window that is active for its thread, and the focused control, for a top-level window.
pub fn thread_active(h: HWND) -> Option<(HWND, HWND)> {
    let (_, tid) = window_pid(h);
    let mut gi: GUITHREADINFO = unsafe { std::mem::zeroed() };
    gi.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    if unsafe { GetGUIThreadInfo(tid, &mut gi) } == 0 || gi.hwndActive.is_null() {
        return None;
    }
    Some((gi.hwndActive, gi.hwndFocus))
}

/// Insert text at the caret of an Edit or RichEdit control (EM_REPLACESEL, undoable). False when
/// its program did not take it.
pub fn replace_sel(h: HWND, text: &str) -> bool {
    let w = wide(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
    unsafe { ask(h, 0x00C2, 1, w.as_ptr() as LPARAM) }.is_some() // EM_REPLACESEL
}

/// Wait for a process by pid. Ok(Some(code)) when it ended within ms, Ok(None) on timeout.
pub fn wait_pid(pid: u32, ms: u64) -> Result<Option<u32>> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    unsafe {
        let h = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            bail!("process {pid} is gone or not accessible");
        }
        let r = WaitForSingleObject(h, ms.min(u32::MAX as u64 - 1) as u32);
        let mut code = 0u32;
        let done = r == WAIT_OBJECT_0 && GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        Ok(if done { Some(code) } else { None })
    }
}

// ---------------------------------------------------------------- pseudo consoles

/// A program running in a Windows pseudo console (ConPTY): no window, input and output are pipes.
pub struct Pty {
    pub pid: u32,
    pub process: HANDLE,
    pub hpc: windows_sys::Win32::System::Console::HPCON,
    /// Write end: bytes typed into the console.
    pub input: HANDLE,
    /// Read end: the console's output as VT sequences.
    pub output: HANDLE,
    closed: std::sync::atomic::AtomicBool,
}
unsafe impl Send for Pty {}
unsafe impl Sync for Pty {}

impl Pty {
    /// Close the pseudo console (ends conhost; the output pipe then reaches EOF) and the input
    /// pipe. Safe to call more than once.
    pub fn close_console(&self) {
        if !self.closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            unsafe {
                windows_sys::Win32::System::Console::ClosePseudoConsole(self.hpc);
                CloseHandle(self.input);
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.close_console();
        unsafe {
            CloseHandle(self.output);
            CloseHandle(self.process);
        }
    }
}

/// Start a command in a new pseudo console of cols x rows on a desktop, inside a job.
#[allow(clippy::too_many_arguments)]
pub fn spawn_pty(desktop_name: &str, command_line: &str, cwd: Option<&str>, job: &Job, env: &[(String, String)], cols: i16, rows: i16) -> Result<Pty> {
    use windows_sys::Win32::System::Console::{CreatePseudoConsole, ClosePseudoConsole, COORD, HPCON};
    use windows_sys::Win32::System::Pipes::CreatePipe;
    const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
    let (mut in_r, mut in_w, mut out_r, mut out_w): (HANDLE, HANDLE, HANDLE, HANDLE) = (null_mut(), null_mut(), null_mut(), null_mut());
    unsafe {
        if CreatePipe(&mut in_r, &mut in_w, null(), 0) == 0 || CreatePipe(&mut out_r, &mut out_w, null(), 0) == 0 {
            bail!("CreatePipe failed: error {}", last_error());
        }
    }
    let mut hpc: HPCON = 0;
    let hr = unsafe { CreatePseudoConsole(COORD { X: cols, Y: rows }, in_r, out_w, 0, &mut hpc) };
    unsafe {
        CloseHandle(in_r);
        CloseHandle(out_w);
    }
    if hr < 0 {
        unsafe {
            CloseHandle(in_w);
            CloseHandle(out_r);
        }
        bail!("CreatePseudoConsole failed: HRESULT {hr:#x}");
    }
    let fail = |msg: String| -> anyhow::Error {
        unsafe {
            ClosePseudoConsole(hpc);
            CloseHandle(in_w);
            CloseHandle(out_r);
        }
        anyhow!(msg)
    };
    let mut size = 0usize;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    let mut attr_buf = vec![0u8; size];
    let attrs = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) } == 0 {
        return Err(fail(format!("InitializeProcThreadAttributeList failed: error {}", last_error())));
    }
    if unsafe { UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, hpc as *const c_void, std::mem::size_of::<HPCON>(), null_mut(), null()) } == 0 {
        unsafe { DeleteProcThreadAttributeList(attrs) };
        return Err(fail(format!("UpdateProcThreadAttribute failed: error {}", last_error())));
    }
    let mut desk = wide(&format!("WinSta0\\{desktop_name}"));
    let mut cmd = wide(command_line);
    let cwd_w = cwd.map(wide);
    let block = env_block(env);
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.lpDesktop = desk.as_mut_ptr();
    // Null std handles: the child must use the pseudo console, never this process's handles.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.lpAttributeList = attrs;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            block.as_ref().map(|e| e.as_ptr() as *const c_void).unwrap_or(null()),
            cwd_w.as_ref().map(|w| w.as_ptr()).unwrap_or(null()),
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        )
    };
    let e = last_error();
    unsafe { DeleteProcThreadAttributeList(attrs) };
    if ok == 0 {
        return Err(fail(start_error(command_line, cwd, e)));
    }
    unsafe {
        if AssignProcessToJobObject(job.0, pi.hProcess) == 0 {
            let e = last_error();
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return Err(fail(format!("AssignProcessToJobObject failed: error {e}")));
        }
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
    }
    Ok(Pty { pid: pi.dwProcessId, process: pi.hProcess, hpc, input: in_w, output: out_r, closed: std::sync::atomic::AtomicBool::new(false) })
}

/// Exit code of a process handle, None while it runs.
pub fn exit_code(h: HANDLE) -> Option<u32> {
    let mut code = 0u32;
    if unsafe { GetExitCodeProcess(h, &mut code) } != 0 && code != STILL_ACTIVE as u32 {
        Some(code)
    } else {
        None
    }
}

pub fn write_handle(h: HANDLE, bytes: &[u8]) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    let mut done = 0usize;
    while done < bytes.len() {
        let mut n = 0u32;
        if unsafe { WriteFile(h, bytes[done..].as_ptr(), (bytes.len() - done) as u32, &mut n, null_mut()) } == 0 {
            bail!("write to the terminal failed: error {}", last_error());
        }
        done += n as usize;
    }
    Ok(())
}

/// Blocking read; Ok(0) or Err when the pipe closed.
pub fn read_handle(h: HANDLE, buf: &mut [u8]) -> Result<usize> {
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    let mut n = 0u32;
    if unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) } == 0 {
        bail!("read failed: error {}", last_error());
    }
    Ok(n as usize)
}

/// Wait for a process handle to be signalled (the process ended).
pub fn wait_handle(h: HANDLE) {
    unsafe { WaitForSingleObject(h, u32::MAX) };
}

/// The selection of an Edit control (UTF-16 indexes), read from EM_GETSEL's return value;
/// None when the control is longer than that value can tell (65535 characters).
pub fn edit_selection(h: HWND) -> Result<Option<(usize, usize)>> {
    let r = unsafe { ask(h, 0x00B0, 0, 0) }.ok_or_else(no_answer)?; // EM_GETSEL
    let (a, b) = (r & 0xffff, (r >> 16) & 0xffff);
    let len = unsafe { ask(h, WM_GETTEXTLENGTH, 0, 0) }.ok_or_else(no_answer)?;
    Ok((len < 0xffff).then_some((a.min(b), a.max(b))))
}

fn no_answer() -> anyhow::Error {
    anyhow!("the program does not answer")
}

/// A control's text as UTF-16 units (indexes match EM_GETSEL).
pub fn get_text_utf16(h: HWND) -> Result<Vec<u16>> {
    unsafe {
        let n = ask(h, WM_GETTEXTLENGTH, 0, 0).ok_or_else(no_answer)?;
        let mut buf = vec![0u16; n + 1];
        let got = ask(h, WM_GETTEXT, (n + 1) as WPARAM, buf.as_mut_ptr() as LPARAM).ok_or_else(no_answer)?;
        buf.truncate(got.min(n));
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_menu_ends_nothing_that_the_window_is_in_the_middle_of() {
        use crate::testkit::{on_wine, pane, Window, Workspace};
        use std::sync::atomic::{AtomicBool, Ordering};
        if on_wine() {
            return;
        }
        static CAUGHT: AtomicBool = AtomicBool::new(true);
        let ws = Workspace::start("sysmenu");
        let mouse = |h: HWND| {
            CAUGHT.fetch_and(unsafe { SetCapture(h); GetCapture() == h }, Ordering::SeqCst);
        };
        let free = Window::open(&ws.desktop(), "Menus", true);
        // Its thread has the mouse: as in a drag, while a list is open, and after one was closed.
        let drags = Window::with(&ws.desktop(), "Menus", true, move |h| mouse(pane("part", (0, 0), h as isize, true) as HWND));
        let lists = Window::with(&ws.desktop(), "Menus", true, move |h| {
            pane("list", (0, 0), h as isize, false);
            mouse(h);
        });
        let listed = Window::with(&ws.desktop(), "Menus", true, mouse);
        let all = [free.hwnd, drags.hwnd, lists.hwnd, listed.hwnd];
        on_desktop(&ws.desktop(), move || {
            let [free, drags, lists, listed] = all.map(|h| h as HWND);
            let menu = SystemMenu::open(free).expect("no menu");
            assert!(in_menu(free));
            assert!(SystemMenu::open(free).is_none(), "another menu is open");
            assert!(in_menu(free), "and stays open");
            assert!(Turn::take(free, Duration::ZERO).is_none(), "keys would go to the menu");
            drop(menu);
            assert!(!search_menu(free));
            let keys = Turn::take(free, Duration::ZERO).expect("the keys are free again");
            assert!(SystemMenu::open(free).is_none(), "another process sends keys");
            drop(keys);
            assert!(!in_menu(free));
            assert!(CAUGHT.load(Ordering::SeqCst));
            for busy in [drags, lists] {
                assert!(SystemMenu::open(busy).is_none());
                assert!(!input_of(busy).unwrap().hwndCapture.is_null(), "it has lost the mouse");
            }
            assert!(SystemMenu::open(listed).is_some(), "the list is closed");
            unsafe { EnableWindow(free, 0) };
            assert!(SystemMenu::open(free).is_none(), "a dialog holds it");
        })
        .unwrap();
    }

    #[test]
    fn the_menu_of_a_search_gets_no_letter_that_was_typed_before() {
        use crate::testkit::{alone, on_wine, Window, Workspace, TYPED, WPF};
        if on_wine() || !alone("win::tests::the_menu_of_a_search_gets_no_letter_that_was_typed_before") {
            return;
        }
        let ws = Workspace::start("letters");
        let window = Window::open(&ws.desktop(), WPF, true);
        let raw = window.hwnd;
        on_desktop(&ws.desktop(), move || {
            let h = raw as HWND;
            for n in 1..=5 {
                // In an English menu: Move, Size, Close.
                for key in ["m", "s", "c"] {
                    post_key(h, vk(key).unwrap(), &[], 1).unwrap();
                }
                let menu = SystemMenu::open(h).expect("no menu");
                assert_eq!(TYPED.load(std::sync::atomic::Ordering::SeqCst), 3 * n, "the menu got the rest");
                assert!(in_menu(h));
                drop(menu);
                assert!(is_window(h) && !in_menu(h));
            }
        })
        .unwrap();
    }

    #[test]
    fn a_search_after_one_that_ran_out_of_time_waits_for_the_letters_too() {
        use crate::testkit::{alone, on_wine, Window, Workspace, HELD, MENUS, TYPED, WPF};
        use std::sync::atomic::Ordering;
        if on_wine() || !alone("win::tests::a_search_after_one_that_ran_out_of_time_waits_for_the_letters_too") {
            return;
        }
        let ws = Workspace::start("late");
        let window = Window::open(&ws.desktop(), WPF, true);
        let raw = window.hwnd;
        on_desktop(&ws.desktop(), move || {
            let h = raw as HWND;
            HELD.store(true, Ordering::SeqCst);
            assert!(!caught_up(h, Duration::from_millis(500)), "it takes no posted message");
            // The last one is a shortcut that opens a dialog.
            for key in ["m", "s", "c", "m", "s", "x"] {
                post_key(h, vk(key).unwrap(), &[], 1).unwrap();
            }
            let program = std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(700));
                HELD.store(false, Ordering::SeqCst);
            });
            let opened = SystemMenu::open(h).is_some();
            program.join().unwrap();
            assert!(!opened && MENUS.load(Ordering::SeqCst) == 0, "a menu was asked for while a dialog holds the window");
            assert_eq!(TYPED.load(Ordering::SeqCst), 6);
        })
        .unwrap();
    }

    #[test]
    fn a_line_break_is_one_enter_however_it_is_written() {
        let expected = [b'a' as u16, 13, b'b' as u16];
        assert_eq!(chars_of("a\nb"), expected);
        assert_eq!(chars_of("a\r\nb"), expected, "Enter is sent twice for \\r\\n");
        assert_eq!(chars_of("a\rb"), expected);
        assert_eq!(chars_of("\r\n\r\n"), [13, 13], "an empty line stays");
    }

    #[test]
    fn a_log_cut_inside_a_letter_stays_readable() {
        let text = "\u{5e9}\u{5dc}\u{5d5}\u{5dd}";
        assert_eq!(decode_console(text.as_bytes()), text);
        let cut = &text.as_bytes()[..text.len() - 1];
        assert!(decode_console(cut).starts_with("\u{5e9}\u{5dc}\u{5d5}"), "a program that is still writing: {:?}", decode_console(cut));
        // Text of the console code page is no cut UTF-8, and is not taken for it.
        for oem in [&b"\x80\x81\x82"[..], b"total \xc4", b"\x99\x8c\x85\x8d \xc4"] {
            assert!(!decode_console(oem).contains('\u{fffd}'), "{:?}", decode_console(oem));
        }
    }

    #[test]
    fn a_group_box_is_not_a_button() {
        assert!(is_group_box("Button", 0x5000_0007));
        assert!(!is_group_box("Button", 0x5000_0001));
        assert!(!is_group_box("Edit", 0x5000_0007));
    }

    #[test]
    fn a_window_drawn_too_small_fills_its_place_again() {
        // 100 x 50 with a mark at 40,20 of the 80 x 40 that were drawn.
        let paint = |beyond: bool| {
            let mut d = vec![0u8; 100 * 50 * 4];
            for y in 0..40 {
                for x in 0..80 {
                    let c = if (38..42).contains(&x) && (18..22).contains(&y) { 10 } else { 200 };
                    d[(y * 100 + x) * 4..][..3].fill(c);
                }
            }
            if beyond {
                d[(48 * 100 + 98) * 4..][..3].fill(200);
            }
            d
        };
        let at = |d: &[u8], x: usize, y: usize| d[(y * 100 + x) * 4];
        let full = to_full_size(100, 50, paint(false), 0.8);
        assert_eq!((at(&full, 50, 25), at(&full, 40, 20), at(&full, 98, 48)), (10, 200, 200), "the mark belongs at 50,25");
        for (kept, d, scale) in [("drawn at full size", paint(false), 1.0), ("drawn beyond that part", paint(true), 0.8)] {
            assert_eq!(to_full_size(100, 50, d.clone(), scale), d, "{kept}");
        }
    }

    #[test]
    fn a_program_that_hangs_does_not_hang_us() {
        use crate::testkit::{within, Window, Workspace};
        type Act = fn(HWND, &Desktop);
        const ACTS: [(&str, Act); 10] = [
            ("click", |_, d| {
                let _ = post_click(d, 50, 50, Button::Left, 1);
            }),
            ("activate", |h, _| activate(h)),
            ("paste into a field", |h, _| {
                replace_sel(h, "x");
            }),
            ("read a selection", |h, _| {
                let _ = edit_selection(h);
            }),
            ("read a field", |h, _| {
                let _ = get_text_utf16(h);
            }),
            ("take a picture", |h, _| {
                let _ = capture_window(h);
            }),
            ("raise", |h, _| {
                raise(h);
            }),
            ("move", |h, _| {
                move_window(h, 20, 20, 300, 200);
            }),
            ("focus a control", |h, _| {
                focus_control(h);
            }),
            ("press a chord", |h, _| {
                let _ = post_key(h, VK_F5, &[VK_CONTROL], 1);
            }),
        ];
        // As a control, the same calls on a program that answers.
        for answers in [true, false] {
            let ws = Workspace::start(if answers { "answers" } else { "hangs" });
            let window = Window::open(&ws.desktop(), "Form", answers);
            let waits: Vec<_> = ACTS
                .map(|(what, act)| {
                    let (h, name) = (window.hwnd, ws.desktop());
                    // Two messages of ask() may take 5 s each.
                    let call = move || on_desktop(&name, { let name = name.clone(); move || act(h as HWND, &open_desktop(&name).unwrap()) });
                    (what, std::thread::spawn(move || within(Duration::from_secs(12), call).is_none()))
                })
                .into_iter()
                .collect();
            let stuck: Vec<&str> = waits.into_iter().filter_map(|(what, t)| t.join().unwrap().then_some(what)).collect();
            assert!(stuck.is_empty(), "no answer after 12 s, with a program that answers: {answers}: {stuck:?}");
            // Its next picture does not wait for it again, and leaves no second thread behind.
            let (h, t0) = (window.hwnd, Instant::now());
            let r = on_desktop(&ws.desktop(), move || capture_window(h as HWND).map(|p| (p.0, p.1)).map_err(|e| e.to_string())).unwrap();
            let expected = if answers { r == Ok((300, 200)) } else { r.as_ref().is_err_and(|e| e.contains("does not answer")) };
            assert!(expected && t0.elapsed() < Duration::from_secs(2), "answers: {answers}: {r:?} after {:?}", t0.elapsed());
        }
    }
}

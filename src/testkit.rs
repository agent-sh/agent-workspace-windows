//! Shared pieces of the unit tests: a state folder apart from the user's, a workspace, a window
//! on its desktop, and a browser that speaks just enough DevTools for one page.
#![allow(dead_code)]

use crate::ws::{self, App, Manifest};
use crate::win;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::{Duration, Instant};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// All tests of this process share one state folder below the temp folder, so none of them reads
/// or writes the user's own workspaces.
pub fn own_state() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("LOCALAPPDATA", std::env::temp_dir().join("agentws-tests")));
}

pub fn on_wine() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    unsafe { GetProcAddress(GetModuleHandleA(c"ntdll.dll".as_ptr().cast()), c"wine_get_version".as_ptr().cast()).is_some() }
}

/// An empty folder that goes away with the test.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Folder {
        let p = std::env::temp_dir().join(format!("agentws-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Folder(p)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A workspace of one test. It ends only what runs in its own job, never a pid from the manifest.
pub struct Workspace {
    pub id: String,
}

impl Workspace {
    /// Only its manifest: enough for steps that need no desktop.
    pub fn on_paper(name: &str, stopped: bool, apps: Vec<App>) -> Workspace {
        own_state();
        let id = format!("{name}{}", std::process::id());
        let next_app = apps.len() as u32 + 1;
        let m = Manifest { id: id.clone(), desktop: format!("agentws-{id}"), job: format!("Local\\agentws-{id}"), purpose: None, created: 1, width: 800, height: 600, stopped, apps, next_app, event_seq: 0, session_id: "test".into(), stopped_by_user: false };
        ws::save(&m).unwrap();
        Workspace { id }
    }

    /// A real one, with a desktop and a job.
    pub fn start(name: &str) -> Workspace {
        own_state();
        let id = format!("{name}{}", std::process::id());
        ws::start(&id, None, Some(800), Some(600)).unwrap();
        Workspace { id }
    }

    pub fn desktop(&self) -> String {
        ws::load(&self.id).unwrap().desktop
    }

    /// Put these apps in the manifest as if the workspace had started them.
    pub fn set_apps(&self, apps: Vec<App>) {
        let mut m = ws::load(&self.id).unwrap();
        m.next_app = apps.len() as u32 + 1;
        m.apps = apps;
        ws::save(&m).unwrap();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Some(j) = win::open_job(&format!("Local\\agentws-{}", self.id)) {
            win::terminate_job(&j);
        }
        let _ = std::fs::remove_dir_all(ws::dir(&self.id));
    }
}

pub fn app(app_id: &str, name: &str, pid: u32) -> App {
    App { app_id: app_id.into(), name: Some(name.into()), pid, command: "\"form.exe\"".into(), started: 1, kind: "app".into(), ..Default::default() }
}

/// The command of a menu that a Window with a menu was given last.
pub static COMMAND: AtomicU32 = AtomicU32::new(0);

/// How often the button of a Window of the class "Holds" was pressed.
pub static PRESSED: AtomicU32 = AtomicU32::new(0);

/// How many letters the windows of testkit got, and how often one of them was told to open a menu.
pub static TYPED: AtomicU32 = AtomicU32::new(0);
pub static MENUS: AtomicU32 = AtomicU32::new(0);

/// While set, the windows of testkit answer but take no posted message: always, or once a menu is open.
pub static HELD: AtomicBool = AtomicBool::new(false);
pub static KEEPS_MENU: AtomicBool = AtomicBool::new(false);

/// The class of a Window that UI Automation takes for one of WPF, as Revit's main window is.
pub const WPF: &str = "HwndWrapper[Test.exe;;1]";

/// What such a window answers UI Automation itself. Its controls are windows, found without it.
#[windows::core::implement(IRawElementProviderSimple)]
struct Drawn(isize);

impl IRawElementProviderSimple_Impl for Drawn_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> windows::core::Result<windows::core::IUnknown> {
        Err(windows::core::Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        Ok(if id == UIA_FrameworkIdPropertyId { VARIANT::from("WPF") } else { VARIANT::default() })
    }
    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(windows::Win32::Foundation::HWND(self.0 as _)) }
    }
}

unsafe extern "system" fn takes_commands(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_GETOBJECT && l as i32 == UiaRootObjectId && win::class(h) == WPF {
        let drawn: IRawElementProviderSimple = Drawn(h as isize).into();
        return UiaReturnRawElementProvider(windows::Win32::Foundation::HWND(h), windows::Win32::Foundation::WPARAM(w), windows::Win32::Foundation::LPARAM(l), &drawn).0;
    }
    // Those of WPF do not keep it, nor do some others.
    if m == WM_UPDATEUISTATE && (win::class(h).starts_with("HwndWrapper[") || win::class(h) == "Plain") {
        return 0;
    }
    match m {
        WM_CHAR => {
            TYPED.fetch_add(1, Ordering::SeqCst);
            if w == 'x' as usize {
                EnableWindow(h, 0);
            }
        }
        WM_SYSCOMMAND if w as u32 & 0xfff0 == SC_KEYMENU => drop(MENUS.fetch_add(1, Ordering::SeqCst)),
        WM_INITMENUPOPUP => {
            // Not for ever: a test that failed would never end.
            let t0 = Instant::now();
            while KEEPS_MENU.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(20) {
                PeekMessageW(&mut std::mem::zeroed(), std::ptr::null_mut(), 0, 0, PM_QS_SENDMESSAGE);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        _ => {}
    }
    // A command that opens a dialog once it gets to it, as those of Revit's ribbon do.
    if m == WM_COMMAND && w == 6 {
        SetTimer(h, 1, 700, None);
    } else if m == WM_TIMER {
        KillTimer(h, 1);
        EnableWindow(h, 0);
        let null = std::ptr::null_mut();
        CreateWindowExW(0, win::wide("Static").as_ptr(), win::wide("Really?").as_ptr(), WS_POPUP | WS_CAPTION | WS_VISIBLE, 400, 10, 200, 150, h, null, null, std::ptr::null());
    }
    // A menu sends no control with it.
    if m == WM_COMMAND && l == 0 {
        COMMAND.store(w as u32, Ordering::SeqCst);
    } else if m == WM_COMMAND && w == 7 {
        PRESSED.fetch_add(1, Ordering::SeqCst);
    }
    DefWindowProcW(h, m, w, l)
}

/// A 300 x 200 window at 10,10 of a workspace's desktop, on a thread of its own.
pub struct Window {
    pub hwnd: isize,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Window {
    /// With answers=false its program has stopped answering: no message is ever taken. One of the
    /// class "Menus" has a title bar and two menus: File with New (1), the grey Save (2) and Recent,
    /// which has One (4), and Help with About (3). One of the class "Holds" has a button (7) and a
    /// field with "old" (8), and waits for its dialog "Really?", which has a field too. One of a WPF
    /// class has a title bar with a system menu and a line "Ready", and one of the class "Slow" too, and both
    /// make letters of keys; the first does 20 ms of other work between two messages, the second 40 ms.
    /// The letter x switches it off, as a dialog does.
    pub fn open(desktop: &str, class: &str, answers: bool) -> Window {
        Self::with(desktop, class, answers, |_| {})
    }

    /// And do more on the thread of the window, such as opening others with `pane`.
    pub fn with(desktop: &str, class: &str, answers: bool, more: impl FnOnce(HWND) + Send + 'static) -> Window {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (name, class, done) = (desktop.to_string(), win::wide(class), stop.clone());
        let thread = std::thread::spawn(move || {
            let d = win::open_desktop(&name).unwrap();
            win::set_thread_desktop(&d).unwrap();
            unsafe {
                let mut c: WNDCLASSW = std::mem::zeroed();
                c.lpfnWndProc = Some(takes_commands);
                c.lpszClassName = class.as_ptr();
                RegisterClassW(&c);
                let null = std::ptr::null_mut();
                let (mut style, mut bar) = (WS_POPUP | WS_VISIBLE | if class == win::wide("Holds") { WS_CAPTION } else { 0 }, null);
                let idle = if class == win::wide("Slow") { 40 } else if class.starts_with(&win::wide("HwndWrapper[")[..12]) { 20 } else { 5 };
                if idle > 5 {
                    style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
                }
                if class == win::wide("Menus") {
                    (style, bar) = (WS_OVERLAPPEDWINDOW | WS_VISIBLE, CreateMenu());
                    let (file, help) = (CreatePopupMenu(), CreatePopupMenu());
                    AppendMenuW(file, MF_STRING, 1, win::wide("New").as_ptr());
                    AppendMenuW(file, MF_STRING | MF_GRAYED, 2, win::wide("Save").as_ptr());
                    let recent = CreatePopupMenu();
                    AppendMenuW(recent, MF_STRING, 4, win::wide("One").as_ptr());
                    AppendMenuW(file, MF_POPUP, recent as usize, win::wide("Recent").as_ptr());
                    AppendMenuW(help, MF_STRING, 3, win::wide("About").as_ptr());
                    AppendMenuW(bar, MF_POPUP, file as usize, win::wide("File").as_ptr());
                    AppendMenuW(bar, MF_POPUP, help as usize, win::wide("Help").as_ptr());
                }
                let h = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), style, 10, 10, 300, 200, null, bar, null, std::ptr::null());
                if class == win::wide("Holds") {
                    let child = |kind: &str, text: &str, y, id: usize, parent| CreateWindowExW(0, win::wide(kind).as_ptr(), win::wide(text).as_ptr(), WS_CHILD | WS_VISIBLE, 20, y, 100, 30, parent, id as _, null, std::ptr::null());
                    child("BUTTON", "Delete", 20, 7, h);
                    child("EDIT", "old", 80, 8, h);
                    let dialog = CreateWindowExW(0, class.as_ptr(), win::wide("Really?").as_ptr(), WS_POPUP | WS_CAPTION | WS_VISIBLE, 400, 10, 200, 150, h, null, null, std::ptr::null());
                    EnableWindow(h, 0);
                    child("EDIT", "", 20, 9, dialog);
                }
                if class.starts_with(&win::wide("HwndWrapper[")[..12]) {
                    c.lpszClassName = windows_sys::w!("Plain");
                    RegisterClassW(&c);
                    let hidden = || CreateWindowExW(0, c.lpszClassName, null as _, WS_CHILD, 0, 0, 9, 9, h, null, null, std::ptr::null());
                    hidden();
                    CreateWindowExW(0, win::wide("Static").as_ptr(), win::wide("Ready").as_ptr(), WS_CHILD | WS_VISIBLE, 0, 140, 90, 20, h, null, null, std::ptr::null());
                    hidden();
                }
                more(h);
                tx.send(h as isize).unwrap();
                while !done.load(Ordering::SeqCst) {
                    let mut m: MSG = std::mem::zeroed();
                    let take = || if HELD.load(Ordering::SeqCst) { PM_QS_SENDMESSAGE } else { PM_REMOVE };
                    while answers && PeekMessageW(&mut m, null, 0, 0, take()) != 0 {
                        if idle > 5 {
                            TranslateMessage(&m);
                        }
                        DispatchMessageW(&m);
                        if idle > 5 {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(idle));
                }
                DestroyWindow(h);
            }
        });
        let hwnd = rx.recv().unwrap();
        assert_ne!(hwnd, 0, "no test window");
        Window { hwnd, stop, thread: Some(thread) }
    }

    pub fn handle(&self) -> HWND {
        self.hwnd as HWND
    }
}

unsafe extern "system" fn has_one_field(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_CHAR {
        return PostMessageW(GetDlgItem(h, 8), m, w, l) as isize;
    }
    DefWindowProcW(h, m, w, l)
}

/// A 200 x 100 window of the class "Pane" with a field that holds its title; letters for the window
/// go to that field. owner is 0 for none. Without `bar` it has no title bar and shows as a tooltip
/// does.
pub fn pane(title: &str, (x, y): (i32, i32), owner: isize, bar: bool) -> isize {
    unsafe {
        let mut c: WNDCLASSW = std::mem::zeroed();
        let (null, class) = (std::ptr::null_mut(), win::wide("Pane"));
        c.lpfnWndProc = Some(has_one_field);
        c.lpszClassName = class.as_ptr();
        RegisterClassW(&c);
        let (style, ex) = if bar { (WS_CAPTION, 0) } else { (0, WS_EX_NOACTIVATE) };
        let h = CreateWindowExW(ex, class.as_ptr(), win::wide(title).as_ptr(), WS_POPUP | WS_VISIBLE | style, x, y, 200, 100, owner as _, null, null, std::ptr::null());
        CreateWindowExW(0, win::wide("EDIT").as_ptr(), win::wide(title).as_ptr(), WS_CHILD | WS_VISIBLE, 10, 10, 180, 25, h, 8 as _, null, std::ptr::null());
        h as isize
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A menu that is still open has a loop of its own.
        unsafe { PostMessageW(self.handle(), WM_CANCELMODE, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Buttons for a window, in panes: "Button 0" to the last, with the ids from 1000 on, and last,
/// one level up, "Deep down" with the id 7, which counts in PRESSED, and "Load" with the id 6, which
/// opens the dialog "Really?" after a while.
pub fn buttons(h: HWND, count: i32) {
    let null = std::ptr::null_mut();
    let child = |class: &str, text: &str, y, id: usize, parent| unsafe { CreateWindowExW(0, win::wide(class).as_ptr(), win::wide(text).as_ptr(), WS_CHILD | WS_VISIBLE, 0, y, 90, 20, parent, id as _, null, std::ptr::null()) };
    let mut pane = null;
    for i in 0..count {
        if i % 20 == 0 {
            pane = child("Static", "pane", i / 20 * 20, 900 + i as usize, h);
        }
        child("Button", &format!("Button {i}"), i % 20, 1000 + i as usize, pane);
    }
    child("Button", "Deep down", 0, 7, h);
    child("Button", "Load", 0, 6, h);
}

/// UI Automation finds windows only on the desktop where the process first used it, and every test
/// has a desktop of its own: run this test again, by itself. True in that second run.
pub fn alone(test: &str) -> bool {
    const ALONE: &str = "AGENT_WORKSPACE_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", test, "--nocapture"]).env(ALONE, "1").output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
    false
}

const HANGS: &str = "AGENT_WORKSPACE_TEST_HANGS";

/// Another program with a window that has stopped answering: this test program, run again.
pub struct HungProgram(std::process::Child);

impl HungProgram {
    pub fn start(desktop: &str, class: &str) -> (HungProgram, i64) {
        Self::with(desktop, class, false)
    }

    /// With answers=true it is a program like any other.
    pub fn with(desktop: &str, class: &str, answers: bool) -> (HungProgram, i64) {
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--ignored", "--exact", "testkit::the_program_that_hangs"]).env(HANGS, format!("{desktop} {answers} {class}")).stdout(std::process::Stdio::null());
        let p = HungProgram(c.spawn().unwrap());
        let (name, class, pid, t0) = (desktop.to_string(), class.to_string(), p.0.id(), std::time::Instant::now());
        // Wine shows a thread only the windows of its own desktop.
        let find = move || loop {
            if let Some(w) = win::list_windows(&win::open_desktop(&name).unwrap(), false).into_iter().find(|w| w.pid == pid && w.class == class) {
                return w.window_id;
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "the other program has no window");
            std::thread::sleep(Duration::from_millis(30));
        };
        (p, win::on_desktop(desktop, find).unwrap())
    }
}

impl Drop for HungProgram {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "HungProgram runs it"]
fn the_program_that_hangs() {
    if let Ok(v) = std::env::var(HANGS) {
        let [desktop, answers, class] = v.splitn(3, ' ').collect::<Vec<_>>()[..] else { return };
        let _window = Window::open(desktop, class, answers == "true");
        std::thread::sleep(Duration::from_secs(120));
        std::process::exit(0);
    }
}

/// Run f on a thread of its own. None when it did not come back in time.
pub fn within<R: Send + 'static>(time: Duration, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(time).ok()
}

type Answer = dyn Fn(&str, &Value) -> Value + Send + Sync;

/// A browser with one open page. `answer` gives the result of each DevTools command.
pub struct Browser {
    pub port: u16,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Browser {
    pub fn start(answer: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> Browser {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(vec![]));
        let (log, answer): (_, Arc<Answer>) = (calls.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                std::thread::spawn(move || {
                    let _ = serve(s, port, &log, &*answer);
                });
            }
        });
        Browser { port, calls }
    }

    /// The commands it got, in order.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    pub fn got(&self, method: &str) -> usize {
        self.calls().iter().filter(|(m, _)| m == method).count()
    }

    /// Its row in a workspace's manifest; dir becomes its profile folder.
    pub fn app(&self, app_id: &str, pid: u32, dir: &Path) -> App {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("DevToolsActivePort"), format!("{}\n/devtools/browser/test\n", self.port)).unwrap();
        App { command: format!("\"chrome.exe\" --remote-debugging-port=0 \"--user-data-dir={}\"", dir.display()), ..app(app_id, app_id, pid) }
    }
}

/// The value of a page script, as Runtime.evaluate gives it.
pub fn value(v: Value) -> Value {
    json!({"result": {"value": v}})
}

fn serve(mut s: TcpStream, port: u16, log: &Mutex<Vec<(String, Value)>>, answer: &Answer) -> std::io::Result<()> {
    let mut r = BufReader::new(s.try_clone()?);
    let mut first = String::new();
    r.read_line(&mut first)?;
    let mut line = String::new();
    while r.read_line(&mut line)? > 2 {
        line.clear();
    }
    if !first.contains("/devtools/page/") {
        let body = if first.contains("/json/list") {
            json!([{"type": "page", "id": "PAGE", "title": "test", "url": "http://localhost/", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/PAGE")}])
        } else {
            json!({"Browser": "test"})
        }
        .to_string();
        return write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    }
    write!(s, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")?;
    loop {
        // One masked text frame for each command, as this program's own client sends them.
        let mut h = [0u8; 2];
        r.read_exact(&mut h)?;
        let len = match h[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b)?;
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                u64::from_be_bytes(b) as usize
            }
            n => n as usize,
        };
        let mut mask = [0u8; 4];
        r.read_exact(&mut mask)?;
        let mut data = vec![0u8; len];
        r.read_exact(&mut data)?;
        data.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
        let Ok(req) = serde_json::from_slice::<Value>(&data) else { return Ok(()) };
        let method = req["method"].as_str().unwrap_or("").to_string();
        log.lock().unwrap().push((method.clone(), req["params"].clone()));
        // {"silent": true} is no answer at all, and {"event": ...} an event in place of one.
        let result = answer(&method, &req["params"]);
        if result["silent"] == true {
            continue;
        }
        let out = if result["event"].is_object() { result["event"].to_string() } else { json!({"id": req["id"], "result": result}).to_string() };
        let mut f = vec![0x81u8, 127];
        f.extend((out.len() as u64).to_be_bytes());
        f.extend(out.as_bytes());
        s.write_all(&f)?;
    }
}

/// The page of a browser whose form is sent by script: the address never changes. Counts how often
/// the form was sent.
pub struct FormPage {
    pub sent: Arc<AtomicU32>,
}

impl FormPage {
    /// enter_sends: whether Enter in the field sends the form, as it does in a real browser. A
    /// script this page does not know is answered with that: "yes, the form was sent".
    pub fn open(enter_sends: bool) -> (FormPage, Browser) {
        let sent = Arc::new(AtomicU32::new(0));
        let (n, text) = (sent.clone(), Mutex::new(String::new()));
        let b = Browser::start(move |method, p| {
            let js = p["expression"].as_str().unwrap_or("");
            match method {
                "Input.insertText" => text.lock().unwrap().push_str(p["text"].as_str().unwrap_or("")),
                "Input.dispatchKeyEvent" if p["type"] == "char" && enter_sends => {
                    n.fetch_add(1, Ordering::SeqCst);
                }
                "Runtime.evaluate" if js.contains("takes no text") => return value(json!("text")),
                "Runtime.evaluate" if js.contains("requestSubmit") => {
                    n.fetch_add(1, Ordering::SeqCst);
                    return value(json!(true));
                }
                "Runtime.evaluate" if js.contains("match_kind") => return value(json!({"match_kind": "selector", "x": 5, "y": 5, "origin": 1.0})),
                "Runtime.evaluate" if js.contains("readyState") => return value(json!({"o": 1.0, "s": "complete"})),
                "Runtime.evaluate" if js.trim() == "performance.timeOrigin" => return value(json!(1.0)),
                "Runtime.evaluate" if js.contains("return String(") => return value(json!(*text.lock().unwrap())),
                "Runtime.evaluate" => return value(json!(n.load(Ordering::SeqCst) > 0)),
                _ => {}
            }
            json!({})
        });
        (FormPage { sent }, b)
    }
}

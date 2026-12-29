//! UI Automation inside a workspace. Every call runs on a fresh thread that is first moved
//! onto the workspace desktop: UIA only reaches windows on the calling thread's desktop.

use crate::win;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern};
use uiautomation::controls::ControlType;
use uiautomation::core::{UICacheRequest, UICondition};
use uiautomation::types::{Handle, Point, PropertyConditionFlags, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

/// Above this many matches, results keep document order: working out each one's depth costs
/// one call per ancestor.
const MAX_DEPTH_SORT: usize = 200;

#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Selector {
    /// Exact accessible name (case-insensitive).
    pub name: Option<String>,
    /// Part of the accessible name (case-insensitive).
    pub name_contains: Option<String>,
    pub automation_id: Option<String>,
    /// UIA control type, for example Button, Edit, MenuItem, TabItem, ComboBox, ListItem.
    pub control_type: Option<String>,
    pub class_name: Option<String>,
    /// Which match to use when several match (0 = first, in tree order).
    pub index: Option<usize>,
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.name_contains.is_none() && self.automation_id.is_none() && self.control_type.is_none() && self.class_name.is_none()
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Node {
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    pub class_name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub enabled: bool,
    pub depth: usize,
}

/// Run f on a thread attached to the workspace desktop, with UIA ready.
pub fn on_desktop<R: Send + 'static>(desktop: &str, f: impl FnOnce(&UIAutomation) -> Result<R> + Send + 'static) -> Result<R> {
    let name = desktop.to_string();
    std::thread::spawn(move || -> Result<R> {
        let d = win::open_desktop(&name)?;
        win::set_thread_desktop(&d)?;
        let auto = {
            use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
            use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation};
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            match unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) } {
                Ok(a) => UIAutomation::from(a),
                Err(_) => UIAutomation::new().map_err(|e| anyhow!("UI Automation unavailable: {e}"))?,
            }
        };
        tune(&auto);
        f(&auto)
    })
    .join()
    .map_err(|_| anyhow!("UI Automation thread panicked"))?
}

/// UIA waits its whole connection timeout (2 s by default) on some calls into another desktop
/// before returning success. A short timeout keeps each action fast; override with
/// AGENT_WORKSPACE_UIA_TIMEOUT_MS.
fn tune(auto: &UIAutomation) {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomation2};
    let ms: u32 = std::env::var("AGENT_WORKSPACE_UIA_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let a: &IUIAutomation = auto.as_ref();
    if let Ok(a2) = a.cast::<IUIAutomation2>() {
        unsafe {
            let _ = a2.SetConnectionTimeout(ms);
        }
    }
    answer_within(auto, SEARCH);
}

/// Run a search on a thread like that, no longer than its time and what it needs to say so. One call
/// into a program with many windows can take that time for each of them.
fn searching<R: Send + 'static>(desktop: &str, hwnd: i64, search: &Search, f: impl FnOnce(&UIAutomation) -> Result<R> + Send + 'static) -> Result<R> {
    search.start(hwnd)?;
    let (tell, answer) = mpsc::channel();
    let (name, s) = (desktop.to_string(), search.clone());
    std::thread::spawn(move || {
        let r = on_desktop(&name, f);
        s.over(&name);
        tell.send(r)
    });
    loop {
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("UI Automation thread panicked"),
            Err(_) => search.give_up(desktop)?,
        }
    }
}

/// How long the search of one step may take, over all windows. A whole Revit window takes 1 to 2 s
/// with its system menu open (see win::SystemMenu), and 20 to 40 s or more when that cannot be.
pub const SEARCH: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 30 });

/// What a search gets at least: with less, none in a Revit window would come to its end.
const LEAST: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 8 });

/// The windows that a search runs in now, also one that was given up: its thread goes on until the
/// program has answered, and a second one would only make the program slower.
static RUNNING: Mutex<Vec<i64>> = Mutex::new(vec![]);

fn running() -> std::sync::MutexGuard<'static, Vec<i64>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A window's place in RUNNING.
struct Running(i64);

impl Drop for Running {
    fn drop(&mut self) {
        let mut all = running();
        if let Some(i) = all.iter().position(|h| *h == self.0) {
            all.swap_remove(i);
        }
    }
}

/// How long one call into the program may take. The program goes on with a call that was given up,
/// and until it is done its WPF windows look empty.
fn answer_within(auto: &UIAutomation, time: Duration) {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomation2};
    let a: &IUIAutomation = auto.as_ref();
    if let Ok(a2) = a.cast::<IUIAutomation2>() {
        let _ = unsafe { a2.SetTransactionTimeout(time.as_millis().max(1) as u32) };
    }
}

/// The search of one step, over all the windows it looks in.
#[derive(Clone)]
pub struct Search {
    /// The workspace.
    id: String,
    limit: Duration,
    until: Instant,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// The control was found, and what follows may press it.
    found: bool,
    /// The step was answered without it, and a thread that still searches may press nothing.
    ended: bool,
    menu: Option<win::SystemMenu>,
    running: Option<Running>,
}

impl State {
    /// From any thread: messages reach a window only from its own desktop.
    fn close_menu(&mut self, desktop: &str) {
        if let Some(menu) = self.menu.take() {
            let _ = win::on_desktop(desktop, move || drop(menu));
        }
    }
}

impl Search {
    pub fn new(id: &str) -> Search {
        Self::within(id, SEARCH)
    }

    /// For a step that has only this time left.
    pub fn within(id: &str, left: Duration) -> Search {
        let limit = left.clamp(LEAST, SEARCH);
        Search { id: id.into(), limit, until: Instant::now() + limit, state: Default::default() }
    }

    /// Wait for the search before this one in the window, which may have been given up.
    fn start(&self, hwnd: i64) -> Result<()> {
        loop {
            let mut all = running();
            if !all.contains(&hwnd) {
                all.push(hwnd);
                drop(all);
                self.state().running = Some(Running(hwnd));
                return Ok(());
            }
            drop(all);
            if Instant::now() >= self.until {
                return Err(NotFound("an earlier search that took too long still runs in this window, so nothing was pressed or changed; use wait_ready and try again, or use keys or the step command".into()).into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The thread of the search has ended, also by a panic.
    fn over(&self, desktop: &str) {
        let mut s = self.state();
        s.running = None;
        s.close_menu(desktop);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn out_of_time(&self) -> anyhow::Error {
        NotFound(format!("the search took more than {} s and was ended, so nothing was pressed or changed. The program may be busy with it for a while: use wait_ready first. Then name the window that holds the control by its window_id (an open list, a palette or a dialog is a window of its own), use the step command with the id of a Revit command, or click the control by its place in a screenshot", self.limit.as_secs())).into()
    }

    /// Give the next call what is left of the time, or end the search.
    fn go_on(&self, auto: &UIAutomation) -> Result<()> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(self.out_of_time());
        }
        answer_within(auto, left);
        Ok(())
    }

    fn found(&self) -> Result<()> {
        let mut s = self.state();
        if s.ended {
            return Err(self.out_of_time());
        }
        s.found = true;
        s.running = None;
        Ok(())
    }

    /// For the one who waits: an error when the time is over and nothing was found.
    fn give_up(&self, desktop: &str) -> Result<()> {
        if Instant::now() < self.until + Duration::from_secs(1) {
            return Ok(());
        }
        let mut s = self.state();
        if s.found {
            return Ok(());
        }
        s.ended = true;
        s.close_menu(desktop);
        Err(self.out_of_time())
    }

    /// Open the system menu of Revit's window, in which a search is quick. Not while the user has
    /// paused the agent: a step that only looks may run then, and must send the program nothing. True
    /// when what is found may be of that menu.
    fn quicken(&self, hwnd: i64) -> bool {
        let h = win::hwnd(hwnd);
        let mut s = self.state();
        if !s.ended && crate::look::is_revit(&win::info(h, 0)) && crate::recipes::halted(&self.id).is_none() {
            s.menu = win::SystemMenu::open(h);
        }
        win::search_menu(h)
    }

    /// Close it. An error when it may still be open: it would take what is sent next.
    fn slow_down(&self, hwnd: i64) -> Result<()> {
        self.state().menu = None;
        if win::search_menu(win::hwnd(hwnd)) {
            return Err(NotFound(format!("window {hwnd}: {BUSY}")).into());
        }
        Ok(())
    }
}

/// The properties of a Node, fetched together with the element: one call into the app instead
/// of one per property.
fn node_cache(auto: &UIAutomation) -> Result<UICacheRequest> {
    let c = auto.create_cache_request().map_err(|e| anyhow!("{e}"))?;
    for p in [UIProperty::Name, UIProperty::ControlType, UIProperty::AutomationId, UIProperty::ClassName, UIProperty::BoundingRectangle, UIProperty::IsEnabled] {
        c.add_property(p).map_err(|e| anyhow!("{e}"))?;
    }
    Ok(c)
}

/// A Node from an element that came with node_cache.
fn cached_node(e: &UIElement, depth: usize) -> Node {
    let (l, t, r, b) = e.get_cached_bounding_rectangle().map(|r| (r.get_left(), r.get_top(), r.get_right(), r.get_bottom())).unwrap_or((0, 0, 0, 0));
    Node {
        name: e.get_cached_name().unwrap_or_default(),
        control_type: e.get_cached_control_type().map(|c| format!("{c:?}")).unwrap_or_default(),
        automation_id: e.get_cached_automation_id().unwrap_or_default(),
        class_name: e.get_cached_classname().unwrap_or_default(),
        x: l,
        y: t,
        width: r - l,
        height: b - t,
        enabled: e.is_cached_enabled().unwrap_or(false),
        depth,
    }
}

fn node(e: &UIElement, depth: usize) -> Node {
    let r = e.get_bounding_rectangle().ok();
    let (l, t, rr, b) = r.map(|r| (r.get_left(), r.get_top(), r.get_right(), r.get_bottom())).unwrap_or((0, 0, 0, 0));
    Node {
        name: e.get_name().unwrap_or_default(),
        control_type: e.get_control_type().map(|c| format!("{c:?}")).unwrap_or_default(),
        automation_id: e.get_automation_id().unwrap_or_default(),
        class_name: e.get_classname().unwrap_or_default(),
        x: l,
        y: t,
        width: rr - l,
        height: b - t,
        enabled: e.is_enabled().unwrap_or(false),
        depth,
    }
}

fn matches(n: &Node, s: &Selector) -> bool {
    let lc = |a: &str| a.to_lowercase();
    s.name.as_ref().map(|v| lc(&n.name) == lc(v)).unwrap_or(true)
        && s.name_contains.as_ref().map(|v| lc(&n.name).contains(&lc(v))).unwrap_or(true)
        && s.automation_id.as_ref().map(|v| &n.automation_id == v).unwrap_or(true)
        && s.control_type.as_ref().map(|v| lc(&n.control_type) == lc(v) || lc(&n.control_type) == format!("{}control", lc(v))).unwrap_or(true)
        && s.class_name.as_ref().map(|v| lc(&n.class_name) == lc(v)).unwrap_or(true)
}

/// Breadth-first walk of the control view under a window, bounded by depth and node count.
fn walk(auto: &UIAutomation, root: &UIElement, max_depth: usize, max_nodes: usize, search: Option<&Search>, mut visit: impl FnMut(&UIElement, &Node) -> bool) -> Result<usize> {
    let walker: UITreeWalker = auto.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
    let cache = node_cache(auto)?;
    let mut q: VecDeque<(UIElement, usize)> = VecDeque::new();
    q.push_back((root.clone(), 0));
    let mut seen = 0usize;
    while let Some((e, depth)) = q.pop_front() {
        let n = if depth == 0 { node(&e, 0) } else { cached_node(&e, depth) };
        seen += 1;
        search.map_or(Ok(()), |s| s.go_on(auto))?;
        if !visit(&e, &n) || seen >= max_nodes {
            break;
        }
        if depth < max_depth {
            if let Ok(mut c) = walker.get_first_child_build_cache(&e, &cache) {
                loop {
                    q.push_back((c.clone(), depth + 1));
                    match walker.get_next_sibling_build_cache(&c, &cache) {
                        Ok(n) => c = n,
                        Err(_) => break,
                    }
                }
            }
        }
    }
    Ok(seen)
}

/// How long to keep asking a window that does not answer: right after a press the app is busy
/// for a moment and refuses every call.
const BUSY_WAIT: Duration = Duration::from_millis(3000);

const BUSY: &str = "its program is busy, so nothing was pressed or changed; use wait_ready and try again";

fn while_busy<R, E>(wait: Duration, mut f: impl FnMut() -> std::result::Result<R, E>) -> std::result::Result<R, E> {
    let t0 = Instant::now();
    loop {
        match f() {
            Err(_) if t0.elapsed() < wait => std::thread::sleep(Duration::from_millis(100)),
            r => return r,
        }
    }
}

fn root_of(auto: &UIAutomation, hwnd: i64) -> Result<UIElement> {
    let h = win::hwnd(hwnd);
    let wait = if win::is_window(h) { BUSY_WAIT } else { Duration::ZERO };
    let used = || win::cpu_ms(win::window_pid(h).0);
    let (t0, before) = (Instant::now(), used());
    let root = while_busy(wait, || auto.element_from_handle(Handle::from(hwnd as isize)).map_err(|e| e.to_string()).and_then(|e| if hollow(hwnd, &e) { Err(BUSY.into()) } else { Ok(e) }));
    root.map_err(|e: String| {
        // One that shows nothing and does nothing will not show more later.
        let idle = before.zip(used()).is_some_and(|(a, b)| u128::from(b - a) < t0.elapsed().as_millis() / 10);
        let e = if win::out_of_reach(h) {
            "its program runs as administrator, so the workspace cannot drive it: clicks and keys do not reach it either. It has to be started without administrator rights".into()
        } else if e == BUSY && idle && win::answers(h) {
            "its program does not show the controls that it draws itself, so they cannot be read, and nothing was pressed or changed. Use a screenshot, with clicks by position and keys, or try again after wait_ready".into()
        } else {
            e
        };
        NotFound(format!("window {hwnd} not reachable by UI Automation: {e}")).into()
    })
}

/// A WPF window whose program does not answer in time comes as a plain window, without all that it
/// draws itself. A search there would say that a control is missing which is on the screen.
fn hollow(hwnd: i64, root: &UIElement) -> bool {
    let h = win::hwnd(hwnd);
    win::has_caption(h) && win::class(h).starts_with("HwndWrapper[") && root.get_framework_id().is_ok_and(|f| f != "WPF")
}

/// An error when a window has become hollow by the time that nothing was found in it.
fn still_shown(auto: &UIAutomation, hwnd: i64) -> Result<()> {
    if auto.element_from_handle(Handle::from(hwnd as isize)).is_ok_and(|e| hollow(hwnd, &e)) {
        root_of(auto, hwnd)?;
        return Err(NotFound(format!("window {hwnd}: {BUSY}")).into());
    }
    Ok(())
}

/// Whether an element belongs to the menu that Search::quicken opened, which is no part of what was
/// searched. One whose parent is gone does: that menu has closed.
fn of_menu(auto: &UIAutomation, e: &UIElement, n: &Node) -> bool {
    let menu = |e: &UIElement| e.get_native_window_handle().is_ok_and(|h| {
        let h = Into::<isize>::into(h) as _;
        // Revit also has a control of that class.
        win::is_menu(h) && win::root_of(h) == h
    });
    matches!(n.control_type.as_str(), "Menu" | "MenuItem" | "Separator") && (menu(e) || auto.get_control_view_walker().and_then(|w| w.get_parent(e)).map_or(true, |p| menu(&p)))
}

pub fn tree(desktop: &str, hwnd: i64, max_depth: usize, max_nodes: usize, interactive_only: bool) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let root = root_of(auto, hwnd)?;
        let mut out = vec![];
        let seen = walk(auto, &root, max_depth, max_nodes, None, |_, n| {
            let interesting = !interactive_only
                || matches!(n.control_type.as_str(), "Button" | "Edit" | "MenuItem" | "TabItem" | "ComboBox" | "ListItem" | "CheckBox" | "RadioButton" | "Hyperlink" | "TreeItem" | "SplitButton" | "MenuBar" | "Menu" | "DataItem" | "Document")
                || n.depth == 0;
            if interesting && (n.width > 0 || n.depth == 0) {
                out.push(n.clone());
            }
            true
        })?;
        Ok(json!({"nodes": out, "visited": seen, "truncated": seen >= max_nodes}))
    })
}

fn control_type_id(name: &str) -> Option<i32> {
    let want = name.trim().to_lowercase();
    let want = want.strip_suffix("control").unwrap_or(&want);
    (50000..=50040).find(|id| ControlType::try_from(*id).map(|c| format!("{c:?}").to_lowercase() == want).unwrap_or(false))
}

/// The selector as a UI Automation condition over the control view, so the app's own process
/// does the search.
fn condition_of(auto: &UIAutomation, sel: &Selector) -> Result<UICondition> {
    let err = |e| anyhow!("{e}");
    let mut c = auto.get_control_view_condition().map_err(err)?;
    let mut and = |p: UIProperty, v: Variant, f: Option<PropertyConditionFlags>| -> Result<()> {
        let one = auto.create_property_condition(p, v, f).map_err(err)?;
        c = auto.create_and_condition(c.clone(), one).map_err(err)?;
        Ok(())
    };
    if let Some(v) = &sel.automation_id {
        and(UIProperty::AutomationId, v.as_str().into(), None)?;
    }
    if let Some(v) = &sel.name {
        and(UIProperty::Name, v.as_str().into(), Some(PropertyConditionFlags::IgnoreCase))?;
    }
    if let Some(v) = &sel.name_contains {
        and(UIProperty::Name, v.as_str().into(), Some(PropertyConditionFlags::All))?;
    }
    if let Some(v) = &sel.class_name {
        and(UIProperty::ClassName, v.as_str().into(), Some(PropertyConditionFlags::IgnoreCase))?;
    }
    if let Some(v) = &sel.control_type {
        let id = control_type_id(v).ok_or_else(|| anyhow!("unknown control type {v:?}"))?;
        and(UIProperty::ControlType, id.into(), None)?;
    }
    Ok(c)
}

/// Deeper than any real window; depth_of stops counting here.
const DEPTH_LIMIT: usize = 64;

/// How many control-view steps e is below root, at most DEPTH_LIMIT; None when its way up to
/// root cannot be followed.
fn depth_of(auto: &UIAutomation, walker: &UITreeWalker, root: &UIElement, e: &UIElement) -> Option<usize> {
    let mut at = e.clone();
    for d in 0..DEPTH_LIMIT {
        if auto.compare_elements(&at, root).unwrap_or(false) {
            return Some(d);
        }
        at = walker.get_parent(&at).ok()?;
    }
    Some(DEPTH_LIMIT)
}

/// How far a search goes.
#[derive(Clone, Copy)]
struct Reach<'a> {
    max_depth: usize,
    max_nodes: usize,
    search: &'a Search,
    /// The window's system menu may be open for the search.
    menu: bool,
}

/// Every match in the window with one call into the app, shallowest first: the order the
/// breadth-first walk gives.
fn search(auto: &UIAutomation, root: &UIElement, sel: &Selector, reach: Reach) -> Result<Vec<(UIElement, Node)>> {
    let cond = condition_of(auto, sel)?;
    let cache = node_cache(auto)?;
    reach.search.go_on(auto)?;
    let all = root.find_all_build_cache(TreeScope::Subtree, &cond, &cache).map_err(|e| anyhow!("{e}"))?;
    let mut out: Vec<(UIElement, Node)> = all
        .into_iter()
        .map(|e| {
            let n = cached_node(&e, 0);
            (e, n)
        })
        .filter(|(e, n)| matches(n, sel) && !(reach.menu && of_menu(auto, e, n)))
        .collect();
    if out.len() <= MAX_DEPTH_SORT {
        let walker = auto.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
        let depth = |e: &UIElement| if Instant::now() < reach.search.until { depth_of(auto, &walker, root, e) } else { None };
        out.retain_mut(|(e, n)| match depth(e) {
            Some(d) => {
                n.depth = d;
                d <= reach.max_depth
            }
            // It matched, but its place is unknown: keep it behind every match that is placed.
            None => {
                n.depth = DEPTH_LIMIT;
                true
            }
        });
        // Without all the depths the first one may be another control.
        reach.search.go_on(auto)?;
        out.sort_by_key(|(_, n)| n.depth);
    }
    Ok(out)
}

/// The matches, and whether they are all of them (the walk stops early).
fn find_in(auto: &UIAutomation, root: &UIElement, sel: &Selector, reach: Reach) -> Result<(Vec<(UIElement, Node)>, bool)> {
    if let Some(t) = sel.control_type.as_deref().filter(|t| control_type_id(t).is_none()) {
        bail!("unknown control type {t:?}; use a UI Automation name such as Button, Edit, TabItem or ListItem");
    }
    if !sel.is_empty() {
        // An empty answer is an answer: walking the tree again would only take longer.
        if let Ok(found) = search(auto, root, sel, reach) {
            return Ok((found, true));
        }
        // Out of time: the same search one element at a time would take many times longer.
        reach.search.go_on(auto)?;
    }
    Ok((walk_find(auto, root, sel, reach, 25)?, false))
}

/// The search done from here, one element at a time: for providers that refuse FindAll, and
/// for a pick limited to the top levels, where it stops long before a full search would.
fn walk_find(auto: &UIAutomation, root: &UIElement, sel: &Selector, reach: Reach, at_least: usize) -> Result<Vec<(UIElement, Node)>> {
    let mut found = vec![];
    let want = sel.index.unwrap_or(0) + 1;
    walk(auto, root, reach.max_depth, reach.max_nodes, Some(reach.search), |e, n| {
        if matches(n, sel) && !(reach.menu && of_menu(auto, e, n)) {
            found.push((e.clone(), n.clone()));
        }
        found.len() < want.max(at_least)
    })?;
    Ok(found)
}

pub fn find(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, max_nodes: usize, search: &Search) -> Result<Value> {
    let s = search.clone();
    searching(desktop, hwnd, search, move |auto| {
        let menu = s.quicken(hwnd);
        let found = root_of(auto, hwnd).and_then(|root| find_in(auto, &root, &sel, Reach { max_depth, max_nodes, search: &s, menu }));
        let found = found.and_then(|f| if f.0.is_empty() { still_shown(auto, hwnd).map(|()| f) } else { Ok(f) });
        // What was found holds also when the menu is still open: the next step closes it first.
        let _ = s.slow_down(hwnd);
        let (found, complete) = found?;
        let shown = sel.index.unwrap_or(0).saturating_add(1).max(25);
        let mut out = json!({"matches": found.iter().take(shown).map(|(_, n)| n.clone()).collect::<Vec<_>>()});
        if complete {
            out["total"] = json!(found.len());
        }
        Ok(out)
    })
}

/// Where each picked element was, per window and selector. Every element costs a large WPF
/// window 50-100 ms to visit, so looking at the old place first turns half a minute into a
/// fraction of a second.
static PLACES: Mutex<Option<HashMap<String, (i32, i32)>>> = Mutex::new(None);
const MAX_PLACES: usize = 500;

/// At most this deep, a pick walks level by level and stops at its match.
const SHALLOW: usize = 3;

/// The depth a pick has when none is given.
const WHOLE: usize = 30;

fn remembered(auto: &UIAutomation, key: &str, hwnd: i64, sel: &Selector) -> Option<(UIElement, Node)> {
    let (x, y) = *PLACES.lock().ok()?.as_ref()?.get(key)?;
    let hit = at_point(auto, hwnd, x, y, Duration::from_millis(400)).ok()?.into_iter().find(|(_, n)| matches(n, sel));
    if hit.is_none() {
        if let Some(m) = PLACES.lock().ok()?.as_mut() {
            m.remove(key);
        }
    }
    hit
}

/// No control was found, so nothing was done to one. Any other error may come after a press.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFound {}

fn pick(auto: &UIAutomation, hwnd: i64, sel: &Selector, max_depth: usize, search: &Search) -> Result<(UIElement, Node)> {
    let hit = pick_one(auto, hwnd, sel, max_depth, search).map_err(|e| NotFound(e.to_string()));
    search.slow_down(hwnd)?;
    let hit = hit?;
    search.found()?;
    // What comes next, such as the press, has its own time.
    answer_within(auto, SEARCH);
    Ok(hit)
}

fn pick_one(auto: &UIAutomation, hwnd: i64, sel: &Selector, max_depth: usize, search: &Search) -> Result<(UIElement, Node)> {
    if sel.is_empty() {
        bail!("give at least one of name, name_contains, automation_id, control_type, class_name");
    }
    search.go_on(auto)?;
    let i = sel.index.unwrap_or(0);
    let what = serde_json::to_string(sel).unwrap_or_default();
    let key = format!("{hwnd} {max_depth} {what}");
    // Only a first match can be recognised by its place; a type alone matches too much.
    let place_tells = i == 0 && (sel.name.is_some() || sel.name_contains.is_some() || sel.automation_id.is_some());
    if place_tells {
        if let Some(hit) = remembered(auto, &key, hwnd, sel) {
            return Ok(hit);
        }
    }
    let menu = search.quicken(hwnd);
    // The panes are searched whole, so a pick with a depth of its own goes the long way.
    if i == 0 && sel.automation_id.is_some() && max_depth >= WHOLE {
        if let Some(hit) = in_panes(auto, hwnd, sel, search) {
            keep_place(auto, key, &hit);
            return Ok(hit);
        }
    }
    let root = root_of(auto, hwnd)?;
    let reach = Reach { max_depth, max_nodes: 6000, search, menu };
    let mut found = if max_depth <= SHALLOW && sel.control_type.as_deref().is_none_or(|t| control_type_id(t).is_some()) {
        walk_find(auto, &root, sel, reach, 1)?
    } else {
        find_in(auto, &root, sel, reach)?.0
    };
    if sel.index.is_none() && sel.control_type.is_none() {
        labels_last(&mut found);
    }
    let n = found.len();
    if n == 0 {
        still_shown(auto, hwnd)?;
    }
    // WPF shows no buttons of a tab that is first opened after a search has read the ribbon.
    let hint = if n == 0 && crate::look::is_revit(&win::info(win::hwnd(hwnd), 0)) { ". A button that is on the screen, in a ribbon tab opened a moment ago, may not be found: use the step command or a shortcut" } else { "" };
    let hit = found.into_iter().nth(i).ok_or_else(|| anyhow!("no element matches {what} (found {n}){hint}"))?;
    if place_tells {
        keep_place(auto, key, &hit);
    }
    Ok(hit)
}

/// A label often has the name of the field beside it, and is not what a step wants to press, fill
/// or read when there is a control too. The order stays otherwise.
fn labels_last<E>(found: &mut [(E, Node)]) {
    found.sort_by_key(|(_, n)| n.control_type == "Text");
}

fn keep_place(auto: &UIAutomation, key: String, (e, n): &(UIElement, Node)) {
    if n.width <= 0 || n.height <= 0 || in_row(auto, e, n) {
        return;
    }
    if let Ok(mut g) = PLACES.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= MAX_PLACES {
            m.clear();
        }
        m.insert(key, (n.x + n.width / 2, n.y + n.height / 2));
    }
}

/// Entries move when their list scrolls, with the buttons in them, and another one that fits the
/// words may stand there next time.
fn in_row(auto: &UIAutomation, e: &UIElement, n: &Node) -> bool {
    if matches!(n.control_type.as_str(), "ListItem" | "TreeItem" | "DataItem") {
        return true;
    }
    let Ok(walker) = auto.get_control_view_walker() else { return true };
    let mut up = walker.get_parent(e).ok();
    for _ in 0..3 {
        let Some(p) = up else { return false };
        if p.get_control_type().is_ok_and(|t| matches!(t, ControlType::ListItem | ControlType::TreeItem | ControlType::DataItem)) {
            return true;
        }
        up = walker.get_parent(&p).ok();
    }
    false
}

/// An automation id looked up in the docked panes only. A docked WPF pane has a window of its
/// own, and searching it takes a moment where the whole of a large window can take minutes.
/// Only an id found exactly once counts; for anything else the whole window is searched.
fn in_panes(auto: &UIAutomation, hwnd: i64, sel: &Selector, search: &Search) -> Option<(UIElement, Node)> {
    let area = |h: &_| {
        let r = win::rect(*h);
        i64::from((r.right - r.left).max(0)) * i64::from((r.bottom - r.top).max(0))
    };
    let panes: Vec<_> = win::children(win::hwnd(hwnd)).into_iter().filter(|h| win::shown(*h) && win::class(*h).starts_with("HwndWrapper[") && area(h) > 0).collect();
    if panes.is_empty() {
        return None;
    }
    let cond = condition_of(auto, sel).ok()?;
    let cache = node_cache(auto).ok()?;
    let mut hits: Vec<(UIElement, Node)> = vec![];
    for h in panes {
        search.go_on(auto).ok()?;
        let pane = auto.element_from_handle(Handle::from(h as isize)).ok()?;
        for e in pane.find_all_build_cache(TreeScope::Subtree, &cond, &cache).ok()? {
            let n = cached_node(&e, 0);
            // Panes can lie inside each other: the same element is one hit.
            if matches(&n, sel) && !hits.iter().any(|(o, _)| auto.compare_elements(o, &e).unwrap_or(false)) {
                hits.push((e, n));
            }
        }
    }
    if hits.len() != 1 {
        return None;
    }
    let (e, mut n) = hits.pop()?;
    let root = root_of(auto, hwnd).ok()?;
    n.depth = depth_of(auto, &auto.get_control_view_walker().ok()?, &root, &e)?;
    Some((e, n))
}

/// The smallest of these boxes that holds the point; of equal ones the last, which is drawn
/// on top.
fn innermost(nodes: &[Node], x: i32, y: i32) -> Option<usize> {
    let holds = |n: &Node| x >= n.x && x < n.x + n.width && y >= n.y && y < n.y + n.height;
    let area = |n: &Node| i64::from(n.width) * i64::from(n.height);
    nodes.iter().enumerate().filter(|(_, n)| holds(n)).rev().min_by_key(|(_, n)| area(n)).map(|(i, _)| i)
}

/// The elements under a point of one window, innermost first. Apps may answer with a container
/// (Revit gives the whole ribbon panel), so go down from the answer, and up from it for the
/// button around a label. Nothing else in the window is visited.
fn at_point(auto: &UIAutomation, hwnd: i64, x: i32, y: i32, wait: Duration) -> Result<Vec<(UIElement, Node)>> {
    let cache = node_cache(auto)?;
    let hit = while_busy(wait, || auto.element_from_point_build_cache(Point::new(x, y), &cache)).map_err(|e| anyhow!("nothing answers at {x},{y}: {e}"))?;
    if hit.get_process_id().ok() != Some(win::window_pid(win::hwnd(hwnd)).0) {
        bail!("another app is at {x},{y}");
    }
    let view = auto.get_control_view_condition().map_err(|e| anyhow!("{e}"))?;
    let walker = auto.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
    let mut down = vec![(hit.clone(), cached_node(&hit, 0))];
    for _ in 0..8 {
        let Ok(mut kids) = down[down.len() - 1].0.find_all_build_cache(TreeScope::Children, &view, &cache) else { break };
        let nodes: Vec<Node> = kids.iter().map(|k| cached_node(k, 0)).collect();
        let Some(i) = innermost(&nodes, x, y) else { break };
        down.push((kids.swap_remove(i), nodes[i].clone()));
    }
    down.reverse();
    let mut at = hit;
    for _ in 0..3 {
        let Ok(p) = walker.get_parent_build_cache(&at, &cache) else { break };
        let n = cached_node(&p, 0);
        down.push((p.clone(), n));
        at = p;
    }
    Ok(down)
}

/// Controls a click is meant for. Containers are left out: some can be "selected" too.
fn clickable(control_type: &str) -> bool {
    matches!(control_type, "Button" | "SplitButton" | "MenuItem" | "TabItem" | "CheckBox" | "RadioButton" | "ListItem" | "TreeItem" | "Hyperlink" | "ComboBox" | "Edit")
}

/// A left click on a WPF window, which ignores posted mouse messages: press the control under
/// the point instead.
pub fn click_at(desktop: &str, hwnd: i64, x: i32, y: i32) -> Result<Value> {
    on_desktop(desktop, move |auto| {
        let t0 = Instant::now();
        let under = at_point(auto, hwnd, x, y, BUSY_WAIT)?;
        let (e, n) = under.iter().find(|(_, n)| clickable(&n.control_type)).ok_or_else(|| {
            let what = under.iter().find(|(_, n)| !n.name.is_empty()).map(|(_, n)| format!("{} {:?}", n.control_type, n.name)).unwrap_or_else(|| "nothing with a name".into());
            anyhow!("no control to press at {x},{y}, only {what}; aim at the middle of a button's icon in a full-size screenshot, or use the command's keyboard shortcut")
        })?;
        if !n.enabled {
            bail!("{:?} ({}) is disabled", n.name, n.control_type);
        }
        let how = if n.control_type == "Edit" {
            e.set_focus().map_err(|err| anyhow!("{err}"))?;
            "focus"
        } else {
            press(e, n)?
        };
        let mut out = json!({"clicked": [x, y], "done": how, "element": n, "ms": t0.elapsed().as_millis() as u64});
        if closed_again(e, how) {
            out["note"] = json!(CLOSED_AGAIN);
        }
        Ok(out)
    })
}

const CLOSED_AGAIN: &str = "it opened and closed again, so nothing in it can be pressed; use the keyboard shortcut of the command you want (a menu shows them), or another button for it";

/// A menu of a WPF program closes again at once on a desktop that nobody looks at.
fn closed_again(e: &UIElement, how: &str) -> bool {
    if how != "expand" {
        return false;
    }
    std::thread::sleep(Duration::from_millis(150));
    e.get_pattern::<UIExpandCollapsePattern>().ok().and_then(|p| p.get_state().ok()).is_some_and(|s| format!("{s:?}") == "Collapsed")
}

fn press(e: &UIElement, n: &Node) -> Result<&'static str> {
    let t0 = Instant::now();
    let how = if let Ok(p) = e.get_pattern::<UIInvokePattern>() {
        p.invoke().map(|_| "invoke")
    } else if let Ok(p) = e.get_pattern::<UITogglePattern>() {
        p.toggle().map(|_| "toggle")
    } else if let Ok(p) = e.get_pattern::<UISelectionItemPattern>() {
        p.select().map(|_| "select")
    } else if let Ok(p) = e.get_pattern::<UIExpandCollapsePattern>() {
        p.expand().map(|_| "expand")
    } else {
        bail!("element {:?} ({}) has no invoke, toggle, select or expand pattern; click its centre instead ({}, {})", n.name, n.control_type, n.x + n.width / 2, n.y + n.height / 2);
    };
    how.map_err(|err| {
        if t0.elapsed() > Duration::from_secs(2) {
            return anyhow!("{:?} ({}) gave no answer for {} s; it may have been pressed all the same, so take a screenshot before you press it again", n.name, n.control_type, t0.elapsed().as_secs());
        }
        // A button that closes its own window may end so too.
        let why = err.to_string();
        anyhow!("{:?} ({}) gave an error and may have been pressed all the same: {}. Take a screenshot, and only when nothing has happened click it ({}, {})", n.name, n.control_type, if why.trim().is_empty() { "no reason given" } else { &why }, n.x + n.width / 2, n.y + n.height / 2)
    })
}

/// The place of an entry among the entries of its list.
fn place_among(auto: &UIAutomation, list: &UIElement, entry: &UIElement) -> Option<usize> {
    let walker = auto.get_control_view_walker().ok()?;
    let mut at = 0;
    let mut next = walker.get_first_child(list).ok();
    while let Some(c) = next {
        if auto.compare_elements(&c, entry).unwrap_or(false) {
            return Some(at);
        }
        if c.get_control_type().is_ok_and(|t| t == ControlType::ListItem) {
            at += 1;
        }
        next = walker.get_next_sibling(&c).ok();
    }
    None
}

/// Whether an element without a window of its own is a part of a Windows Forms menu or tool bar.
fn in_tool_strip(auto: &UIAutomation, e: &UIElement) -> bool {
    let Ok(walker) = auto.get_control_view_walker() else { return false };
    let mut up = walker.get_parent(e).ok();
    for _ in 0..8 {
        let Some(p) = up else { break };
        let class = p.get_classname().unwrap_or_default();
        if !class.is_empty() {
            return class.starts_with("WindowsForms10.Window.") && p.get_control_type().is_ok_and(|t| matches!(t, ControlType::MenuBar | ControlType::Menu | ControlType::ToolBar | ControlType::StatusBar));
        }
        up = walker.get_parent(&p).ok();
    }
    false
}

/// Where to click an entry of such a menu, with the menus above it opened first. None when it has
/// no place of its own in the window, such as one that did not fit on a tool bar.
fn open_to(auto: &UIAutomation, d: &win::Desktop, own: windows_sys::Win32::Foundation::HWND, e: &UIElement, levels: usize) -> Result<Option<(i32, i32)>> {
    // A closed menu gives its entries a place of a pixel or none.
    let place = || {
        let r = e.get_bounding_rectangle().ok().filter(|r| r.get_width() > 3 && r.get_height() > 3)?;
        let at = (r.get_left() + r.get_width() / 2, r.get_top() + r.get_height() / 2);
        let over = || win::top_window_at(d, at.0, at.1).is_some_and(|top| top == own || (win::is_popup(top) && win::belongs_to(top, own)));
        (over() || (win::raise(own) && over())).then_some(at)
    };
    if let Some(at) = place() {
        return Ok(Some(at));
    }
    let walker = auto.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
    let mut up = walker.get_parent(e).ok();
    while let Some(p) = up.take() {
        let kind = p.get_control_type().ok();
        if kind == Some(ControlType::MenuItem) && levels > 0 {
            let Some((x, y)) = open_to(auto, d, own, &p, levels - 1)? else { break };
            win::post_click(d, x, y, win::Button::Left, 1)?;
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(1500) {
                std::thread::sleep(Duration::from_millis(50));
                if let Some(at) = place() {
                    return Ok(Some(at));
                }
            }
            break;
        }
        if kind == Some(ControlType::Menu) {
            up = walker.get_parent(&p).ok();
        }
    }
    Ok(None)
}

/// UI Automation and window messages also change a control that is out of a user's reach.
fn takes_input(hwnd: i64, n: &Node) -> Result<()> {
    if let Some(why) = win::held(win::hwnd(hwnd)) {
        bail!("{why}");
    }
    if !n.enabled {
        bail!("{:?} ({}) is switched off now, so nothing was done", n.name, n.control_type);
    }
    Ok(())
}

/// Press an element the way its control expects: Invoke, Toggle, Select or Expand. Some programs
/// answer only when the dialog that the press opened has closed again, so a dialog is an answer too.
pub fn invoke(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, search: &Search) -> Result<Value> {
    let d = win::open_desktop(desktop)?;
    let pid = win::window_pid(win::hwnd(hwnd)).0;
    let own = win::root_of(win::hwnd(hwnd));
    let free: Vec<_> = win::top_windows(&d).into_iter().filter(|h| win::window_pid(*h).0 == pid && (*h == own || win::has_caption(*h)) && win::enabled(*h)).collect();
    search.start(hwnd)?;
    let (tell, answer) = mpsc::channel();
    let (name, found, s) = (desktop.to_string(), tell.clone(), search.clone());
    std::thread::spawn(move || {
        let r = invoke_and_wait(&name, hwnd, sel, max_depth, s.clone(), move |n| drop(found.send(Err(n.clone()))));
        s.over(&name);
        let _ = tell.send(Ok(r));
    });
    let (mut pressed, mut held) = (None, None);
    loop {
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(r)) => {
                let mut r = r?;
                let off = || free.iter().copied().filter(|h| win::is_window(*h) && !win::enabled(*h));
                let open = || off().find_map(win::dialog_of);
                // Revit starts the command of a press up to a second after it answered, and first
                // switches its window off, then opens the dialog.
                let (t0, mut quiet, revit) = (Instant::now(), Instant::now(), crate::look::is_revit(&win::info(own, 0)));
                while revit && open().is_none() && quiet.elapsed() < Duration::from_secs(1) && t0.elapsed() < Duration::from_secs(3) {
                    let asked = Instant::now();
                    if off().next().is_some() || !win::answers(own) || asked.elapsed() > Duration::from_millis(50) {
                        quiet = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if let Some(dialog) = open() {
                    r["dialog"] = json!(win::title(dialog));
                }
                return Ok(r);
            }
            Ok(Err(n)) => pressed = Some(n),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("UI Automation thread panicked"),
            Err(_) => search.give_up(desktop)?,
        }
        let Some(n) = &pressed else { continue };
        let Some(h) = free.iter().find(|h| win::is_window(**h) && !win::enabled(**h)) else {
            held = None;
            continue;
        };
        // A short while for the answer of those that do give one.
        if held.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(400) {
            let Some(dialog) = win::dialog_of(*h).map(win::title) else {
                return Ok(json!({"done": "invoke", "element": n, "note": "it was pressed, and its window takes no input now: the program is at work, or shows a dialog. Take a screenshot"}));
            };
            return Ok(json!({"done": "invoke", "element": n, "dialog": dialog, "note": "it opened a dialog, and the program waits for that; if workspace_ui_* steps cannot reach the dialog, answer it with a key or a click"}));
        }
    }
}

/// Classic buttons and those of Windows Forms, check boxes and radio buttons too. UIA's own press
/// of a Windows Forms check box takes 2 s on this desktop, and no menu of the window opens after it.
fn takes_bm_click(control_type: &str, class_name: &str) -> bool {
    class_name == "Button" || (class_name.contains(".BUTTON.") && matches!(control_type, "Button" | "CheckBox" | "RadioButton"))
}

fn invoke_and_wait(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, s: Search, pressing: impl Fn(&Node) + Send + 'static) -> Result<Value> {
    let d = win::open_desktop(desktop)?;
    on_desktop(desktop, move |auto| {
        let t0 = Instant::now();
        let (e, n) = pick(auto, hwnd, &sel, max_depth, &s)?;
        let find_ms = t0.elapsed().as_millis() as u64;
        let top = win::root_of(win::hwnd(hwnd));
        takes_input(hwnd, &n)?;
        pressing(&n);
        // Classic Win32 buttons: a posted BM_CLICK is instant; UIA Invoke waits on the dialog.
        if takes_bm_click(&n.control_type, &n.class_name) {
            if let Ok(h) = e.get_native_window_handle() {
                let raw: isize = h.into();
                if raw != 0 && win::press_button(raw as _) {
                    return Ok(json!({"done": "bm_click", "element": n}));
                }
            }
        }
        // A classic menu says that it was invoked, and stays as it was; the title bar takes 2 s.
        let frame = n.control_type == "MenuItem" || matches!(n.automation_id.as_str(), "Minimize-Restore" | "Maximize-Restore" | "Close");
        if frame && n.class_name.is_empty() && win::press_frame(win::hwnd(hwnd), n.x + n.width / 2, n.y + n.height / 2)? {
            return Ok(json!({"done": "click", "element": n, "find_ms": find_ms}));
        }
        // A menu or a tool bar of Windows Forms takes no more questions while a dialog is open that
        // it opened as an answer to one, so nobody could answer that dialog. A click has no answer.
        if n.class_name.is_empty() && matches!(n.control_type.as_str(), "MenuItem" | "Button" | "SplitButton") && in_tool_strip(auto, &e) {
            if let Some((x, y)) = open_to(auto, &d, top, &e, 4)? {
                win::post_click(&d, x, y, win::Button::Left, 1)?;
                return Ok(json!({"done": "click", "element": n, "find_ms": find_ms, "total_ms": t0.elapsed().as_millis() as u64}));
            }
        }
        // An entry of a classic list box says it can be invoked and then does nothing, and UIA's
        // Select is not taken by a list that allows several: the dialog went on with what was
        // selected before. The list's own messages are. Lists without a window of their own (WPF,
        // web pages) take Select.
        let list = (n.control_type == "ListItem").then(|| auto.get_control_view_walker().and_then(|w| w.get_parent(&e)).ok()).flatten().filter(|p| p.get_classname().is_ok_and(|c| c.to_ascii_lowercase().contains("listbox")));
        if let Some(list) = list {
            let h = win::hwnd(list.get_native_window_handle().map(Into::<isize>::into).unwrap_or(0) as i64);
            if !n.enabled || (!h.is_null() && !(win::enabled(h) && win::enabled(win::root_of(h)))) {
                bail!("{:?} is in a list that is switched off now, so nothing was selected", n.name);
            }
            let at = if h.is_null() { None } else { place_among(auto, &list, &e).filter(|at| *at < win::list_length(h)) };
            match at {
                Some(at) if win::select_entry(h, at) => {}
                Some(_) if n.width > 0 && n.height > 0 => bail!("the list did not select {:?}; click it instead ({}, {})", n.name, n.x + n.width / 2, n.y + n.height / 2),
                Some(_) => bail!("the list did not select {:?}; scroll to it and click it instead", n.name),
                None if !h.is_null() && win::list_length(h) > 0 => bail!("the place of {:?} in its list is not clear; click it instead", n.name),
                None => match e.get_pattern::<UISelectionItemPattern>() {
                    Ok(p) => p.select().map_err(|err| anyhow!("{err}"))?,
                    Err(_) => return Ok(json!({"done": press(&e, &n)?, "element": n, "find_ms": find_ms})),
                },
            }
            return Ok(json!({"done": "select", "element": n, "find_ms": find_ms}));
        }
        let how = press(&e, &n)?;
        let mut out = json!({"done": how, "element": n, "find_ms": find_ms, "total_ms": t0.elapsed().as_millis() as u64});
        if closed_again(&e, how) {
            out["note"] = json!(CLOSED_AGAIN);
        }
        Ok(out)
    })
}

pub fn set_value(desktop: &str, hwnd: i64, sel: Selector, value: String, max_depth: usize, search: &Search) -> Result<Value> {
    let s = search.clone();
    searching(desktop, hwnd, search, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth, &s)?;
        takes_input(hwnd, &n)?;
        // Classic Win32 edit boxes: window messages are instant; UIA SetValue waits on the dialog.
        if n.class_name.to_ascii_lowercase().contains("edit") {
            if let Ok(h) = e.get_native_window_handle() {
                let raw: isize = h.into();
                if raw != 0 && win::enter_text(raw as _, &value) {
                    return Ok(json!({"done": "settext", "element": n, "value_now": win::get_text(raw as _)}));
                }
            }
        }
        if let Ok(p) = e.get_pattern::<UIValuePattern>() {
            p.set_value(&value).map_err(|err| anyhow!("{err}"))?;
            let now = p.get_value().unwrap_or_default();
            return Ok(json!({"done": "value", "element": n, "value_now": now}));
        }
        if n.control_type == "Text" {
            bail!("{:?} is a label, and no control has that name; workspace_ui_tree shows the field beside it (control_type Edit) and its automation_id", n.name);
        }
        if let Ok(h) = e.get_native_window_handle() {
            let raw: isize = h.into();
            if raw != 0 && win::enter_text(raw as _, &value) {
                return Ok(json!({"done": "settext", "element": n}));
            }
        }
        Err(anyhow!("element {:?} ({}) takes no value; focus it and use workspace_type_text", n.name, n.control_type))
    })
}

pub fn read(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, search: &Search) -> Result<Value> {
    let s = search.clone();
    searching(desktop, hwnd, search, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth, &s)?;
        let value = e.get_pattern::<UIValuePattern>().ok().and_then(|p| p.get_value().ok());
        let toggled = e.get_pattern::<UITogglePattern>().ok().and_then(|p| p.get_toggle_state().ok()).map(|s| format!("{s:?}"));
        Ok(json!({"element": n, "value": value, "toggle_state": toggled, "help": e.get_help_text().unwrap_or_default()}))
    })
}

pub fn focus(desktop: &str, hwnd: i64, sel: Selector, max_depth: usize, search: &Search) -> Result<Value> {
    let s = search.clone();
    searching(desktop, hwnd, search, move |auto| {
        let (e, n) = pick(auto, hwnd, &sel, max_depth, &s)?;
        if n.control_type == "Text" && !e.is_keyboard_focusable().unwrap_or(false) {
            bail!("{:?} is a label, which takes no keys, and no control has that name; workspace_ui_tree shows the field beside it (control_type Edit) and its automation_id", n.name);
        }
        let asked = e.set_focus();
        // On a desktop that nobody looks at, UI Automation reports success and the focus stays where
        // it was. A control with a window of its own can be given the keyboard, and asked for it.
        let raw: isize = e.get_native_window_handle().map(Into::into).unwrap_or(0);
        if raw == 0 || win::root_of(raw as _) == raw as _ {
            asked.map_err(|err| anyhow!("{err}"))?;
            let sure = e.has_keyboard_focus().unwrap_or(false);
            return Ok(if sure { json!({"focused": n}) } else { json!({"focused": n, "note": "the program did not confirm that it has the keyboard: look after the next keys, or use ui_set_value"}) });
        }
        let has = || {
            let now = win::focus_of(raw as _);
            now as isize == raw || win::children(raw as _).contains(&now)
        };
        if !has() {
            win::focus_control(raw as _);
        }
        if !has() {
            bail!("{:?} ({}) did not take the keyboard: click it ({}, {}), or use ui_set_value", n.name, n.control_type, n.x + n.width / 2, n.y + n.height / 2);
        }
        Ok(json!({"focused": n, "control_id": raw as i64}))
    })
}


/// The selected text of a control through UI Automation's TextPattern (no clipboard).
pub fn selection_text(desktop: &str, control: i64) -> Result<String> {
    on_desktop(desktop, move |auto| {
        let e = auto.element_from_handle(Handle::from(control as isize)).map_err(|e| anyhow!("control not reachable by UI Automation: {e}"))?;
        // WPF fields have no window of their own: the one with the keyboard is somewhere below.
        let inner = || {
            let cond = auto.create_property_condition(UIProperty::HasKeyboardFocus, true.into(), None).ok()?;
            e.find_first(TreeScope::Subtree, &cond).ok()?.get_pattern::<UITextPattern>().ok()
        };
        let tp = e.get_pattern::<UITextPattern>().ok().or_else(inner).ok_or_else(|| anyhow!("the control with the keyboard does not show its text; read a field with workspace_ui_read or a ui_read step instead"))?;
        let mut out = String::new();
        for r in tp.get_selection().map_err(|e| anyhow!("{e}"))? {
            out.push_str(&r.get_text(-1).map_err(|e| anyhow!("{e}"))?);
        }
        Ok(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW, PostQuitMessage, TranslateMessage, MSG, WM_APP, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE};

    const GROUPS: i32 = 12;
    const PER_GROUP: i32 = 30;

    /// Do something with a window that has the title of Revit's, on its desktop.
    fn in_revit(name: &str, f: impl FnOnce(crate::testkit::Workspace, i64) + Send + 'static) {
        use crate::testkit::{Window, Workspace, WPF};
        let ws = Workspace::start(name);
        let desktop = ws.desktop();
        let window = Window::with(&desktop, WPF, true, |h| {
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(h, win::wide("Autodesk Revit 2027 - test").as_ptr()) };
        });
        let hwnd = window.hwnd as i64;
        win::on_desktop(&desktop, move || f(ws, hwnd)).unwrap();
    }

    #[test]
    fn a_search_opens_no_menu_while_the_agent_may_not_act() {
        if crate::testkit::on_wine() {
            return;
        }
        in_revit("halted", |ws, hwnd| {
            let search = Search::new(&ws.id);
            assert!(search.quicken(hwnd) && win::in_menu(win::hwnd(hwnd)));
            search.slow_down(hwnd).unwrap();
            assert!(!win::in_menu(win::hwnd(hwnd)));
            // As a pause does.
            let mut m = crate::ws::load(&ws.id).unwrap();
            m.stopped = true;
            crate::ws::save(&m).unwrap();
            assert!(!search.quicken(hwnd) && !win::in_menu(win::hwnd(hwnd)));
        });
    }

    #[test]
    fn a_search_that_was_given_up_or_panicked_leaves_no_menu() {
        if crate::testkit::on_wine() {
            return;
        }
        in_revit("leaves", |ws, hwnd| {
            let h = win::hwnd(hwnd);
            let search = Search::within(&ws.id, Duration::ZERO);
            assert!(search.quicken(hwnd) && win::in_menu(h));
            std::thread::sleep(LEAST + Duration::from_millis(1100));
            let e = search.give_up(&ws.desktop()).unwrap_err().to_string();
            assert!(e.contains("more than 1 s") && e.contains("nothing was pressed"), "{e}");
            assert!(!win::in_menu(h) && !win::search_menu(h));
            assert!(search.found().is_err() && !search.quicken(hwnd), "nor does the thread that is left");

            let search = Search::new(&ws.id);
            let s = search.clone();
            let r = searching(&ws.desktop(), hwnd, &search, move |_| -> Result<()> {
                assert!(s.quicken(hwnd) && win::in_menu(win::hwnd(hwnd)));
                panic!("as a search might");
            });
            assert!(r.is_err_and(|e| e.to_string().contains("panicked")));
            assert!(!win::in_menu(h) && !win::search_menu(h));
        });
    }

    #[test]
    fn a_window_has_one_search_at_a_time() {
        let (id, hwnd) = ("none", 77);
        let first = Search::new(id);
        first.start(hwnd).unwrap();
        Search::new(id).start(78).unwrap();
        let t0 = Instant::now();
        let e = Search::within(id, Duration::ZERO).start(hwnd).unwrap_err();
        assert!(e.is::<NotFound>() && e.to_string().contains("nothing was pressed"), "{e}");
        assert!(t0.elapsed() >= LEAST && t0.elapsed() < SEARCH, "{:?}", t0.elapsed());
        first.over("");
        Search::new(id).start(hwnd).unwrap();
    }

    /// A window of nested classic controls on its own thread, so every UIA call has to be
    /// answered by another thread's message loop, as with a real app.
    struct Win(i64, Option<std::thread::JoinHandle<()>>);

    impl Win {
        fn open() -> Win {
            let (tx, rx) = mpsc::channel();
            let t = std::thread::spawn(move || unsafe {
                let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
                let child = |class: &str, text: &str, x: i32, y: i32, id: usize, parent| CreateWindowExW(0, w(class).as_ptr(), w(text).as_ptr(), WS_CHILD | WS_VISIBLE, x, y, 60, 18, parent, id as _, std::ptr::null_mut(), std::ptr::null());
                let top = CreateWindowExW(0, w("Static").as_ptr(), w("uia search test").as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 0, 0, 900, 700, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
                for g in 0..GROUPS {
                    let pane = CreateWindowExW(0, w("Static").as_ptr(), w(&format!("pane {g}")).as_ptr(), WS_CHILD | WS_VISIBLE, g * 70, 20, 68, 650, top, (9000 + g) as _, std::ptr::null_mut(), std::ptr::null());
                    for i in 0..PER_GROUP {
                        child("Button", &format!("Button {g}-{i}"), 0, i * 20, (1000 + g * 100 + i) as usize, pane);
                    }
                    child("Button", "Shared", 0, 620, 500, pane);
                }
                // Same name, one level up, created last: the shallowest match must come first.
                child("Button", "Shared", 0, 0, 501, top);
                tx.send(top as isize as i64).unwrap();
                let mut m: MSG = std::mem::zeroed();
                while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
                    if m.message == WM_APP {
                        DestroyWindow(top);
                        PostQuitMessage(0);
                        continue;
                    }
                    TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            });
            Win(rx.recv().unwrap(), Some(t))
        }
    }

    impl Drop for Win {
        fn drop(&mut self) {
            unsafe { PostMessageW(self.0 as isize as _, WM_APP, 0, 0) };
            let _ = self.1.take().unwrap().join();
        }
    }

    fn sel(name: Option<&str>, contains: Option<&str>, id: Option<&str>, kind: Option<&str>) -> Selector {
        Selector { name: name.map(Into::into), name_contains: contains.map(Into::into), automation_id: id.map(Into::into), control_type: kind.map(Into::into), ..Default::default() }
    }

    #[test]
    fn a_check_box_of_windows_forms_is_pressed_by_message() {
        let forms = "WindowsForms10.BUTTON.app.0.34f5582_r6_ad1";
        for (control_type, class_name, by_message) in [("CheckBox", forms, true), ("RadioButton", forms, true), ("Button", forms, true), ("CheckBox", "Button", true), ("Group", forms, false), ("CheckBox", "CheckBox", false)] {
            assert_eq!(takes_bm_click(control_type, class_name), by_message, "{control_type} {class_name}");
        }
    }

    #[test]
    fn control_type_names() {
        assert_eq!(control_type_id("Button"), Some(50000));
        assert_eq!(control_type_id("tabitem"), Some(50019));
        assert_eq!(control_type_id("ButtonControl"), Some(50000));
        assert_eq!(control_type_id("nonsense"), None);
    }

    #[test]
    fn innermost_box() {
        let n = |x, y, width, height| Node { name: String::new(), control_type: String::new(), automation_id: String::new(), class_name: String::new(), x, y, width, height, enabled: true, depth: 0 };
        let v = [n(0, 0, 100, 100), n(10, 10, 20, 20), n(10, 10, 20, 20), n(200, 0, 5, 5), n(12, 12, 0, 0)];
        assert_eq!(innermost(&v, 12, 12), Some(2));
        assert_eq!(innermost(&v, 30, 30), Some(0), "right and bottom edges are outside");
        assert_eq!(innermost(&v, 150, 50), None);
    }

    #[test]
    fn a_field_is_taken_before_the_label_of_the_same_name() {
        let n = |kind: &str, depth| ((), Node { name: "Notes".into(), control_type: kind.into(), automation_id: String::new(), class_name: String::new(), x: 0, y: 0, width: 1, height: 1, enabled: true, depth });
        let mut found = [n("Text", 1), n("Edit", 1), n("Button", 2), n("Text", 3)];
        labels_last(&mut found);
        assert_eq!(found.each_ref().map(|(_, n)| (n.control_type.as_str(), n.depth)), [("Edit", 1), ("Button", 2), ("Text", 1), ("Text", 3)]);
    }

    #[test]
    fn search_agrees_with_the_walk() {
        // Wine has neither string property conditions nor a tree walker.
        if crate::testkit::on_wine() {
            println!("skipped: Wine's UI Automation cannot search or walk");
            return;
        }
        if !crate::testkit::alone("uia::tests::search_agrees_with_the_walk") {
            return;
        }
        let win = Win::open();
        let h = win.0;
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            let auto = UIAutomation::new_direct().unwrap();
            tune(&auto);
            let root = root_of(&auto, h).unwrap();
            let time = Search { until: Instant::now() + Duration::from_secs(60), ..Search::new("") };
            let reach = Reach { max_depth: 30, max_nodes: 6000, search: &time, menu: false };
            let key = |v: &[(UIElement, Node)]| v.iter().map(|(_, n)| (n.name.clone(), n.automation_id.clone(), n.control_type.clone(), n.depth)).collect::<Vec<_>>();
            let cases = [
                ("last button", sel(Some("button 11-29"), None, None, None), 1),
                ("by contains and type", sel(None, Some("UTTON 3-1"), None, Some("button")), 11),
                ("shared, two depths", sel(Some("Shared"), None, None, Some("Button")), GROUPS as usize + 1),
                ("nothing", sel(Some("not here"), None, None, None), 0),
            ];
            for (what, s, count) in cases {
                let t = Instant::now();
                let fast = search(&auto, &root, &s, reach).unwrap();
                let fast_ms = t.elapsed().as_secs_f64() * 1000.0;
                let t = Instant::now();
                let slow = walk_find(&auto, &root, &s, reach, 25).unwrap();
                let slow_ms = t.elapsed().as_secs_f64() * 1000.0;
                println!("{what}: {} matches, search {fast_ms:.1} ms, walk {slow_ms:.1} ms", fast.len());
                assert_eq!(fast.len(), count, "{what}");
                assert_eq!(key(&fast), key(&slow), "{what}");
            }
            let shared = search(&auto, &root, &sel(Some("Shared"), None, None, None), reach).unwrap();
            assert!(shared[0].1.depth < shared[1].1.depth, "the shallowest match comes first");
            assert_eq!(search(&auto, &root, &sel(Some("Shared"), None, None, None), Reach { max_depth: shared[0].1.depth, ..reach }).unwrap().len(), 1, "max_depth limits the search");
        })
        .join()
        .unwrap();
    }
}

//! See the drawing area of a program that draws it with the GPU.
//!
//! Direct3D presents nothing on a desktop nobody looks at, so Revit's drawing area is blank in
//! every kind of window capture. Revit can still draw it: Export Image renders the visible part
//! of the window to a file, at the size asked for. look() runs that export in the hidden Revit
//! and puts the picture back where the drawing area is, so one image shows the ribbon, the
//! palettes and the drawing, all in workspace pixels.

use crate::win::{self, WinInfo};
use crate::ws;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::HWND;

/// A picture to paint over one window's drawing area while the workspace is composed.
pub struct Fill {
    pub window_id: i64,
    pub x: i32,
    pub y: i32,
    pub image: image::RgbaImage,
}

/// The last picture of the drawing, for the viewer: where it belongs and which view it shows.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Clone, Debug)]
struct Kept {
    window_id: i64,
    title: String,
    area: (i32, i32, i32, i32),
}

const KEPT_WIDTH: u32 = 1600;

/// Keep a small copy of the picture next to the workspace. The viewer cannot ask Revit for one
/// itself, because the export would run into the agent's own work.
fn keep(id: &str, w: &WinInfo, area: (i32, i32, i32, i32), img: &image::RgbaImage) {
    let k = (KEPT_WIDTH as f64 / img.width() as f64).min(1.0);
    let small = image::imageops::resize(img, ((img.width() as f64 * k) as u32).max(1), ((img.height() as f64 * k) as u32).max(1), image::imageops::FilterType::Triangle);
    let dir = ws::dir(id);
    let tmp = dir.join("drawing.tmp.png");
    if small.save(&tmp).is_ok() && std::fs::rename(&tmp, dir.join("drawing.png")).is_ok() {
        let kept = Kept { window_id: w.window_id, title: w.title.clone(), area };
        let tmp = dir.join("drawing.tmp.json");
        let _ = std::fs::write(&tmp, serde_json::to_string(&kept).unwrap_or_default()).and_then(|()| std::fs::rename(&tmp, dir.join("drawing.json")));
    }
}

/// The kept picture, read again only when a newer one is there.
#[derive(Default)]
pub struct Drawing {
    read: Option<std::time::SystemTime>,
    kept: Option<(Kept, Fill)>,
}

impl Drawing {
    /// The picture for this Revit window, unless it now shows another view or another size.
    pub fn fill(&mut self, id: &str, w: &WinInfo) -> Option<&Fill> {
        let dir = ws::dir(id);
        let at = std::fs::metadata(dir.join("drawing.json")).and_then(|m| m.modified()).ok()?;
        if self.read != Some(at) {
            self.kept = (|| {
                let kept: Kept = serde_json::from_str(&std::fs::read_to_string(dir.join("drawing.json")).ok()?).ok()?;
                let (x, y, cw, ch) = kept.area;
                let img = image::open(dir.join("drawing.png")).ok()?.to_rgba8();
                let image = image::imageops::resize(&img, cw.max(1) as u32, ch.max(1) as u32, image::imageops::FilterType::Triangle);
                Some((kept.clone(), Fill { window_id: kept.window_id, x, y, image }))
            })();
            self.read = self.kept.as_ref().map(|_| at);
        }
        let (kept, fill) = self.kept.as_ref()?;
        let same_view = kept.window_id == w.window_id && kept.title == w.title;
        (same_view && canvases(win::hwnd(w.window_id)).iter().any(|h| win::client_rect(*h) == kept.area)).then_some(fill)
    }
}

/// Part of the drawing area to enlarge, in workspace pixels.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub struct Looked {
    pub shot: ws::Shot,
    pub detail: Value,
}

// Control ids of Revit's Export Image dialog; the same in every language.
const NAME: i32 = 2539;
const VISIBLE_PART: i32 = 2541;
const FIT_TO: i32 = 2543;
const PIXELS: i32 = 2549;
const HORIZONTAL: i32 = 2588;
const SHADED_FORMAT: i32 = 2546;
const LINE_FORMAT: i32 = 2547;
const HIDE: [i32; 3] = [2550, 2551, 2552]; // reference planes, crop boundaries, scope boxes
const OK: i32 = 1;
const CANCEL: i32 = 2;

const EXPORT_COMMAND: &str = "ID_FILE_PRINT_TO_IMAGE";
const MAX_PIXELS: i32 = 7_000;

/// The drawing areas a Revit main window shows, largest first; several when views are tiled.
pub fn canvases(top: HWND) -> Vec<HWND> {
    let area = |h: &HWND| {
        let r = win::client_rect(*h);
        (r.2 as i64) * (r.3 as i64)
    };
    let mut all: Vec<HWND> = win::children(top)
        .into_iter()
        .filter(|h| win::class(*h).starts_with("AfxFrameOrView") && win::shown(*h))
        .filter(|h| {
            let r = win::client_rect(*h);
            r.2 > 200 && r.3 > 150
        })
        .collect();
    all.sort_by_key(|h| std::cmp::Reverse(area(h)));
    all
}

/// Revit draws the active view: a picture of another shape belongs to another drawing area.
fn same_shape(img: (u32, u32), area: (i32, i32)) -> bool {
    let (a, b) = (img.0 as f64 / img.1.max(1) as f64, area.0 as f64 / area.1.max(1) as f64);
    (a / b - 1.0).abs() < 0.02
}

pub fn is_revit(w: &WinInfo) -> bool {
    w.title.starts_with("Autodesk Revit") && w.class.starts_with("HwndWrapper[")
}

/// "Autodesk Revit LT 2027.3 - [house - Floor Plan: 1]" -> "Autodesk Revit LT 2027", the name of its settings folder.
pub fn product_of(title: &str) -> Option<String> {
    let head = title.split(" - ").next()?;
    let at = head.find(|c: char| c.is_ascii_digit())?;
    let year: String = head[at..].chars().take_while(|c| c.is_ascii_digit()).collect();
    (year.len() == 4).then(|| format!("{}{}", &head[..at], year))
}

/// The first shortcut of a command in Revit's KeyboardShortcuts.xml.
pub fn shortcut_in(xml: &str, command: &str) -> Option<String> {
    let needle = format!("CommandId=\"{command}\"");
    let item = xml.split("<ShortcutItem ").find(|i| i.contains(&needle))?;
    let item = item.split("/>").next()?;
    letters_of(item.split("Shortcuts=\"").nth(1)?.split('"').next()?)
}

fn shortcuts_file(title: &str) -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var("APPDATA").ok()?).join("Autodesk").join("Revit");
    Some(base.join(product_of(title)?).join("KeyboardShortcuts.xml"))
}

/// A command of Revit with the keys that start it, from the user's own keyboard settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub id: String,
    pub name: String,
    /// Letters typed one after another ("VG"), or a chord or function key as "ctrl+b", "f9".
    pub keys: Option<String>,
    /// Other commands with the same keys: Revit decides by the situation which one runs.
    pub also: Vec<String>,
}

/// The keys to press out of a Shortcuts attribute ("PP#Ctrl+1#Fn9"): letters first, since they
/// need no modifier.
fn keys_of(shortcuts: &str) -> Option<String> {
    letters_of(shortcuts).or_else(|| {
        shortcuts.split('#').map(str::trim).find_map(|k| {
            let key = function_key(k).map(|n| format!("f{n}")).unwrap_or_else(|| k.to_ascii_lowercase());
            let last = key.rsplit('+').next().unwrap_or("");
            (key.len() > 1 && key.split('+').all(|p| win::vk(p).is_some()) && !last.is_empty()).then_some(key)
        })
    })
}

fn letters_of(shortcuts: &str) -> Option<String> {
    shortcuts.split('#').map(str::trim).find(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()) && function_key(s).is_none()).map(String::from)
}

/// Revit writes F9 as "Fn9".
fn function_key(k: &str) -> Option<u8> {
    k.strip_prefix("Fn").and_then(|n| n.parse().ok())
}

fn plain(xml: &str) -> String {
    let s = xml.replace("&#xA;", " ").replace("&#xD;", " ").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn commands_in(xml: &str) -> Vec<Command> {
    xml.split("<ShortcutItem ")
        .skip(1)
        .filter_map(|item| {
            let item = item.split("/>").next()?;
            let get = |k: &str| item.split(&format!("{k}=\"")).nth(1).and_then(|v| v.split('"').next()).map(plain);
            let id = get("CommandId")?;
            Some(Command { name: get("CommandName").unwrap_or_default(), keys: get("Shortcuts").and_then(|k| keys_of(&k)), also: vec![], id })
        })
        .collect()
}

/// The one command meant by an id ("ID_EXPORT_PDF"), a name ("Project Information") or words
/// that are all in its name or id ("export pdf"). With exact, or for anything written like an
/// id, only the id counts. Several fits are refused, whether or not they have a shortcut.
fn command_in(xml: &str, what: &str, exact: bool) -> Result<Command> {
    let all = commands_in(xml);
    let words = |s: &str| -> Vec<String> { s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect() };
    let want = words(what);
    if want.is_empty() {
        bail!("command needs a name or an id");
    }
    // One command can carry several names: "3D View; Default 3D View", "Schedules:Sheet List".
    let named = |c: &Command| c.name.split(';').any(|n| words(n) == want || n.rsplit(':').next().is_some_and(|last| words(last) == want));
    let has_words = |c: &Command| {
        let have = words(&format!("{} {}", c.name, c.id));
        want.iter().all(|w| have.contains(w))
    };
    let mut fits: Vec<&Command> = all.iter().filter(|c| c.id.eq_ignore_ascii_case(what.trim())).collect();
    let by_id = exact || what.trim().to_ascii_uppercase().starts_with("ID_");
    if fits.is_empty() && !by_id {
        fits = all.iter().filter(|c| named(c)).collect();
    }
    if fits.is_empty() && !by_id {
        fits = all.iter().filter(|c| has_words(c)).collect();
    }
    let Some(first) = fits.first() else {
        let near: Vec<&Command> = all.iter().filter(|c| c.keys.is_some() && words(&format!("{} {}", c.name, c.id)).iter().any(|w| w.len() > 3 && want.contains(w))).collect();
        if near.is_empty() {
            bail!("Revit has no command named {what:?}")
        }
        bail!("Revit has no command named {what:?}. Close to it: {}", listed(&near))
    };
    if fits.iter().all(|c| c.keys.is_none()) {
        bail!("no keyboard shortcut is set for {}. Press its button by position, or set one in View > User Interface > Keyboard Shortcuts", listed(&fits));
    }
    if fits.iter().any(|c| c.keys != first.keys) {
        bail!("{what:?} fits several commands: {}. Give the id", listed(&fits));
    }
    let mut c = (*first).clone();
    c.also = all.iter().filter(|o| o.keys == c.keys && o.id != c.id && o.name != c.name).map(|o| format!("{} ({})", o.name, o.id)).collect();
    Ok(c)
}

fn listed(c: &[&Command]) -> String {
    let more = if c.len() > 12 { format!(", and {} more", c.len() - 12) } else { String::new() };
    c.iter().take(12).map(|c| format!("{} ({}, {})", c.name, c.id, c.keys.as_deref().unwrap_or("no shortcut"))).collect::<Vec<_>>().join(", ") + &more
}

/// The command of the Revit with this window title.
pub fn command(title: &str, what: &str, exact: bool) -> Result<Command> {
    let f = shortcuts_file(title).ok_or_else(|| anyhow!("cannot tell the Revit version from the window title {title:?}"))?;
    let xml = std::fs::read_to_string(&f).map_err(|e| anyhow!("Revit's keyboard settings are not readable ({}): {e}. Revit writes that file the first time shortcuts are changed: View > User Interface > Keyboard Shortcuts, assign one, OK", f.display()))?;
    command_in(&xml, what, exact)
}

fn export_shortcut(title: &str) -> Result<String> {
    let f = shortcuts_file(title).ok_or_else(|| anyhow!("cannot tell the Revit version from the window title {title:?}"))?;
    std::fs::read_to_string(&f)
        .ok()
        .and_then(|x| shortcut_in(&x, EXPORT_COMMAND))
        .ok_or_else(|| anyhow!("Revit has no keyboard shortcut for File > Export > Images and Animations > Image. Give it one (command {EXPORT_COMMAND}) in {} while Revit is closed, or in View > User Interface > Keyboard Shortcuts, then look again", f.display()))
}

fn wait_for<T>(ms: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if t0.elapsed() > Duration::from_millis(ms) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn dialogs(d: &win::Desktop, pid: u32) -> Vec<WinInfo> {
    win::list_windows(d, false).into_iter().filter(|w| w.pid == pid && w.class == "#32770").collect()
}

fn newest_picture(dir: &Path, stem: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with(stem)).unwrap_or(false)
            && p.extension().and_then(|x| x.to_str()).map(|x| matches!(x.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png")).unwrap_or(false)
    })
}

/// Have Revit draw its visible drawing area to a picture of the given width.
fn export(id: &str, d: &win::Desktop, w: &WinInfo, canvas: HWND, width: i32) -> Result<image::RgbaImage> {
    let top = win::hwnd(w.window_id);
    if !win::enabled(top) {
        let open: Vec<String> = dialogs(d, w.pid).into_iter().map(|x| x.title).collect();
        bail!("Revit is waiting on a dialog ({}); a screenshot shows it. Finish or close it, then look again", open.join(", "));
    }
    let keys = export_shortcut(&w.title)?;
    let dir = ws::dir(id).join("looks");
    std::fs::create_dir_all(&dir)?;
    let stem = format!("look-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis()).unwrap_or(0));
    let before: Vec<i64> = dialogs(d, w.pid).iter().map(|x| x.window_id).collect();
    let turn = wait_for(5_000, || win::Turn::take(top, Duration::ZERO).filter(|_| !win::in_menu(top)))
        .ok_or_else(|| anyhow!("a menu of Revit is open and would take the shortcut {keys}, so nothing was sent. It may be open for a search of another client: look again in a moment; else close it with Escape first"))?;
    win::post_chars(canvas, &keys);
    let dlg = wait_for(8_000, || dialogs(d, w.pid).into_iter().find(|x| !before.contains(&x.window_id)))
        .ok_or_else(|| anyhow!("Revit did not open its Export Image dialog for the shortcut {keys}. A half-drawn element or an open menu can hold the keys: press Escape once, then look again. If nothing is open, the shortcut was added after this Revit started: restart it"))?;
    drop(turn);
    let h = win::hwnd(dlg.window_id);
    if win::dlg_item(h, VISIBLE_PART).is_none() || win::dlg_item(h, NAME).is_none() {
        bail!("Revit opened {:?} instead of the Export Image dialog; read it with a screenshot", dlg.title);
    }
    let press = |c: i32| win::dlg_item(h, c).map(win::send_click).is_some();
    press(VISIBLE_PART);
    press(FIT_TO);
    press(HORIZONTAL);
    for c in HIDE {
        if let Some(b) = win::dlg_item(h, c) {
            if win::checked(b) {
                win::send_click(b);
            }
        }
    }
    for c in [SHADED_FORMAT, LINE_FORMAT] {
        if let Some(b) = win::dlg_item(h, c) {
            let now = win::get_text(b);
            if !(now.starts_with("JPEG") || now.starts_with("PNG")) {
                win::choose(h, b, c, "JPEG (lossless)");
            }
        }
    }
    let field = |c: i32, v: &str| win::dlg_item(h, c).map(|b| win::set_text(b, v)).unwrap_or(false);
    if !field(PIXELS, &width.to_string()) || !field(NAME, &dir.join(&stem).to_string_lossy()) {
        press(CANCEL);
        bail!("the Export Image dialog did not take the size or the file name");
    }
    win::dlg_item(h, OK).map(win::press_button).ok_or_else(|| anyhow!("the Export Image dialog has no OK button"))?;
    let picture = wait_for(60_000, || {
        if win::is_window(h) && win::shown(h) {
            return None;
        }
        let p = newest_picture(&dir, &stem)?;
        // A file still being written decodes with its lower part missing.
        let size = std::fs::metadata(&p).ok()?.len();
        std::thread::sleep(Duration::from_millis(40));
        if size == 0 || std::fs::metadata(&p).ok()?.len() != size {
            return None;
        }
        let img = image::open(&p).ok()?;
        Some((p, img.to_rgba8()))
    });
    let (p, img) = picture.ok_or_else(|| {
        let open: Vec<String> = dialogs(d, w.pid).into_iter().map(|x| x.title).collect();
        anyhow!("Revit made no picture within 60 s{}", if open.is_empty() { String::new() } else { format!("; it shows: {}", open.join(", ")) })
    })?;
    let _ = std::fs::remove_file(p);
    Ok(img)
}

/// Picture of the workspace with Revit's drawing in it, or of a part of the drawing enlarged.
pub fn look(id: &str, wm: &ws::WindowMatch, region: Option<Region>, max_width: Option<u32>, output_path: Option<String>) -> Result<Looked> {
    let t0 = Instant::now();
    let (m, d) = ws::open(id)?;
    let w = ws::find_windows(&m, &d, wm)?
        .into_iter()
        .find(is_revit)
        .ok_or_else(|| anyhow!("no Revit window in workspace {id}; other programs show up in workspace_screenshot"))?;
    if w.minimized {
        bail!("the Revit window is minimized; show it with workspace_show_window first");
    }
    let areas = canvases(win::hwnd(w.window_id));
    // A part to enlarge says which of several tiled views is meant.
    let middle = region.map(|r| (r.x + r.width / 2, r.y + r.height / 2));
    let inside = |h: &&HWND| {
        let (x, y, cw, ch) = win::client_rect(**h);
        middle.map(|(mx, my)| mx >= x && mx < x + cw && my >= y && my < y + ch).unwrap_or(true)
    };
    let mut canvas = *areas.iter().find(inside).or(areas.first()).ok_or_else(|| anyhow!("Revit shows no drawing area (its Home page, or a schedule view); use workspace_screenshot"))?;
    let (mut cx, mut cy, mut cw, mut ch) = win::client_rect(canvas);
    const TILED: &str = "Revit's picture is of another view than the one asked for, because several views are tiled; click the view you want or maximize it, then look again";
    let view = w.title.split_once(" - [").map(|(_, v)| v.trim_end_matches(']').to_string()).unwrap_or_default();

    if let Some(r) = region {
        let (x0, y0) = (r.x.max(cx), r.y.max(cy));
        let (x1, y1) = ((r.x + r.width).min(cx + cw), (r.y + r.height).min(cy + ch));
        if x1 - x0 < 20 || y1 - y0 < 20 {
            bail!("the part to enlarge must lie in the drawing area: x {cx}..{}, y {cy}..{}", cx + cw, cy + ch);
        }
        let zoom = (1600.0 / (x1 - x0) as f64).clamp(1.0, 8.0).min(MAX_PIXELS as f64 / cw as f64);
        let img = export(id, &d, &w, canvas, (cw as f64 * zoom).round() as i32)?;
        if !same_shape(img.dimensions(), (cw, ch)) {
            bail!(TILED);
        }
        keep(id, &w, (cx, cy, cw, ch), &img);
        let k = img.width() as f64 / cw as f64;
        let px = |v: i32| (v as f64 * k).round() as u32;
        let (ix, iy) = (px(x0 - cx).min(img.width() - 1), px(y0 - cy).min(img.height() - 1));
        let part = image::imageops::crop_imm(&img, ix, iy, px(x1 - x0).min(img.width() - ix), px(y1 - y0).min(img.height() - iy)).to_image();
        let shot = ws::save_shot(id, part, (x0, y0), k, vec![], max_width, output_path)?;
        let detail = json!({"view": view, "enlarged": {"x": x0, "y": y0, "width": x1 - x0, "height": y1 - y0}, "to_workspace": format!("x = {x0} + image_x / scale, y = {y0} + image_y / scale"), "ms": t0.elapsed().as_millis() as u64});
        return Ok(Looked { shot, detail });
    }

    let mut img = export(id, &d, &w, canvas, cw)?;
    if !same_shape(img.dimensions(), (cw, ch)) {
        canvas = *areas.iter().find(|h| {
            let r = win::client_rect(**h);
            same_shape(img.dimensions(), (r.2, r.3))
        }).ok_or_else(|| anyhow!(TILED))?;
        (cx, cy, cw, ch) = win::client_rect(canvas);
    }
    if (img.width() as i32, img.height() as i32) != (cw, ch) && (img.width() as i32 - cw).abs() + (img.height() as i32 - ch).abs() > 4 {
        img = image::imageops::resize(&img, cw as u32, ch as u32, image::imageops::FilterType::Triangle);
    }
    keep(id, &w, (cx, cy, cw, ch), &img);
    let fill = Fill { window_id: w.window_id, x: cx, y: cy, image: img };
    let shot = ws::screenshot_with(id, None, max_width, output_path, Some(&fill))?;
    let mut detail = json!({"view": view, "drawing_area": {"x": cx, "y": cy, "width": cw, "height": ch}, "ms": t0.elapsed().as_millis() as u64});
    if areas.len() > 1 {
        detail["note"] = json!("several views are tiled; only the active one is drawn, the others stay blank");
    }
    Ok(Looked { shot, detail })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_folder_comes_from_the_title() {
        assert_eq!(product_of("Autodesk Revit LT 2027.3 - [house - Floor Plan: 1]").as_deref(), Some("Autodesk Revit LT 2027"));
        assert_eq!(product_of("Autodesk Revit 2026 - [a.rvt - 3D View: {3D}]").as_deref(), Some("Autodesk Revit 2026"));
        assert_eq!(product_of("Export Image"), None);
    }

    #[test]
    fn a_picture_of_another_view_is_noticed() {
        assert!(same_shape((3318, 1699), (3319, 1700)));
        assert!(!same_shape((3318, 1699), (1600, 1700)));
    }

    #[test]
    fn shortcut_is_read_from_the_command_s_own_item() {
        let xml = r#"<Shortcuts>
  <ShortcutItem CommandName="Modify" CommandId="ID_BUTTON_SELECT" Shortcuts="MD" Paths="x" />
  <ShortcutItem CommandName="Image" CommandId="ID_FILE_PRINT_TO_IMAGE" Shortcuts="Ctrl+9#JI#XI" Paths="y" />
  <ShortcutItem CommandName="PDF" CommandId="ID_EXPORT_PDF" Paths="z" />
</Shortcuts>"#;
        assert_eq!(shortcut_in(xml, EXPORT_COMMAND).as_deref(), Some("JI"));
        assert_eq!(shortcut_in(xml, "ID_EXPORT_PDF"), None);
        assert_eq!(shortcut_in(xml, "ID_EXPORT"), None);
    }

    #[test]
    fn a_command_is_found_by_id_name_or_words_and_never_guessed() {
        let xml = r#"<Shortcuts>
  <ShortcutItem CommandName="PDF" CommandId="ID_EXPORT_PDF" Shortcuts="JP" Paths="Application Menu&gt; Export" />
  <ShortcutItem CommandName="Link &#xA;PDF" CommandId="ID_LINK_PDF" Shortcuts="JJ" Paths="x" />
  <ShortcutItem CommandName="Wall; Wall:Wall: Architectural" CommandId="ID_OBJECTS_WALL" Shortcuts="WA" Paths="x" />
  <ShortcutItem CommandName="Schedules:Sheet List" CommandId="ID_VIEW_NEW_DRAWING_LIST" Shortcuts="NL" Paths="x" />
  <ShortcutItem CommandName="Split Face" CommandId="ID_SPLIT_FACE" Shortcuts="SF" Paths="x" />
  <ShortcutItem CommandName="Split Face" CommandId="ID_SPLIT_FACE_IN_NEW_FAMILIES" Shortcuts="SF" Paths="x" />
  <ShortcutItem CommandName="Unload" CommandId="ID_UNLOAD_A" Shortcuts="U1" Paths="x" />
  <ShortcutItem CommandName="Unload" CommandId="ID_UNLOAD_B" Shortcuts="U2" Paths="x" />
  <ShortcutItem CommandName="Filter" CommandId="ID_BTN_FILTER_SELECTION" Paths="x" />
  <ShortcutItem CommandName="Finish" CommandId="ID_FINISH_GROUP" Shortcuts="FG" Paths="x" />
  <ShortcutItem CommandName="Finish" CommandId="ID_FINISH_SKETCH" Paths="x" />
  <ShortcutItem CommandName="Delete" CommandId="ID_BUTTON_DELETE" Shortcuts="DE" Paths="x" />
  <ShortcutItem CommandName="System Browser" CommandId="ID_NAVIGATOR" Shortcuts="Fn9" Paths="x" />
  <ShortcutItem CommandName="Properties" CommandId="ID_PROPERTIES" Shortcuts="Ctrl+1#PP" Paths="x" />
  <ShortcutItem CommandName="Bold" CommandId="ID_BOLD" Shortcuts="Ctrl+B" Paths="x" />
  <ShortcutItem CommandName="Remove Coping" CommandId="ID_UNCOPING" Shortcuts="RC" Paths="x" />
  <ShortcutItem CommandName="Repeat Last Command" CommandId="ID_REPEAT" Shortcuts="RC" Paths="x" />
</Shortcuts>"#;
        let keys = |w: &str| command_in(xml, w, false).map(|c| c.keys.unwrap());
        for (what, want) in [("ID_EXPORT_PDF", "JP"), ("export pdf", "JP"), ("Link PDF", "JJ"), ("pdf", "JP"), ("wall", "WA"), ("Sheet List", "NL"), ("split face", "SF"), ("system browser", "f9"), ("properties", "PP"), ("bold", "ctrl+b")] {
            assert_eq!(keys(what).unwrap(), want, "{what}");
        }
        for (what, says) in [("unload", "several"), ("finish", "several"), ("id_delete", "no command"), ("filter", "no keyboard shortcut"), ("import wall", "Close to it: Wall"), ("ID_EXPORT", "no command"), (" ", "needs")] {
            let e = keys(what).unwrap_err().to_string();
            assert!(e.contains(says), "{what}: {e}");
        }
        assert!(command_in(xml, "delete", true).is_err(), "an id is never matched as words");
        assert_eq!(command_in(xml, "ID_UNCOPING", true).unwrap().also, ["Repeat Last Command (ID_REPEAT)"]);
        assert!(command_in(xml, "split face", false).unwrap().also.is_empty());
    }
}

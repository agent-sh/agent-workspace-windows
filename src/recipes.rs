//! Batches and the recipe book.
//!
//! A batch is a list of steps run in one call, with one screenshot at the end. A recipe is a
//! batch that worked, saved with parameters, so the next time the same job is one call.
//! The agent writes and repairs recipes itself while it works.

use crate::actions::{self, Ctx};
use crate::ws::{self, Shot};
use crate::Permissions;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

pub struct BatchOut {
    pub report: Value,
    pub shots: Vec<Shot>,
    pub ok: bool,
    /// It ended because of a pause or a workspace that is stopped or gone, not by its own steps.
    pub halted: bool,
}

/// Why no further step may run now: live control is not active, or the workspace was stopped.
pub fn halted(id: &str) -> Option<String> {
    if let Some(why) = crate::server::blocked() {
        return Some(why);
    }
    match ws::load(id) {
        Ok(m) if m.stopped => Some(ws::stopped_message(&m)),
        Ok(_) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// What a step says about its own running.
#[derive(Debug, Default)]
struct Rules {
    optional: bool,
    unless_window: Option<ws::WindowMatch>,
}

fn rules_of(step: &Value) -> Result<Rules> {
    actions::check_fields(step)?;
    let optional = match step.get("optional").filter(|v| !v.is_null()) {
        Some(v) => v.as_bool().ok_or_else(|| anyhow!("optional must be true or false"))?,
        None => false,
    };
    let Some(mut w) = step.get("unless_window").filter(|v| !v.is_null()).cloned() else {
        return Ok(Rules { optional, unless_window: None });
    };
    let name = |e: anyhow::Error| anyhow!("unless_window: {e}");
    ws::plain_window(&mut w).map_err(name)?;
    let blank = w.as_object().map(|o| o.values().any(|v| v.as_str().map(|t| t.trim().is_empty()).unwrap_or(false))).unwrap_or(true);
    let wm: ws::WindowMatch = serde_json::from_value(w).map_err(|e| name(e.into()))?;
    // An empty match fits every window, and the step would never run.
    if blank || wm.is_empty() {
        bail!("unless_window is blank; name the window, for example {{\"title_contains\": \"New Project\"}}");
    }
    Ok(Rules { optional, unless_window: Some(wm) })
}

/// The open window that fits, if any. A window of an app this workspace never started is not open.
fn open_window(id: &str, wm: &ws::WindowMatch) -> Result<Option<crate::win::WinInfo>> {
    let (m, d) = ws::open(id)?;
    if let Some(a) = &wm.app {
        if !m.apps.iter().any(|x| &x.app_id == a || x.name.as_ref() == Some(a)) {
            return Ok(None);
        }
    }
    Ok(ws::find_windows(&m, &d, wm)?.into_iter().next())
}

#[allow(clippy::too_many_arguments)]
pub fn batch(id: &str, steps: &[Value], stop_on_error: bool, screenshot_at_end: bool, max_width: Option<u32>, perms: &Permissions, recordable: bool) -> Result<BatchOut> {
    if steps.is_empty() {
        bail!("steps is empty");
    }
    if steps.len() > 200 {
        bail!("at most 200 steps per batch");
    }
    // A step with a bad condition or a field nobody reads is refused before anything runs.
    let rules = steps.iter().enumerate().map(|(n, s)| actions::check_values(s).and_then(|_| rules_of(s)).map_err(|e| anyhow!("step {n}: {e}"))).collect::<Result<Vec<_>>>()?;
    let mut ctx = Ctx { recordable, ..Default::default() };
    let mut results = vec![];
    let mut all_ok = true;
    let mut stopped = false;
    let mut skipped = 0;
    let t0 = Instant::now();
    for (n, (step, rule)) in steps.iter().zip(&rules).enumerate() {
        // Live control and the user's Stop are checked again before every step.
        if let Some(why) = halted(id) {
            all_ok = false;
            stopped = true;
            results.push(json!({"index": n, "ok": false, "error": format!("stopped before this step: {why}")}));
            break;
        }
        if let Some(wm) = &rule.unless_window {
            match open_window(id, wm) {
                Ok(Some(w)) => {
                    // The next step without a window means this one, as after any step on it.
                    ctx.last_window = Some(w.window_id);
                    skipped += 1;
                    actions::log_skipped(id, step, recordable);
                    results.push(json!({"index": n, "ok": true, "skipped": format!("{:?} is open", w.title)}));
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    all_ok = false;
                    stopped = halted(id).is_some();
                    results.push(json!({"index": n, "ok": false, "error": e.to_string(), "step": step}));
                    break;
                }
            }
        }
        let ts = Instant::now();
        ctx.looked = false;
        let r = actions::run_logged(id, step, &mut ctx, perms);
        let ms = ts.elapsed().as_millis() as u64;
        match r {
            Ok(d) => results.push(json!({"index": n, "ok": true, "ms": ms, "detail": d})),
            // A pause, a stop or a refusal by the server's own rules is never passed over.
            Err(e) if rule.optional && !e.is::<crate::Refused>() && halted(id).is_none() => {
                results.push(json!({"index": n, "ok": false, "optional": true, "ms": ms, "error": e.to_string(), "step": step}));
            }
            Err(e) => {
                all_ok = false;
                // Stop in the middle of a step makes that step fail.
                stopped = halted(id).is_some();
                results.push(json!({"index": n, "ok": false, "ms": ms, "error": e.to_string(), "step": step}));
                if stop_on_error {
                    break;
                }
            }
        }
    }
    if screenshot_at_end && !ctx.looked {
        std::thread::sleep(std::time::Duration::from_millis(250));
        match ws::screenshot(id, None, max_width, None) {
            Ok(s) => ctx.shots.push(s),
            Err(e) => results.push(json!({"screenshot_error": e.to_string()})),
        }
    }
    let ran = results.iter().filter(|r| r.get("index").is_some()).count() - skipped;
    Ok(BatchOut {
        ok: all_ok,
        report: json!({"ok": all_ok, "steps_total": steps.len(), "steps_run": ran, "steps_skipped": skipped, "ms": t0.elapsed().as_millis() as u64, "text_recorded": recordable, "results": results}),
        shots: ctx.shots,
        halted: stopped,
    })
}

// ---------------------------------------------------------------- recipe book

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Recipe {
    pub name: String,
    /// When to use it, in the words a user would say (any language).
    #[serde(default)]
    pub use_when: String,
    /// What must be true before running (app open, view, no dialog).
    #[serde(default)]
    pub before: String,
    /// What to look for afterwards to know it worked.
    #[serde(default)]
    pub check: String,
    /// Parameter names with default values; steps use {{name}}.
    #[serde(default)]
    pub params: Map<String, Value>,
    pub steps: Vec<Value>,
    /// Window size the coordinates were recorded at, when steps use coordinates.
    #[serde(default)]
    pub window_size: Option<[i32; 2]>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub runs: u32,
    #[serde(default)]
    pub fails: u32,
    #[serde(default)]
    pub fails_in_a_row: u32,
    #[serde(default)]
    pub last_ok: Option<u64>,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub updated: u64,
}

pub fn book_dir(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("AGENT_WORKSPACE_RECIPES") {
        return PathBuf::from(p);
    }
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Documents").join("agent-recipes")
}

fn slug(name: &str) -> Result<String> {
    let s: String = name.trim().to_lowercase().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() || s.chars().count() > 80 {
        bail!("recipe name must have 1-80 letters, digits, '-' or '_'");
    }
    Ok(s)
}

fn path_of(dir: &std::path::Path, name: &str) -> Result<PathBuf> {
    Ok(dir.join(format!("{}.json", slug(name)?)))
}

/// Batches that worked and wait here until they are run as a recipe, which moves them into the book.
fn drafts(dir: &std::path::Path) -> PathBuf {
    dir.join("drafts")
}

pub fn list(dir: &std::path::Path) -> Vec<Value> {
    book(dir).0
}

/// The recipes, and the files that should be recipes and cannot be used, with the reason.
pub fn book(dir: &std::path::Path) -> (Vec<Value>, Vec<Value>) {
    let (mut out, mut unreadable) = list_one(dir);
    let known: Vec<Value> = out.iter().map(|r| r["name"].clone()).collect();
    let (mut d, bad) = list_one(&drafts(dir));
    d.retain(|r| !known.contains(&r["name"]));
    for r in d.iter_mut() {
        r["draft"] = json!(true);
    }
    out.extend(d);
    unreadable.extend(bad);
    (out, unreadable)
}

pub enum Kept {
    Draft(String),
    /// The book already has a recipe for this goal; it is left as it is.
    InBook(String),
    /// One step, steps that only mean something in this session, or steps that may carry secrets.
    Nothing,
}

const DRAFTS: usize = 40;

/// Steps whose own fields may hold a secret (arguments, environment, addresses with a query)
/// are written down only when recipe_save asks for it.
fn may_hold_secrets(s: &Value) -> bool {
    let url = |k: &str| s[k].as_str().map(|u| u.contains(['?', '@', '#'])).unwrap_or(false);
    !s["env"].is_null()
        || !s["args"].is_null()
        || matches!(s["action"].as_str().unwrap_or(""), "run_app" | "run_in_terminal" | "terminal_run" | "terminal_input")
        || url("url")
}

/// Keep the steps that worked since an event as a draft named after their goal.
pub fn draft(id: &str, goal: &str, since: u64) -> Result<Kept> {
    let dir = book_dir(None);
    let short: String = goal.chars().take(80).collect();
    let name = slug(&short)?;
    if path_of(&dir, &name)?.exists() {
        return Ok(Kept::InBook(name));
    }
    let (mut steps, text_params) = steps_from_events(id, since)?;
    let work = steps.iter().filter(|s| !matches!(s["action"].as_str().unwrap_or(""), "wait" | "wait_ready" | "wait_window" | "look" | "screenshot")).count();
    if work < 2 || steps.len() > 80 || steps.iter().any(may_hold_secrets) || check_lasting_targets(&steps).is_err() {
        return Ok(Kept::Nothing);
    }
    for s in steps.iter_mut() {
        strip_session_ids(s);
    }
    let now = ws::now();
    let old = find(&drafts(&dir), &name)?;
    let by_position = steps.iter().any(|s| ["x", "x1", "from_x"].iter().any(|k| !s[*k].is_null()));
    let r = Recipe {
        name: name.clone(),
        use_when: goal.to_string(),
        before: String::new(),
        check: String::new(),
        params: text_params.into_iter().map(|p| (p, Value::Null)).collect(),
        steps,
        window_size: by_position.then(|| ws::open(id).ok().map(|(m, _)| [m.width, m.height])).flatten(),
        notes: "Recorded by itself from a batch that worked.".into(),
        runs: 1,
        fails: 0,
        fails_in_a_row: 0,
        last_ok: Some(now),
        created: old.map(|o| o.created).unwrap_or(now),
        updated: now,
    };
    put(&drafts(&dir), &r)?;
    keep_newest(&drafts(&dir), DRAFTS);
    Ok(Kept::Draft(name))
}

fn keep_newest(dir: &std::path::Path, n: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut all: Vec<_> = rd.flatten().filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false)).map(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.path())).collect();
    all.sort();
    for (_, p) in all.iter().take(all.len().saturating_sub(n)) {
        let _ = fs::remove_file(p);
    }
}

fn list_one(dir: &std::path::Path) -> (Vec<Value>, Vec<Value>) {
    let (mut out, mut unreadable) = (vec![], vec![]);
    let mut bad = |p: &std::path::Path, e: String| unreadable.push(json!({"file": p, "error": e}));
    match fs::read_dir(dir) {
        Ok(rd) => {
            for p in rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")) {
                let stem = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
                match fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|s| parse(&s, &stem)) {
                    Err(e) => bad(&p, e.to_string()),
                    // As in "export - Copy.json": no name leads to this file.
                    Ok(_) if slug(&stem).ok() != Some(stem.to_lowercase()) => bad(&p, "a recipe is found by its file name, 1-80 letters, digits, '-' or '_'; rename the file".into()),
                    Ok(r) => out.push(json!({"name": r.name, "use_when": r.use_when, "params": r.params, "steps": r.steps.len(), "runs": r.runs, "fails": r.fails, "broken": r.fails_in_a_row >= 2, "last_ok": r.last_ok})),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bad(dir, e.to_string()),
    }
    (out, unreadable)
}

pub fn get(dir: &std::path::Path, name: &str) -> Result<Recipe> {
    if let Some(r) = find(dir, name)? {
        return Ok(r);
    }
    find(&drafts(dir), name)?.ok_or_else(|| anyhow!("no recipe {name:?} in {}", dir.display()))
}

/// None when the folder has no such recipe. One that is there and cannot be read is an error, so
/// that nobody takes its place for free.
fn find(dir: &std::path::Path, name: &str) -> Result<Option<Recipe>> {
    let p = path_of(dir, name)?;
    match fs::read_to_string(&p) {
        Ok(s) => parse(&s, &slug(name)?).map(Some).map_err(|e| anyhow!("{} is not a valid recipe: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => bail!("could not read {}: {e}", p.display()),
    }
}

/// The recipe in a file. The name of the file is the one it is run and saved under, so it wins
/// over another name inside, as in a copy of a recipe.
fn parse(s: &str, stem: &str) -> Result<Recipe> {
    let mut r: Recipe = serde_json::from_str(s.trim_start_matches('\u{feff}'))?;
    if slug(&r.name).ok() != Some(stem.to_lowercase()) {
        r.name = stem.to_string();
    }
    Ok(r)
}

pub fn put(dir: &std::path::Path, r: &Recipe) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let p = path_of(dir, &r.name)?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(r)?)?;
    fs::rename(&tmp, &p).inspect_err(|_| drop(fs::remove_file(&tmp)))?;
    Ok(p)
}

pub fn delete(dir: &std::path::Path, name: &str) -> Result<bool> {
    let draft = fs::remove_file(path_of(&drafts(dir), name)?).is_ok();
    Ok(fs::remove_file(path_of(dir, name)?).is_ok() || draft)
}

/// Steps that ran successfully in a workspace since an event sequence number, with the skipped
/// ones and the optional ones that failed in their places: they repeat what an app may miss. Text the log
/// left out (not recordable) becomes a required parameter {{text_1}}, {{text_2}}, ...
pub fn steps_from_events(id: &str, since: u64) -> Result<(Vec<Value>, Vec<String>)> {
    let ev = ws::events(id, since, 100_000)?;
    let mut params = vec![];
    let steps = ev
        .into_iter()
        .filter(|e| e["kind"] == "step" && (e["detail"]["ok"] == true || e["detail"]["passed_over"] == true))
        .map(|e| {
            let mut st = e["detail"]["step"].clone();
            let action = st["action"].as_str().unwrap_or("").to_ascii_lowercase();
            if let Some(f) = actions::private_field(&action) {
                if st[f].get("redacted") == Some(&Value::Bool(true)) {
                    let name = format!("text_{}", params.len() + 1);
                    st[f] = json!(format!("{{{{{name}}}}}"));
                    params.push(name);
                }
            }
            st
        })
        .collect();
    Ok((steps, params))
}

/// v with every {{name}} replaced by its parameter. The values put in are not looked at again, so
/// they may hold braces of their own.
fn fill(v: &Value, params: &Map<String, Value>) -> Result<Value> {
    Ok(match v {
        Value::String(s) => {
            // A string that is exactly one placeholder keeps the parameter's own type.
            if let Some(p) = s.strip_prefix("{{").and_then(|x| x.strip_suffix("}}")).and_then(|k| params.get(k.trim())) {
                return Ok(p.clone());
            }
            Value::String(fill_text(s, params)?)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, params)).collect::<Result<_>>()?),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| Ok((fill_text(k, params)?, fill(x, params)?))).collect::<Result<_>>()?),
        other => other.clone(),
    })
}

fn fill_text(s: &str, params: &Map<String, Value>) -> Result<String> {
    let (mut out, mut rest) = (String::new(), s);
    while let Some(at) = rest.find("{{") {
        // Of more than two braces the last two open the placeholder: {{{n}}} is {2}.
        let open = at + rest[at..].chars().take_while(|c| *c == '{').count();
        out.push_str(&rest[..open - 2]);
        let after = &rest[open..];
        let (key, after) = after.split_once("}}").ok_or_else(|| anyhow!("a placeholder with no end: {{{{{}", after.chars().take(20).collect::<String>()))?;
        match params.get(key.trim()) {
            Some(Value::String(x)) => out.push_str(x),
            Some(other) => out.push_str(&other.to_string()),
            None => bail!("a placeholder with no value: {{{{{key}}}}}"),
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// The names in the {{placeholders}} of a recipe's steps and defaults.
fn placeholders(r: &Recipe) -> Vec<String> {
    fn collect(v: &Value, out: &mut Vec<String>) {
        let mut text = |s: &str| {
            let mut rest = s;
            while let Some(at) = rest.find("{{") {
                rest = rest[at..].trim_start_matches('{');
                let Some((key, after)) = rest.split_once("}}") else { break };
                let key = key.trim().to_string();
                if !out.contains(&key) {
                    out.push(key);
                }
                rest = after;
            }
        };
        match v {
            Value::String(s) => text(s),
            Value::Array(a) => a.iter().for_each(|x| collect(x, out)),
            Value::Object(o) => {
                o.keys().for_each(|k| text(k));
                o.values().for_each(|x| collect(x, out));
            }
            _ => {}
        }
    }
    let mut out = vec![];
    r.steps.iter().chain(r.params.values()).for_each(|v| collect(v, &mut out));
    out
}

pub fn run(id: &str, dir: &std::path::Path, name: &str, args: Map<String, Value>, max_width: Option<u32>, perms: &Permissions, recordable: bool) -> Result<BatchOut> {
    let mut r = get(dir, name)?;
    let mut params = r.params.clone();
    for (k, v) in &args {
        params.insert(k.clone(), v.clone());
    }
    for (n, s) in r.steps.iter().enumerate() {
        actions::check_fields(s).map_err(|e| anyhow!("recipe {name:?} was saved with a field that does nothing, step {n}: {e}. Nothing ran. Save it again with recipe_save and replace=true, with the right field or without it"))?;
    }
    // Passed over, a misspelt one would run the job with the value of last time.
    let open = placeholders(&r);
    if let Some(k) = args.keys().find(|k| !r.params.contains_key(*k) && !open.contains(k)) {
        let mut known: Vec<&String> = r.params.keys().chain(open.iter().filter(|k| !r.params.contains_key(*k))).collect();
        known.sort();
        bail!("recipe {name:?} has no param {k:?}, so nothing ran; it takes {}", if known.is_empty() { "none".to_string() } else { serde_json::to_string(&known)? });
    }
    let missing: Vec<&String> = params.iter().filter(|(_, v)| v.is_null()).map(|(k, _)| k).collect();
    if !missing.is_empty() {
        bail!("recipe {name:?} needs values for {missing:?}");
    }
    let bad = |e| anyhow!("recipe {name:?} has {e}");
    // A default may be made of other parameters, and those of others again; a value that came with
    // the call is taken as it is.
    let mut left: Vec<(&String, &Value)> = r.params.iter().filter(|(k, _)| !args.contains_key(*k)).collect();
    params.retain(|k, _| args.contains_key(k));
    loop {
        let before = left.len();
        left.retain(|(k, v)| fill(v, &params).map(|v| params.insert((*k).clone(), v)).is_err());
        if left.len() == before {
            break;
        }
    }
    let steps = r.steps.iter().map(|s| fill(s, &params)).collect::<Result<Vec<_>>>().map_err(|e| {
        let names: Vec<&String> = left.iter().map(|(k, _)| *k).collect();
        if names.is_empty() { bad(e) } else { anyhow!("recipe {name:?} has {e}. The defaults of {names:?} need each other, or a parameter that there is not") }
    })?;
    for (n, s) in steps.iter().enumerate() {
        actions::check_values(s).map_err(|e| anyhow!("recipe {name:?} cannot run, step {n}: {e}. Nothing ran. If the saved step is wrong, save the recipe again with recipe_save and replace=true"))?;
    }
    let mut out = batch(id, &steps, true, true, max_width, perms, recordable)?;
    let mut unsaved = None;
    // A run that was stopped from outside says nothing about the recipe: its counts stay.
    if !out.halted {
        let now = ws::now();
        if out.ok {
            r.runs += 1;
            r.fails_in_a_row = 0;
            r.last_ok = Some(now);
        } else {
            r.fails += 1;
            r.fails_in_a_row += 1;
        }
        r.updated = now;
        // A draft that ran again belongs in the book; one that failed stays a draft.
        let draft = drafts(dir);
        let (book, drafted) = (path_of(dir, name)?, path_of(&draft, name)?);
        let saved = if book.exists() || out.ok { put(dir, &r).map(|_| drop(fs::remove_file(drafted))) } else { put(&draft, &r).map(drop) };
        // The steps have run, and only this report says so.
        unsaved = saved.err();
    }
    if let Value::Object(o) = &mut out.report {
        o.insert("recipe".into(), json!({"name": r.name, "check": r.check, "runs": r.runs, "fails": r.fails, "broken": r.fails_in_a_row >= 2}));
        if let Some(e) = unsaved {
            o["recipe"]["note"] = json!(format!("the steps ran as reported here, and only the counts of the recipe could not be saved ({e}); do not run it again for that"));
        }
        if out.halted {
            o.insert("next".into(), json!("The recipe did not fail: it was stopped from outside, for the reason shown. The steps before that did run, so look at the window before you run it again."));
        } else if !out.ok {
            o.insert(
                "next".into(),
                json!("The recipe failed at the step shown. Finish the job step by step, then fix this recipe with recipe_save (same name) using the steps that worked, for example from_events_since."),
            );
        }
    }
    Ok(out)
}

fn session_app_id(v: &Value) -> bool {
    v.as_str().map(|s| s.strip_prefix("app-").map(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())).unwrap_or(false)).unwrap_or(false)
}

fn stable_name(v: Option<&Value>) -> bool {
    v.map(|v| v.as_str().map(|t| !t.is_empty()).unwrap_or(false) && !session_app_id(v)).unwrap_or(false)
}

/// Does the step name a window, but only by ids that belong to one session (window_id, pid,
/// generated app id "app-N")? Such a target is gone in a new workspace.
pub fn session_only_target(step: &Value) -> bool {
    let window = step.get("window").filter(|w| w.is_object());
    let get = |k: &str| window.and_then(|w| w.get(k)).filter(|v| !v.is_null()).or_else(|| step.get(k));
    let named = |k: &str| get(k).map(|v| !v.is_null()).unwrap_or(false);
    let stable = ["title_contains", "class_contains", "app_id", "app"].iter().any(|k| stable_name(get(k)));
    let any = ["window_id", "pid", "title_contains", "class_contains", "app_id", "app"].iter().any(|k| named(k));
    any && !stable
}

const POINTER_ACTIONS: &[&str] = &["click", "double_click", "right_click", "move", "drag", "scroll"];

/// Every step that names its window must do so in a lasting way, or the recipe would act on
/// another window (or, for pointer steps, click at workspace coordinates) next time.
pub fn check_lasting_targets(steps: &[Value]) -> Result<()> {
    for (index, step) in steps.iter().enumerate() {
        if let Some(w) = step.get("unless_window").filter(|w| !w.is_null()) {
            if session_only_target(&json!({"window": w})) {
                bail!("step {index}: unless_window names its window only by window_id, pid or app id, which a new workspace will not have; use title_contains, class_contains or app (the launch name)");
            }
        }
        if !session_only_target(step) {
            continue;
        }
        let action = step.get("action").and_then(|a| a.as_str()).unwrap_or("").to_ascii_lowercase();
        if POINTER_ACTIONS.contains(&action.as_str()) {
            bail!("step {index} ({action}) uses coordinates relative to a window named only by window_id, pid or app id, which a new workspace will not have; add title_contains, class_contains or app (the launch name) to that step so the recipe clicks the same place");
        }
        bail!("step {index} ({action}) names its window only by window_id, pid or app id, which a new workspace will not have, so the recipe would act on another window; add title_contains, class_contains or app (the launch name) to that step");
    }
    Ok(())
}

/// Remove window_id, pid and generated app ids (they belong to one session) from a step that
/// also names its window in a lasting way. Returns whether anything was removed.
pub fn strip_session_ids(step: &mut Value) -> bool {
    let mut stripped = false;
    let mut clean = |o: &mut serde_json::Map<String, Value>| {
        for k in ["window_id", "pid"] {
            if o.remove(k).map(|v| !v.is_null()).unwrap_or(false) {
                stripped = true;
            }
        }
        for k in ["app", "app_id"] {
            if o.get(k).map(session_app_id).unwrap_or(false) {
                o.remove(k);
                stripped = true;
            }
        }
    };
    for k in ["window", "unless_window"] {
        if let Some(o) = step.get_mut(k).and_then(|w| w.as_object_mut()) {
            clean(o);
            o.retain(|_, v| !v.is_null());
        }
    }
    if let Some(o) = step.as_object_mut() {
        clean(o);
        // empty fields that tools filled in say nothing in a recipe
        o.retain(|_, v| !v.is_null());
    }
    stripped
}

pub fn save(id: Option<&str>, dir: &std::path::Path, mut r: Recipe, from_events_since: Option<u64>, replace: bool) -> Result<(PathBuf, Recipe, bool, bool)> {
    if r.steps.is_empty() {
        let since = from_events_since.ok_or_else(|| anyhow!("give steps, or from_events_since with a workspace id"))?;
        let id = id.ok_or_else(|| anyhow!("from_events_since needs the workspace id"))?;
        let (steps, text_params) = steps_from_events(id, since)?;
        r.steps = steps;
        if r.steps.is_empty() {
            bail!("no successful steps in workspace {id} after event {since}");
        }
        for p in text_params {
            r.params.entry(p).or_insert(Value::Null);
        }
    }
    if r.steps.iter().any(|s| s.get("action").and_then(|a| a.as_str()).map(|a| a.trim().is_empty()).unwrap_or(true)) {
        bail!("every step must be an object with an \"action\"");
    }
    for (n, s) in r.steps.iter_mut().enumerate() {
        for k in ["window", "unless_window"] {
            if let Some(w) = s.get_mut(k).filter(|w| !w.is_null()) {
                ws::plain_window(w)?;
            }
        }
        // A placeholder has its value only when the recipe runs.
        let open = s.to_string().contains("{{");
        rules_of(s).and_then(|_| if open { Ok(()) } else { actions::check_values(s) }).map_err(|e| anyhow!("step {n}: {e}"))?;
    }
    check_lasting_targets(&r.steps)?;
    // A placeholder that nobody declared is a value that every run has to give.
    for p in placeholders(&r) {
        r.params.entry(p).or_insert(Value::Null);
    }
    let mut stripped = false;
    for s in r.steps.iter_mut() {
        stripped |= strip_session_ids(s);
    }
    let existing = match find(dir, &r.name) {
        Ok(Some(_)) if !replace => bail!("recipe {:?} exists; pass replace=true to update it (its run counts are kept)", r.name),
        Err(e) if !replace => bail!("{e}; repair the file, or pass replace=true to write over it"),
        old => old,
    };
    let replaced = !matches!(existing, Ok(None));
    let now = ws::now();
    if let Ok(Some(old)) = &existing {
        r.runs = old.runs;
        r.fails = old.fails;
        r.last_ok = old.last_ok;
        r.created = old.created;
        r.fails_in_a_row = 0;
    } else {
        r.created = now;
    }
    r.updated = now;
    let p = put(dir, &r)?;
    let _ = fs::remove_file(path_of(&drafts(dir), &r.name)?);
    Ok((p, r, replaced, stripped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Folder, Workspace};

    fn recipe(name: &str, step: Value) -> Recipe {
        serde_json::from_value(json!({"name": name, "steps": [step]})).unwrap()
    }

    fn play(id: &str, dir: &Folder, name: &str) -> Result<BatchOut> {
        run(id, &dir.0, name, Map::new(), None, &Permissions::default(), false)
    }

    #[test]
    fn a_run_that_never_started_says_nothing_about_the_recipe() {
        let dir = Folder::new("notstarted");
        put(&dir.0, &recipe("bad", json!({"action": "set_clipboard"}))).unwrap();
        let on = Workspace::on_paper("recipeon", false, vec![]);
        let off = Workspace::on_paper("recipeoff", true, vec![]);
        // As a control, a recipe whose own step fails twice is broken.
        for _ in 0..2 {
            assert!(!play(&on.id, &dir, "bad").unwrap().ok);
        }
        assert_eq!(get(&dir.0, "bad").unwrap().fails_in_a_row, 2);
        let mut blamed = vec![];
        for (why, id) in [("stopped", off.id.as_str()), ("never-started", "no-such-workspace")] {
            put(&dir.0, &recipe(why, json!({"action": "wait", "ms": 1}))).unwrap();
            for _ in 0..2 {
                assert!(play(id, &dir, why).map(|o| !o.ok).unwrap_or(true));
            }
            if get(&dir.0, why).unwrap().fails > 0 {
                blamed.push(why);
            }
        }
        assert!(blamed.is_empty(), "no step ran, and the recipe is marked broken when the workspace was {blamed:?}");
    }

    #[test]
    fn a_recipe_that_cannot_be_read_is_not_overwritten() {
        let dir = Folder::new("unreadable");
        let text = serde_json::to_string(&recipe("export", json!({"action": "key", "key": "enter"}))).unwrap();
        let mut kept = vec![];
        for (kind, old) in [("as saved", text.clone()), ("byte order mark", format!("\u{feff}{text}")), ("a comma too many", text.replace("}]", "},]"))] {
            let file = dir.0.join("export.json");
            fs::write(&file, &old).unwrap();
            let r = save(None, &dir.0, recipe("export", json!({"action": "wait"})), None, false);
            kept.push((kind, r.is_err() && fs::read_to_string(&file).unwrap() == old));
        }
        assert_eq!(kept, [("as saved", true), ("byte order mark", true), ("a comma too many", true)], "saved over without replace=true");
        // The reply names what is wrong with the file.
        let e = get(&dir.0, "export").unwrap_err().to_string();
        assert!(e.contains("export.json is not a valid recipe") && e.contains("line 1"), "{e}");
        // Asked for, it is written over: that is how the agent repairs it.
        assert!(save(None, &dir.0, recipe("export", json!({"action": "wait"})), None, true).unwrap().2);
        assert_eq!(get(&dir.0, "export").unwrap().steps[0]["action"], "wait");
    }

    #[test]
    fn files_that_cannot_be_used_are_listed_with_the_reason() {
        let dir = Folder::new("unlisted");
        assert_eq!(book(&dir.0.join("no such folder")), (vec![], vec![]));
        put(&dir.0, &recipe("good", json!({"action": "wait"}))).unwrap();
        let text = fs::read_to_string(dir.0.join("good.json")).unwrap();
        fs::create_dir_all(drafts(&dir.0)).unwrap();
        for (file, body) in [("slip.json", text.replace('}', "},")), ("nosteps.json", r#"{"name":"nosteps"}"#.into()), ("good - Copy.json", text.clone()), ("drafts/half.json", "{".into()), ("notes.txt", "x".into())] {
            fs::write(dir.0.join(file), body).unwrap();
        }
        let (good, bad) = book(&dir.0);
        assert_eq!(good.iter().map(|r| r["name"].as_str().unwrap()).collect::<Vec<_>>(), ["good"]);
        let why = |file: &str| bad.iter().find(|b| b["file"].as_str().unwrap().ends_with(file)).unwrap_or_else(|| panic!("{file} is not in {bad:?}"))["error"].as_str().unwrap().to_string();
        assert!(why("slip.json").contains("line"));
        assert!(why("nosteps.json").contains("missing field `steps`"));
        assert!(why("good - Copy.json").contains("rename the file"));
        assert!(why("half.json").contains("EOF"));
        assert_eq!(bad.len(), 4);
    }

    #[test]
    fn running_a_copy_leaves_the_original_alone() {
        let dir = Folder::new("copy");
        let on = Workspace::on_paper("recipecopy", false, vec![]);
        put(&dir.0, &recipe("a", json!({"action": "wait", "ms": 1}))).unwrap();
        // b.json is a copy of a.json with another step; the name inside is still "a".
        fs::write(dir.0.join("b.json"), serde_json::to_string(&recipe("a", json!({"action": "wait", "ms": 2}))).unwrap()).unwrap();
        assert!(play(&on.id, &dir, "b").unwrap().ok);
        assert_eq!(get(&dir.0, "a").unwrap().steps[0]["ms"], 1, "running b replaced a.json with the steps of b");
        assert_eq!(get(&dir.0, "b").unwrap().runs, 1);
        // Both can be seen and run.
        let mut names: Vec<String> = list(&dir.0).iter().map(|r| r["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        // A name that is only written another way than its file stays as it was given.
        put(&dir.0, &recipe("Export PDF", json!({"action": "wait", "ms": 1}))).unwrap();
        assert_eq!(get(&dir.0, "export pdf").unwrap().name, "Export PDF");
    }

    #[test]
    fn a_placeholder_without_an_end_is_an_error_in_any_language() {
        let dir = Folder::new("placeholder");
        for text in ["{{ hello there", "{{ \u{5e9}\u{5dc}\u{5d5}\u{5dd}"] {
            put(&dir.0, &recipe("greet", json!({"action": "type", "text": text}))).unwrap();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| play("no-such-workspace", &dir, "greet").map(|_| ())));
            assert!(r.is_ok_and(|r| r.is_err_and(|e| e.to_string().contains("placeholder"))), "{text:?} panics, and the client gets no answer");
        }
    }

    #[test]
    fn a_value_may_hold_two_braces() {
        let dir = Folder::new("braces");
        let on = Workspace::on_paper("recipebraces", false, vec![]);
        let mut r = recipe("letter", json!({"action": "set_clipboard", "text": "{{text}}"}));
        r.params.insert("text".into(), Value::Null);
        put(&dir.0, &r).unwrap();
        for text in ["Dear Dana", "Dear {{first_name}}"] {
            let args = Map::from_iter([("text".to_string(), json!(text))]);
            let out = run(&on.id, &dir.0, "letter", args, None, &Permissions::default(), false);
            assert!(out.as_ref().is_ok_and(|o| o.ok), "{text:?}: {:?}", out.err());
            assert_eq!(ws::get_clipboard(&on.id).unwrap(), text);
        }
    }

    #[test]
    fn placeholders_are_filled_once_and_none_is_left() {
        let dir = Folder::new("fill");
        let on = Workspace::on_paper("recipefill", false, vec![]);
        let mut r = recipe("save", json!({"action": "set_clipboard", "text": "{{file}}, {{ n }} times"}));
        r.params = Map::from_iter([("dir".to_string(), json!("C:\\out")), ("file".to_string(), json!("{{dir}}\\a.pdf")), ("n".to_string(), json!(2))]);
        put(&dir.0, &r).unwrap();
        let filled = |args: Value| {
            let out = run(&on.id, &dir.0, "save", args.as_object().unwrap().clone(), None, &Permissions::default(), false)?;
            assert!(out.ok);
            ws::get_clipboard(&on.id)
        };
        // A default may name another parameter; what the caller gives is plain text.
        assert_eq!(filled(json!({})).unwrap(), "C:\\out\\a.pdf, 2 times");
        assert_eq!(filled(json!({"dir": "D:"})).unwrap(), "D:\\a.pdf, 2 times");
        assert_eq!(filled(json!({"file": "{{dir}}"})).unwrap(), "{{dir}}, 2 times");
        // One default may need another one that needs a third.
        r.params.insert("file".into(), json!("{{sub}}\\a.pdf"));
        r.params.insert("sub".into(), json!("{{dir}}\\x"));
        r.params.insert("unused".into(), json!("{{unused}}"));
        put(&dir.0, &r).unwrap();
        assert_eq!(filled(json!({})).unwrap(), "C:\\out\\x\\a.pdf, 2 times");
        r.params.insert("sub".into(), json!("{{file}}"));
        put(&dir.0, &r).unwrap();
        let e = filled(json!({})).unwrap_err().to_string();
        assert!(e.contains("\"file\", \"sub\"") && e.contains("need each other"), "{e}");
        r.params.insert("sub".into(), json!(""));
        r.steps[0]["text"] = json!("{\"n\":{{{n}}}}");
        put(&dir.0, &r).unwrap();
        assert_eq!(filled(json!({})).unwrap(), "{\"n\":{2}}");
        r.steps[0]["text"] = json!("{{folder}}");
        put(&dir.0, &r).unwrap();
        assert!(filled(json!({})).unwrap_err().to_string().contains("no value: {{folder}}"));
    }

    #[test]
    fn a_param_the_recipe_does_not_have_is_refused() {
        let dir = Folder::new("params");
        let on = Workspace::on_paper("recipeparams", false, vec![]);
        let mut r = recipe("note", json!({"action": "set_clipboard", "text": "{{who}}: {{note}}"}));
        r.params.insert("note".into(), json!("hello"));
        // who was never declared: saving it makes it a param without a default.
        let saved = save(None, &dir.0, r, None, false).unwrap().1;
        assert_eq!(saved.params.get("who"), Some(&Value::Null));
        let go = |args: Value| run(&on.id, &dir.0, "note", args.as_object().unwrap().clone(), None, &Permissions::default(), false).map(|o| o.ok);
        assert!(go(json!({"who": "Dana", "note": "x"})).unwrap());
        let e = go(json!({"who": "Dana", "nte": "x"})).unwrap_err().to_string();
        assert!(e.contains("no param \"nte\"") && e.contains(r#"["note","who"]"#), "{e}");
        assert!(go(json!({"note": "x"})).unwrap_err().to_string().contains("needs values for [\"who\"]"));
        assert_eq!(get(&dir.0, "note").unwrap().fails, 0);
    }

    #[test]
    fn a_condition_that_fits_every_window_is_refused() {
        let rules = |w: Value| rules_of(&json!({"action": "key", "unless_window": w}));
        for bad in [json!({}), json!(""), json!({"title_contains": " "}), json!({"title": ""}), json!({"titel": "x"}), json!({"title_contains": "x", "pid": "5"})] {
            assert!(rules(bad.clone()).is_err(), "{bad}");
        }
        for good in [json!("New Project"), json!({"title": "New Project"}), json!({"title_contains": "New Project"})] {
            assert_eq!(rules(good).unwrap().unless_window.unwrap().title_contains.as_deref(), Some("New Project"));
        }
        assert!(rules(Value::Null).unwrap().unless_window.is_none());
        assert!(rules_of(&json!({"action": "key", "optional": "yes"})).is_err());
        assert!(rules_of(&json!({"action": "key", "optional": true})).unwrap().optional);
    }

    #[test]
    fn a_condition_must_last_too() {
        assert!(check_lasting_targets(&[json!({"action": "key", "unless_window": {"window_id": 7}})]).is_err());
        assert!(check_lasting_targets(&[json!({"action": "key", "unless_window": {"app": "app-3"}})]).is_err());
        let mut s = json!({"action": "key", "unless_window": {"window_id": 7, "title_contains": "doc", "pid": null}});
        assert!(check_lasting_targets(std::slice::from_ref(&s)).is_ok());
        assert!(strip_session_ids(&mut s));
        assert_eq!(s, json!({"action": "key", "unless_window": {"title_contains": "doc"}}));
    }

    #[test]
    fn session_only_targets_are_found() {
        assert!(session_only_target(&json!({"action": "key", "window_id": 7})));
        assert!(session_only_target(&json!({"action": "key", "app": "app-3"})));
        assert!(session_only_target(&json!({"action": "key", "window": {"window_id": 7, "title_contains": null}})));
        assert!(!session_only_target(&json!({"action": "key", "window_id": 7, "class_contains": "Notepad"})));
        assert!(!session_only_target(&json!({"action": "key", "app": "form"})));
        assert!(!session_only_target(&json!({"action": "key", "key": "enter"})));
    }

    #[test]
    fn a_step_with_a_field_that_no_one_reads_stops_everything_before_it() {
        use crate::testkit::{Folder, Workspace};
        let (ws, dir) = (Workspace::on_paper("strayfield", false, vec![]), Folder::new("strayfield"));
        let steps = [json!({"action": "set_clipboard", "text": "ran"}), json!({"action": "close_window", "title": "Options"})];
        let e = batch(&ws.id, &steps, true, false, None, &Permissions::default(), false).map(|b| b.report).unwrap_err().to_string();
        assert!(e.starts_with("step 1: close_window has no field \"title\""), "{e}");
        // A recipe from before this rule keeps its counts and says how to repair it.
        fs::write(dir.0.join("old.json"), json!({"name": "old", "steps": steps, "runs": 3}).to_string()).unwrap();
        let e = run(&ws.id, &dir.0, "old", Map::new(), None, &Permissions::default(), false).map(|b| b.report).unwrap_err().to_string();
        assert!(["\"old\"", "step 1", "\"title\"", "title_contains", "recipe_save"].iter().all(|w| e.contains(w)), "{e}");
        let kept = get(&dir.0, "old").unwrap();
        assert_eq!((kept.runs, kept.fails, ws::get_clipboard(&ws.id).unwrap().as_str()), (3, 0, ""));
        let r = Recipe { name: "new".into(), ..kept };
        assert!(save(None, &dir.0, r, None, false).unwrap_err().to_string().starts_with("step 1: close_window has no field"));
    }

    #[test]
    fn a_target_or_repeat_that_cannot_be_read_stops_everything_before_it() {
        let ws = crate::testkit::Workspace::on_paper("badvalue", false, vec![]);
        for (bad, why) in [
            (json!({"action": "close_window", "window": {"name": "Options"}}), "no field \"name\""),
            (json!({"action": "close_window", "window": {"window_id": "the form"}}), "window_id must be a whole number"),
            (json!({"action": "click", "x": 1, "y": 2, "pid": "excel"}), "pid must be a whole number"),
            (json!({"action": "key", "key": "down", "repeat": 0}), "repeat must be"),
            (json!({"action": "keys", "keys": "VG", "repeat": 3}), "repeat and modifiers"),
        ] {
            let e = batch(&ws.id, &[json!({"action": "set_clipboard", "text": "ran"}), bad.clone()], true, false, None, &Permissions::default(), false).map(|b| b.report).map_err(|e| e.to_string());
            assert!(e.as_ref().is_err_and(|e| e.starts_with("step 1: ") && e.contains(why)), "{bad}: {e:?}");
            assert_eq!(ws::get_clipboard(&ws.id).unwrap(), "", "{bad}: the step before it ran");
        }
        // Saved with a wrong name in "window"; a placeholder there is filled in later.
        assert!(rules_of(&json!({"action": "close_window", "window": {"name": "Options"}})).is_err());
        assert!(rules_of(&json!({"action": "close_window", "window": {"window_id": "{{id}}"}})).is_ok());
        assert!(rules_of(&json!({"action": "close_window", "window": "{{title}}"})).is_ok());
    }

    #[test]
    fn a_step_that_can_never_run_is_not_saved_and_an_old_one_says_how_to_repair_it() {
        use crate::testkit::{Folder, Workspace};
        let (ws, dir) = (Workspace::on_paper("neverruns", false, vec![]), Folder::new("neverruns"));
        let recipe = |repeat: Value| -> Recipe { serde_json::from_value(json!({"name": "letters", "steps": [{"action": "keys", "keys": "VG", "class_contains": "Form", "repeat": repeat}]})).unwrap() };
        let saved = save(None, &dir.0, recipe(json!(3)), None, false).map(|r| r.0).map_err(|e| e.to_string());
        assert!(saved.as_ref().is_err_and(|e| e.starts_with("step 0: ")), "{saved:?}");
        save(None, &dir.0, recipe(json!("{{n}}")), None, true).unwrap();
        put(&dir.0, &recipe(json!(3))).unwrap();
        let e = run(&ws.id, &dir.0, "letters", Map::new(), None, &Permissions::default(), false).map(|b| b.report).unwrap_err().to_string();
        assert!(["\"letters\"", "step 0", "Nothing ran", "recipe_save"].iter().all(|w| e.contains(w)), "{e}");
    }

    #[test]
    fn a_run_is_reported_also_when_the_recipe_file_is_held_open() {
        use crate::testkit::{Folder, Workspace};
        use std::os::windows::fs::OpenOptionsExt;
        let (ws, dir) = (Workspace::on_paper("heldrecipe", false, vec![]), Folder::new("heldrecipe"));
        let r: Recipe = serde_json::from_value(json!({"name": "a", "steps": [{"action": "set_clipboard", "text": "it ran"}]})).unwrap();
        let file = put(&dir.0, &r).unwrap();
        let go = || run(&ws.id, &dir.0, "a", Map::new(), None, &Permissions::default(), false).map(|b| b.report);
        // Another program reads it, and lets others read.
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let report = go().unwrap();
        assert_eq!(ws::get_clipboard(&ws.id).unwrap(), "it ran");
        assert_eq!((&report["ok"], &report["steps_run"]), (&json!(true), &json!(1)), "{report}");
        assert!(report["recipe"]["note"].as_str().is_some_and(|n| n.contains("do not run it again")), "{report}");
        assert!(!file.with_extension("json.tmp").exists(), "a half of the write stays");
        drop(held);
        let report = go().unwrap();
        assert_eq!((&report["recipe"]["runs"], &report["recipe"]["note"]), (&json!(1), &Value::Null), "{report}");
    }

    #[test]
    fn lasting_targets_are_required() {
        let e = check_lasting_targets(&[json!({"action": "Click", "x": 1, "y": 2, "window_id": 7})]).unwrap_err().to_string();
        assert!(e.starts_with("step 0 (click) uses coordinates"), "{e}");
        let e = check_lasting_targets(&[json!({"action": "close_window", "window_id": 7})]).unwrap_err().to_string();
        assert!(e.contains("would act on another window"), "{e}");
        assert!(check_lasting_targets(&[json!({"action": "close_window", "window_id": 7, "class_contains": "Notepad"})]).is_ok());
    }

    #[test]
    fn session_ids_are_stripped() {
        let mut s = json!({"action": "key", "window_id": 7, "pid": 9, "app": "app-2", "class_contains": "Notepad", "window": {"window_id": 7, "title_contains": "doc"}});
        assert!(strip_session_ids(&mut s));
        assert_eq!(s, json!({"action": "key", "class_contains": "Notepad", "window": {"title_contains": "doc"}}));
        let mut keep = json!({"action": "key", "app": "form", "repeat": null, "window": {"title_contains": "a", "class_contains": null}});
        assert!(!strip_session_ids(&mut keep));
        assert_eq!(keep, json!({"action": "key", "app": "form", "window": {"title_contains": "a"}}));
    }
}

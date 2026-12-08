//! Batches and the recipe book.
//!
//! A batch is a list of steps run in one call, with one screenshot at the end. A recipe is a
//! batch that worked, saved with parameters, so the next time the same job is one call.
//! The agent writes and repairs recipes itself while it works.

use crate::actions::{self, Ctx};
use crate::ws::{self, Shot};
use crate::Permissions;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

pub struct BatchOut {
    pub report: Value,
    pub shots: Vec<Shot>,
    pub ok: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn batch(id: &str, steps: &[Value], stop_on_error: bool, screenshot_at_end: bool, max_width: Option<u32>, perms: &Permissions, recordable: bool) -> Result<BatchOut> {
    if steps.is_empty() {
        bail!("steps is empty");
    }
    if steps.len() > 200 {
        bail!("at most 200 steps per batch");
    }
    let mut ctx = Ctx { recordable, ..Default::default() };
    let mut results = vec![];
    let mut all_ok = true;
    let t0 = Instant::now();
    for (n, step) in steps.iter().enumerate() {
        // Live control is checked again before every step: a pause stops the batch here.
        let mode = crate::server::control_mode();
        if mode != "active" {
            all_ok = false;
            results.push(json!({"index": n, "ok": false, "error": format!("stopped before this step: the user set live control to {mode}")}));
            break;
        }
        let ts = Instant::now();
        let r = actions::run_logged(id, step, &mut ctx, perms);
        let ms = ts.elapsed().as_millis() as u64;
        match r {
            Ok(d) => results.push(json!({"index": n, "ok": true, "ms": ms, "detail": d})),
            Err(e) => {
                all_ok = false;
                results.push(json!({"index": n, "ok": false, "ms": ms, "error": e.to_string(), "step": step}));
                if stop_on_error {
                    break;
                }
            }
        }
    }
    if screenshot_at_end {
        std::thread::sleep(std::time::Duration::from_millis(250));
        match ws::screenshot(id, None, max_width, None) {
            Ok(s) => ctx.shots.push(s),
            Err(e) => results.push(json!({"screenshot_error": e.to_string()})),
        }
    }
    let ran = results.iter().filter(|r| r.get("index").is_some()).count();
    Ok(BatchOut {
        ok: all_ok,
        report: json!({"ok": all_ok, "steps_total": steps.len(), "steps_run": ran, "ms": t0.elapsed().as_millis() as u64, "text_recorded": recordable, "results": results}),
        shots: ctx.shots,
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
    if s.is_empty() || s.len() > 80 {
        bail!("recipe name must have 1-80 letters, digits, '-' or '_'");
    }
    Ok(s)
}

fn path_of(dir: &PathBuf, name: &str) -> Result<PathBuf> {
    Ok(dir.join(format!("{}.json", slug(name)?)))
}

pub fn list(dir: &PathBuf) -> Vec<Value> {
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "json").unwrap_or(false) {
                if let Ok(r) = fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|s| Ok(serde_json::from_str::<Recipe>(&s)?)) {
                    out.push(json!({"name": r.name, "use_when": r.use_when, "params": r.params, "steps": r.steps.len(), "runs": r.runs, "fails": r.fails, "broken": r.fails_in_a_row >= 2, "last_ok": r.last_ok}));
                }
            }
        }
    }
    out
}

pub fn get(dir: &PathBuf, name: &str) -> Result<Recipe> {
    let p = path_of(dir, name)?;
    let s = fs::read_to_string(&p).with_context(|| format!("no recipe {name:?} in {}", dir.display()))?;
    Ok(serde_json::from_str(&s)?)
}

pub fn put(dir: &PathBuf, r: &Recipe) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let p = path_of(dir, &r.name)?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(r)?)?;
    fs::rename(&tmp, &p)?;
    Ok(p)
}

pub fn delete(dir: &PathBuf, name: &str) -> Result<bool> {
    let p = path_of(dir, name)?;
    Ok(fs::remove_file(p).is_ok())
}

/// Steps that ran successfully in a workspace since an event sequence number. Text the log
/// left out (not recordable) becomes a required parameter {{text_1}}, {{text_2}}, ...
pub fn steps_from_events(id: &str, since: u64) -> Result<(Vec<Value>, Vec<String>)> {
    let ev = ws::events(id, since, 100_000)?;
    let mut params = vec![];
    let steps = ev
        .into_iter()
        .filter(|e| e["kind"] == "step" && e["detail"]["ok"] == true)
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

fn fill(v: &Value, params: &Map<String, Value>) -> Value {
    match v {
        Value::String(s) => {
            // A string that is exactly one placeholder keeps the parameter's own type.
            if let Some(k) = s.strip_prefix("{{").and_then(|x| x.strip_suffix("}}")) {
                if let Some(p) = params.get(k.trim()) {
                    return p.clone();
                }
            }
            let mut out = s.clone();
            for (k, p) in params {
                let val = match p {
                    Value::String(x) => x.clone(),
                    other => other.to_string(),
                };
                out = out.replace(&format!("{{{{{k}}}}}"), &val);
            }
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, params)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, params))).collect()),
        other => other.clone(),
    }
}

pub fn run(id: &str, dir: &PathBuf, name: &str, args: Map<String, Value>, max_width: Option<u32>, perms: &Permissions, recordable: bool) -> Result<BatchOut> {
    let mut r = get(dir, name)?;
    let mut params = r.params.clone();
    for (k, v) in args {
        params.insert(k, v);
    }
    let missing: Vec<&String> = params.iter().filter(|(_, v)| v.is_null()).map(|(k, _)| k).collect();
    if !missing.is_empty() {
        bail!("recipe {name:?} needs values for {missing:?}");
    }
    let steps: Vec<Value> = r.steps.iter().map(|s| fill(s, &params)).collect();
    let leftover = serde_json::to_string(&steps)?;
    if let Some(pos) = leftover.find("{{") {
        let end = leftover[pos..].find("}}").map(|e| pos + e + 2).unwrap_or(pos + 10).min(leftover.len());
        bail!("recipe {name:?} has a placeholder with no value: {}", &leftover[pos..end]);
    }
    let mut out = batch(id, &steps, true, true, max_width, perms, recordable)?;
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
    put(dir, &r)?;
    if let Value::Object(o) = &mut out.report {
        o.insert("recipe".into(), json!({"name": r.name, "check": r.check, "runs": r.runs, "fails": r.fails, "broken": r.fails_in_a_row >= 2}));
        if !out.ok {
            o.insert(
                "next".into(),
                json!("The recipe failed at the step shown. Finish the job step by step, then fix this recipe with recipe_save (same name) using the steps that worked, for example from_events_since."),
            );
        }
    }
    Ok(out)
}

pub fn save(id: Option<&str>, dir: &PathBuf, mut r: Recipe, from_events_since: Option<u64>, replace: bool) -> Result<(PathBuf, Recipe, bool)> {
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
    let existing = get(dir, &r.name).ok();
    if existing.is_some() && !replace {
        bail!("recipe {:?} exists; pass replace=true to update it (its run counts are kept)", r.name);
    }
    let now = ws::now();
    if let Some(old) = &existing {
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
    Ok((p, r, existing.is_some()))
}

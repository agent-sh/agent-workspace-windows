//! What the agent learned: notes it writes, a journal of what it did, and one search over the
//! guides, the notes and the recipe book, so it reads the section it needs and not whole files.

use crate::{guides, recipes, ws};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// AGENT_WORKSPACE_NOTES, else "learned" next to the recipe book.
pub fn dir() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_WORKSPACE_NOTES") {
        return PathBuf::from(p);
    }
    let book = recipes::book_dir(None);
    book.parent().map(|p| p.join("learned")).unwrap_or(book)
}

fn topic_file(topic: &str) -> Result<PathBuf> {
    let t: String = topic.trim().to_lowercase().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let t = t.trim_matches('-').to_string();
    if t.is_empty() || t.chars().count() > 60 {
        bail!("topic must have 1-60 letters, digits, '-' or '_'");
    }
    Ok(dir().join(format!("{t}.md")))
}

/// Replace the section with this heading, or add it at the end.
pub fn put_section(body: &str, title: &str, text: &str) -> (String, bool) {
    let heading = format!("## {}", title.trim());
    let mut out: Vec<&str> = vec![];
    let (mut skipping, mut replaced) = (false, false);
    for l in body.lines() {
        if l.starts_with("## ") || l.starts_with("# ") {
            skipping = l.trim_end().to_lowercase() == heading.to_lowercase();
            replaced |= skipping;
        }
        if !skipping {
            out.push(l);
        }
    }
    let mut s = out.join("\n").trim_end().to_string();
    if !s.is_empty() {
        s.push_str("\n\n");
    }
    // Headings inside a note stay below its own, so replacing the note later takes all of it.
    let text: Vec<String> = text.trim().lines().map(|l| if l.starts_with("# ") || l.starts_with("## ") { format!("#### {}", l.trim_start_matches('#').trim()) } else { l.to_string() }).collect();
    s.push_str(&format!("{heading}\n{}\n", text.join("\n")));
    (s, replaced)
}

pub fn note(topic: &str, title: &str, text: &str) -> Result<Value> {
    if title.trim().is_empty() || text.trim().is_empty() || title.contains('\n') {
        bail!("a note needs a one-line title and a text");
    }
    if text.chars().count() > 4000 {
        bail!("keep a note under 4000 characters: one lesson, what works, how to check it");
    }
    let p = topic_file(topic)?;
    fs::create_dir_all(dir())?;
    // Only a missing file starts empty: one that cannot be read must not be replaced.
    let body = match fs::read_to_string(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => format!("# {}\n", topic.trim()),
        Err(e) => bail!("cannot read {} ({e}); save it as UTF-8 or use another topic", p.display()),
    };
    let (s, replaced) = put_section(&body, title, text);
    let tmp = p.with_extension("md.tmp");
    fs::write(&tmp, s)?;
    fs::rename(&tmp, &p)?;
    Ok(json!({"saved": p, "replaced": replaced}))
}

const JOURNAL_BYTES: u64 = 2 * 1024 * 1024;

/// A whole notes file, for guide_read name=learned.
pub fn read(file: &str) -> Result<String> {
    let p = topic_file(file.trim_end_matches(".md"))?;
    fs::read_to_string(&p).map_err(|e| anyhow::anyhow!("no notes file {} ({e})", p.display()))
}

/// One line per batch: what it was for, whether it worked, how long it took, where it failed.
/// A full journal becomes journal.old.jsonl, in place of the one before it.
pub fn journal(entry: &Value) {
    let _ = fs::create_dir_all(dir());
    let p = dir().join("journal.jsonl");
    if fs::metadata(&p).map(|m| m.len() > JOURNAL_BYTES).unwrap_or(false) {
        let _ = fs::rename(&p, dir().join("journal.old.jsonl"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{entry}");
    }
}

/// The last job: workspace, goal, first event, and when its latest batch ended.
static JOB: std::sync::Mutex<Option<(String, String, u64, u64)>> = std::sync::Mutex::new(None);

/// Batches with one goal, one after another, are rounds of one job: its first event.
fn job_start(id: &str, goal: &str, since: u64) -> u64 {
    let now = ws::now();
    let mut job = JOB.lock().unwrap_or_else(|e| e.into_inner());
    let start = match &*job {
        Some((w, g, start, end)) if w == id && g == goal && *start <= since && now.saturating_sub(*end) < 1800 => *start,
        _ => since,
    };
    *job = Some((id.into(), goal.into(), start, now));
    start
}

/// Error text without what follows a "?" in an address, and not longer than a line or two.
fn plain_error(e: &str) -> String {
    let words: Vec<&str> = e.split(' ').map(|w| if w.contains("://") { w.split('?').next().unwrap_or(w) } else { w }).collect();
    words.join(" ").chars().take(300).collect()
}

/// Journal a batch, and keep a job that worked as a draft recipe under the name of its goal.
/// Recordable batches may hold text meant for one use, so they are never kept by themselves.
pub fn record(id: &str, goal: Option<&str>, since: u64, report: &Value, recordable: bool) -> Option<Value> {
    let goal = goal.map(str::trim).filter(|g| !g.is_empty());
    let ok = report["ok"] == true;
    let failed = report["results"].as_array().and_then(|r| r.iter().find(|x| x["ok"] == false && x["optional"] != true)).map(|x| json!({"step": x["step"]["action"], "error": plain_error(x["error"].as_str().unwrap_or(""))}));
    let since = goal.map(|g| job_start(id, g, since)).unwrap_or(since);
    let (name, kept) = match (ok, goal) {
        (true, Some(g)) if !recordable => match recipes::draft(id, g, since) {
            Ok(recipes::Kept::Draft(n)) => (json!(n), Some(json!({"recipe": n, "draft": true}))),
            Ok(recipes::Kept::InBook(n)) => (json!(n), Some(json!({"recipe": n, "saved": false, "why": format!("the book already has this recipe; if these steps are better, recipe_save it with replace=true and from_events_since={since}")}))),
            Ok(recipes::Kept::Nothing) | Err(_) => (Value::Null, None),
        },
        _ => (Value::Null, None),
    };
    journal(&json!({"time": ws::now(), "workspace": id, "goal": goal, "ok": ok, "ms": report["ms"], "steps": report["steps_run"], "failed": failed, "recipe": name}));
    kept
}

// ---------------------------------------------------------------- search

struct Section {
    source: String,
    file: String,
    heading: String,
    text: String,
}

fn sections(source: &str, file: &str, body: &str) -> Vec<Section> {
    let mut out: Vec<Section> = vec![];
    let (mut heading, mut text) = (String::new(), String::new());
    let mut push = |heading: &str, text: &mut String| {
        if !text.trim().is_empty() {
            out.push(Section { source: source.into(), file: file.into(), heading: heading.into(), text: text.trim().to_string() });
        }
        text.clear();
    };
    for l in body.lines() {
        if l.starts_with("# ") || l.starts_with("## ") || l.starts_with("### ") {
            push(&heading, &mut text);
            heading = l.trim_start_matches('#').trim().to_string();
        } else {
            text.push_str(l);
            text.push('\n');
        }
    }
    push(&heading, &mut text);
    out
}

fn markdown_under(root: &Path, d: &Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            markdown_under(root, &p, out);
        } else if p.extension().map(|x| x == "md").unwrap_or(false) {
            if let (Ok(r), Ok(body)) = (p.strip_prefix(root), fs::read_to_string(&p)) {
                out.push((r.to_string_lossy().replace('\\', "/"), body));
            }
        }
    }
}

const COMMON: &[&str] = &["the", "and", "for", "with", "how", "to", "in", "of", "on", "is", "it", "an", "do", "revit", "של", "את", "על", "עם", "איך", "לא", "זה"];

/// Lower-case words; a plural or -ing form also counts as its stem.
fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '"' && c != '\'')
        .map(|w| w.trim_matches(['"', '\'']))
        .filter(|w| w.chars().count() > 1 && !COMMON.contains(w))
        .map(|w| {
            let long = w.len() > 4 && w.is_ascii();
            match (w.strip_suffix("ing"), w.strip_suffix('s')) {
                (Some(x), _) if long && x.len() > 2 => x.to_string(),
                (_, Some(x)) if long => x.to_string(),
                _ => w.to_string(),
            }
        })
        .collect()
}

fn score(terms: &[String], df: &[usize], total: usize, s: &Section) -> f64 {
    let (head, file, text) = (words(&s.heading), words(&s.file), words(&s.text));
    let mut sum = 0.0;
    let mut met = 0;
    for (t, d) in terms.iter().zip(df) {
        let hit = |v: &[String]| v.iter().filter(|w| *w == t || (t.chars().count() > 3 && w.starts_with(t.as_str()))).count();
        let (h, f, n) = (hit(&head), hit(&file), hit(&text));
        if h + f + n > 0 {
            met += 1;
            let rare = ((total as f64 + 1.0) / (*d as f64 + 0.5)).ln().max(0.2);
            sum += rare * (4.0 * (h.min(1) as f64) + 2.0 * (f.min(1) as f64) + (n as f64 / (n as f64 + 2.0)) * 2.0);
        }
    }
    sum * (met as f64 / terms.len().max(1) as f64)
}

const SECTION_CHARS: usize = 1800;

/// A long section is cut to the lines that speak of the query, with a line around each.
fn excerpt(text: &str, terms: &[String]) -> String {
    if text.chars().count() <= SECTION_CHARS {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = HashSet::new();
    for (i, l) in lines.iter().enumerate() {
        let w = words(l);
        if terms.iter().any(|t| w.iter().any(|x| x == t || (t.chars().count() > 3 && x.starts_with(t.as_str())))) {
            keep.extend([i.saturating_sub(1), i, i + 1]);
        }
    }
    // Only the heading spoke of the query: show how the section starts.
    if keep.is_empty() {
        keep.extend(0..lines.len());
    }
    let mut out = String::new();
    let mut gap = false;
    for (i, l) in lines.iter().enumerate() {
        if keep.contains(&i) {
            if gap {
                out.push_str("...\n");
            }
            gap = false;
            out.push_str(l);
            out.push('\n');
            if out.chars().count() > SECTION_CHARS {
                out.push_str("... (more in the file)\n");
                break;
            }
        } else {
            gap = true;
        }
    }
    out
}

/// The sections of the guides, the learned notes and the recipes that fit a query best.
pub fn search(query: &str, guide: Option<&str>, max: usize) -> Result<Value> {
    let mut terms = words(query);
    terms.sort();
    terms.dedup();
    if terms.is_empty() {
        bail!("give a few words to look for, for example \"area plan boundary\"");
    }
    let mut all: Vec<Section> = vec![];
    let mut files = vec![];
    markdown_under(&guides::dir(), &guides::dir(), &mut files);
    for (rel, body) in files {
        let (g, f) = rel.split_once('/').unwrap_or(("", &rel));
        if guide.map(|x| x == g).unwrap_or(true) {
            all.extend(sections(g, f, &body));
        }
    }
    let mut files = vec![];
    markdown_under(&dir(), &dir(), &mut files);
    for (rel, body) in files {
        all.extend(sections("learned", &rel, &body));
    }
    for r in recipes::list(&recipes::book_dir(None)) {
        all.push(Section { source: "recipe".into(), file: r["name"].as_str().unwrap_or("").into(), heading: r["use_when"].as_str().unwrap_or("").into(), text: format!("recipe_run name={} params={} runs={} fails={}", r["name"], r["params"], r["runs"], r["fails"]) });
    }
    // A list of web addresses matches much and says nothing.
    all.retain(|s| s.heading != "Sources");
    let df: Vec<usize> = terms.iter().map(|t| all.iter().filter(|s| words(&s.text).iter().chain(words(&s.heading).iter()).any(|w| w == t)).count()).collect();
    let mut ranked: Vec<(f64, &Section)> = all.iter().map(|s| (score(&terms, &df, all.len(), s), s)).filter(|(x, _)| *x > 0.0).collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let hits: Vec<Value> = ranked.iter().take(max.clamp(1, 12)).map(|(_, s)| json!({"from": s.source, "file": s.file, "heading": s.heading, "text": excerpt(&s.text, &terms)})).collect();
    Ok(json!({"query": query, "found": ranked.len(), "hits": hits, "more": "guide_read name=<from> file=<file> reads a whole file of a guide or of the learned notes, and recipe_run runs a recipe; learned notes came from earlier work on this computer and win over the guides"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_with_the_same_title_is_replaced() {
        let (a, r) = put_section("# walls\n", "Join walls", "one");
        assert!(!r);
        let (b, r) = put_section(&a, "Doors", "two");
        assert!(!r);
        let (c, r) = put_section(&b, "join walls", "three");
        assert!(r);
        assert_eq!(c, "# walls\n\n## Doors\ntwo\n\n## join walls\nthree\n");
    }

    #[test]
    fn a_heading_that_names_the_job_ranks_first() {
        let body = "# Rooms\nintro about area\n## Area plans\nView > Area Plan makes one.\n## Doors\nA door has an area of glass.\n";
        let all = sections("g", "references/rooms.md", body);
        let terms = words("area plan");
        let df = vec![3, 1];
        let best = all.iter().max_by(|a, b| score(&terms, &df, 3, a).total_cmp(&score(&terms, &df, 3, b))).unwrap();
        assert_eq!(best.heading, "Area plans");
    }

    #[test]
    fn hebrew_words_are_searched_too() {
        let all = sections("g", "a.md", "## חישוב שטחים\nשטח עיקרי ושטח שירות\n## אחר\nכלום\n");
        let terms = words("חישוב שטחים");
        assert!(score(&terms, &[1, 1], 2, &all[0]) > 0.0);
        assert_eq!(score(&terms, &[1, 1], 2, &all[1]), 0.0);
    }

    #[test]
    fn a_long_section_keeps_only_its_matching_lines() {
        let mut t = String::from("tag doors with TG\n");
        for i in 0..400 {
            t.push_str(&format!("line {i} says nothing here\n"));
        }
        let e = excerpt(&t, &words("tag doors"));
        assert!(e.contains("TG") && e.len() < 200, "{e}");
    }
}

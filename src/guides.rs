//! Guides: Claude skills (SKILL.md plus references) served by this MCP server, so a user who
//! cannot upload skills gets them with the server. Folder: AGENT_WORKSPACE_GUIDES or
//! %LOCALAPPDATA%\AgentWorkspace\guides\<name>\SKILL.md.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/bundled_guides.rs"));

pub fn dir() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_WORKSPACE_GUIDES") {
        return PathBuf::from(p);
    }
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into())).join("AgentWorkspace").join("guides")
}

fn front(body: &str, key: &str) -> String {
    let Some(rest) = body.strip_prefix("---") else { return String::new() };
    let head = rest.split("\n---").next().unwrap_or("");
    head.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}:")))
        .map(|v| v.trim().trim_matches('"').to_string())
        .unwrap_or_default()
}

fn files_of(root: &Path, d: &Path, out: &mut Vec<String>) {
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                files_of(root, &p, out);
            } else if let Ok(r) = p.strip_prefix(root) {
                out.push(r.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

pub fn list() -> Value {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir()) {
        for e in rd.flatten() {
            let p = e.path();
            let skill = p.join("SKILL.md");
            if let Ok(body) = std::fs::read_to_string(&skill) {
                let mut files = vec![];
                files_of(&p, &p, &mut files);
                files.sort();
                out.push(json!({"name": e.file_name().to_string_lossy(), "description": front(&body, "description"), "files": files}));
            }
        }
    }
    json!({"dir": dir(), "guides": out})
}

pub fn read(name: &str, file: Option<&str>) -> Result<String> {
    let safe = |s: &str| !s.is_empty() && !s.contains("..") && !s.starts_with('/') && !s.starts_with('\\') && !s.contains(':');
    if !safe(name) || file.map(|f| !safe(f)).unwrap_or(false) {
        bail!("bad guide name or file");
    }
    let p = dir().join(name).join(file.unwrap_or("SKILL.md"));
    std::fs::read_to_string(&p).map_err(|_| anyhow!("no guide file {} (see guide_list)", p.display()))
}

/// The user's local skills folder: %USERPROFILE%\.claude\skills.
pub fn skills_dir() -> PathBuf {
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into())).join(".claude").join("skills")
}

/// Install the bundled skills into the user's skills folder, and the same files as guides
/// next to the server. Returns how many files were written per place.
pub fn install_bundled() -> Result<usize> {
    let n = install_into(&skills_dir())?;
    install_into(&dir())?;
    Ok(n)
}

fn install_into(d: &Path) -> Result<usize> {
    if BUNDLED_GUIDES.is_empty() {
        return Ok(0);
    }
    // Only the guide folders this build ships are replaced; others are left alone.
    let mut names: Vec<&str> = BUNDLED_GUIDES.iter().filter_map(|(rel, _)| rel.split('/').next()).collect();
    names.dedup();
    for n in &names {
        let _ = std::fs::remove_dir_all(d.join(n));
    }
    for (rel, body) in BUNDLED_GUIDES {
        let p = d.join(rel);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, body)?;
    }
    Ok(BUNDLED_GUIDES.len())
}

//! Terminals for TUI and CLI programs: a Windows pseudo console (ConPTY) owned by the
//! workspace daemon, with a VT screen model (vt100) fed from its output. The program runs on
//! the workspace desktop inside its job; it has no window, and input goes straight into the
//! console's input pipe, so focus never matters.

use crate::{win, ws};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

struct Term {
    app_id: String,
    pty: Arc<win::Pty>,
    screen: Arc<Mutex<vt100::Parser>>,
    cols: u16,
    rows: u16,
    command: String,
    title: Option<String>,
}

fn terms() -> &'static Mutex<HashMap<String, Term>> {
    static T: OnceLock<Mutex<HashMap<String, Term>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(id: &str, terminal_id: &str) -> String {
    format!("{id}/{terminal_id}")
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty())
}
fn n(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64())
}

/// The program a terminal step starts, and its arguments. The allowlist check and the start both
/// read them here, so they cannot disagree.
pub fn program_of(step: &Value) -> Result<(String, Vec<String>)> {
    let mut argv = crate::actions::words(step, "command")?;
    if argv.is_empty() {
        return Ok((s(step, "terminal_program").unwrap_or("cmd.exe").to_string(), argv));
    }
    let exe = argv.remove(0);
    Ok((exe, argv))
}

/// Start a terminal. step: terminal_id, command (array; empty = the shell), terminal_program
/// (the shell, default cmd.exe), cwd, env, cols, rows, title.
pub fn run(id: &str, step: &Value) -> Result<Value> {
    let (m, _d) = ws::open(id)?;
    let job = win::open_job(&m.job).ok_or_else(|| anyhow!("workspace job is gone; restart the workspace"))?;
    let (exe, args) = program_of(step)?;
    // The server checked the allowlist; here only the command line is built.
    let line = ws::command_line(&exe, &args, &crate::Permissions::default())?;
    let tid = match s(step, "terminal_id") {
        Some(t) => t.to_string(),
        None => format!("term-{}", m.next_app),
    };
    if !tid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || tid.len() > 40 {
        bail!("terminal_id must be 1-40 letters, digits, '-' or '_'");
    }
    if let Some(t) = terms().lock().unwrap().get(&key(id, &tid)) {
        if win::exit_code(t.pty.process).is_none() {
            bail!("terminal {tid:?} is already running (app {}); use another terminal_id", t.app_id);
        }
    }
    let cols = n(step, "cols").unwrap_or(120).clamp(20, 500) as u16;
    let rows = n(step, "rows").unwrap_or(30).clamp(5, 300) as u16;
    let env: Vec<(String, String)> = match step.get("env") {
        Some(Value::Array(a)) => a.iter().filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("value")?.as_str()?.to_string()))).collect(),
        _ => vec![],
    };
    let env = ws::with_attach_env(&m, &env);
    let app_id = ws::next_app_id(id)?;
    let (out_log, _) = ws::log_paths(id, &app_id)?;
    let pty = Arc::new(win::spawn_pty(&m.desktop, &line, s(step, "cwd"), &job, &env, cols as i16, rows as i16)?);
    let screen = Arc::new(Mutex::new(vt100::Parser::new(std::num::NonZeroU16::new(rows).unwrap_or(std::num::NonZeroU16::MIN), std::num::NonZeroU16::new(cols).unwrap_or(std::num::NonZeroU16::MIN), 2000)));
    {
        let (rpty, screen) = (pty.clone(), screen.clone());
        // Numbers start again in a fresh workspace: the log of an earlier app-1 is not this one's.
        let mut log = std::fs::File::create(&out_log).ok();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 16384];
            while let Ok(k) = win::read_handle(rpty.output, &mut buf) {
                if k == 0 {
                    break;
                }
                // A malformed sequence must not take the terminal (or the daemon) down.
                let chunk = buf[..k].to_vec();
                let mut p = screen.lock().unwrap_or_else(|e| e.into_inner());
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.process(&chunk)));
                if let Some(f) = log.as_mut() {
                    let _ = f.write_all(&buf[..k]);
                }
            }
        });
        // When the program ends, let its last output arrive, then close the pseudo console:
        // conhost exits and the reader above sees EOF. Handles are freed when the terminal
        // entry is dropped (its terminal_id is reused, or the daemon ends).
        let pty = pty.clone();
        std::thread::spawn(move || {
            win::wait_handle(pty.process);
            std::thread::sleep(Duration::from_millis(300));
            pty.close_console();
        });
    }
    let app = ws::register_app(
        id,
        ws::App { app_id, name: Some(tid.clone()), pid: pty.pid, command: line.clone(), started: ws::now(), process_made: win::made(pty.pid), kind: "terminal".into(), stdout_log: Some(out_log), ..Default::default() },
    )?;
    terms().lock().unwrap().insert(key(id, &tid), Term { app_id: app.app_id.clone(), pty, screen, cols, rows, command: line.clone(), title: s(step, "title").map(String::from) });
    std::thread::sleep(Duration::from_millis(n(step, "wait_ms").unwrap_or(300).clamp(0, 10_000) as u64));
    let mut out = read(id, &json!({"terminal_id": tid}))?;
    out["app"] = json!(app);
    Ok(out)
}

fn with_term<R>(id: &str, step: &Value, f: impl FnOnce(&str, &Term) -> Result<R>) -> Result<R> {
    let map = terms().lock().unwrap();
    let tid = match s(step, "terminal_id") {
        Some(t) => t.to_string(),
        None => {
            // the newest terminal of this workspace
            let prefix = format!("{id}/");
            // the newest one still running, else the newest
            let mut mine: Vec<(&String, &Term)> = map.iter().filter(|(k, _)| k.starts_with(&prefix)).collect();
            mine.sort_by_key(|(_, t)| (win::exit_code(t.pty.process).is_none(), t.app_id.trim_start_matches("app-").parse::<u64>().unwrap_or(0)));
            mine.last().map(|(k, _)| k[prefix.len()..].to_string()).ok_or_else(|| anyhow!("no terminal in workspace {id}; start one with workspace_run_in_terminal"))?
        }
    };
    let t = map.get(&key(id, &tid)).ok_or_else(|| anyhow!("no terminal {tid:?} in workspace {id} (terminals live in the workspace daemon; a restarted daemon loses them)"))?;
    f(&tid, t)
}

/// The screen as text: rows, cursor, size, title, and whether the program still runs.
pub fn read(id: &str, step: &Value) -> Result<Value> {
    if let Some(ms) = n(step, "wait_ms") {
        std::thread::sleep(Duration::from_millis(ms.clamp(0, 10_000) as u64));
    }
    let keep = step.get("preserve_trailing_spaces").and_then(|x| x.as_bool()).unwrap_or(false);
    let attributes = step.get("attributes").and_then(|x| x.as_bool()).unwrap_or(false);
    with_term(id, step, |tid, t| {
        let p = t.screen.lock().unwrap_or_else(|e| e.into_inner());
        let sc = p.screen();
        let rows: Vec<String> = sc
            .rows(0, t.cols)
            .map(|r| if keep { format!("{r:<width$}", width = t.cols as usize) } else { r.trim_end().to_string() })
            .collect();
        let mut last = rows.len();
        if !keep {
            while last > 0 && rows[last - 1].is_empty() {
                last -= 1;
            }
        }
        let (cr, cc) = sc.cursor_position();
        let code = win::exit_code(t.pty.process);
        let styled = if attributes { Some((0..last).map(|r| styled_line(sc, r as u16, t.cols, keep)).collect::<Vec<_>>()) } else { None };
        Ok(json!({
            "terminal_id": tid,
            "app_id": t.app_id,
            "command": t.command,
            "size": {"cols": t.cols, "rows": t.rows},
            "cursor": {"row": cr, "col": cc},
            "title": t.title,
            "running": code.is_none(),
            "exit_code": code,
            "text": rows[..last].join("\n"),
            "lines": rows[..last].to_vec(),
            "styled_lines": styled,
        }))
    })
}

fn color(c: vt100::Color) -> Value {
    match c {
        vt100::Color::Default => Value::Null,
        vt100::Color::Idx(i) => json!(i),
        vt100::Color::Rgb(r, g, b) => json!(format!("#{r:02x}{g:02x}{b:02x}")),
    }
}

/// One screen row as runs of cells that share attributes: text plus fg/bg (palette index,
/// "#rrggbb", or absent for the default) and bold, dim, italic, underline, inverse when set.
fn styled_line(sc: &vt100::Screen, row: u16, cols: u16, keep: bool) -> Vec<Value> {
    let mut runs: Vec<(Value, String)> = vec![];
    for col in 0..cols {
        let Some(cell) = sc.cell(row, col) else { continue };
        if cell.is_wide_continuation() {
            continue;
        }
        let mut a = serde_json::Map::new();
        for (k, v) in [("fg", color(cell.fgcolor())), ("bg", color(cell.bgcolor()))] {
            if !v.is_null() {
                a.insert(k.into(), v);
            }
        }
        for (k, on) in [("bold", cell.bold()), ("dim", cell.dim()), ("italic", cell.italic()), ("underline", cell.underline()), ("inverse", cell.inverse())] {
            if on {
                a.insert(k.into(), json!(true));
            }
        }
        let attrs = Value::Object(a);
        let ch = if cell.has_contents() { cell.contents().to_string() } else { " ".to_string() };
        match runs.last_mut() {
            Some((prev, text)) if *prev == attrs => text.push_str(&ch),
            _ => runs.push((attrs, ch)),
        }
    }
    if !keep {
        // drop trailing default-styled blanks, as the plain text does
        while let Some((a, text)) = runs.last_mut() {
            if a.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                let trimmed = text.trim_end().to_string();
                if trimmed.is_empty() {
                    runs.pop();
                    continue;
                }
                *text = trimmed;
            }
            break;
        }
    }
    runs.into_iter()
        .map(|(a, text)| {
            let mut o = a.as_object().cloned().unwrap_or_default();
            o.insert("text".into(), json!(text));
            Value::Object(o)
        })
        .collect()
}

/// VT bytes for one key in tmux send-keys style: Enter, Escape, Tab, Space, BSpace, Delete,
/// Up/Down/Left/Right, Home, End, PageUp, PageDown, Insert, F1-F12, C-x or ctrl+x, M-x or alt+x.
pub fn key_bytes(k: &str) -> Result<Vec<u8>> {
    let lower = k.trim().to_ascii_lowercase();
    let named: Option<&[u8]> = match lower.as_str() {
        "enter" | "return" | "c-m" => Some(b"\r"),
        "escape" | "esc" => Some(b"\x1b"),
        "tab" => Some(b"\t"),
        "btab" | "shift+tab" => Some(b"\x1b[Z"),
        "space" => Some(b" "),
        "bspace" | "backspace" => Some(b"\x7f"),
        "delete" | "del" | "dc" => Some(b"\x1b[3~"),
        "insert" | "ic" => Some(b"\x1b[2~"),
        "up" => Some(b"\x1b[A"),
        "down" => Some(b"\x1b[B"),
        "right" => Some(b"\x1b[C"),
        "left" => Some(b"\x1b[D"),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "pageup" | "ppage" | "pgup" => Some(b"\x1b[5~"),
        "pagedown" | "npage" | "pgdn" => Some(b"\x1b[6~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(b) = named {
        return Ok(b.to_vec());
    }
    let ctrl = lower.strip_prefix("c-").or_else(|| lower.strip_prefix("ctrl+")).or_else(|| lower.strip_prefix("ctrl-"));
    if let Some(c) = ctrl {
        let ch = c.chars().next().filter(|_| c.chars().count() == 1).ok_or_else(|| anyhow!("unknown key {k:?}"))?;
        return match ch {
            'a'..='z' => Ok(vec![ch as u8 - b'a' + 1]),
            '@' | ' ' => Ok(vec![0]),
            '[' => Ok(vec![0x1b]),
            '\\' => Ok(vec![0x1c]),
            ']' => Ok(vec![0x1d]),
            _ => bail!("unknown key {k:?}"),
        };
    }
    let alt = lower.strip_prefix("m-").or_else(|| lower.strip_prefix("alt+"));
    if let Some(rest) = alt {
        let orig = &k.trim()[k.trim().len() - rest.len()..];
        let mut b = vec![0x1b];
        b.extend(key_bytes(orig).or_else(|_| Ok::<_, anyhow::Error>(orig.as_bytes().to_vec()))?);
        return Ok(b);
    }
    if k.chars().count() == 1 {
        return Ok(k.as_bytes().to_vec());
    }
    bail!("unknown key {k:?}; use names such as Enter, Escape, Tab, Up, C-c, or send text")
}

/// \r is Enter, so \r\n would be Enter and one more line break.
fn typed(text: &str) -> String {
    text.replace("\r\n", "\r")
}

/// Send text, then keys, into the terminal's input; optional delay_ms between keys.
pub fn input(id: &str, step: &Value) -> Result<Value> {
    let keys: Vec<String> = step.get("keys").and_then(|k| k.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let text = step.get("text").and_then(|t| t.as_str()).unwrap_or("");
    if keys.is_empty() && text.is_empty() {
        bail!("give text and/or keys");
    }
    let delay = n(step, "delay_ms").unwrap_or(0).clamp(0, 2000) as u64;
    let seqs: Vec<Vec<u8>> = keys.iter().map(|k| key_bytes(k)).collect::<Result<_>>()?;
    let (tid, app_id, pty) = with_term(id, step, |tid, t| Ok((tid.to_string(), t.app_id.clone(), t.pty.clone())))?;
    if win::exit_code(pty.process).is_some() || pty.is_closed() {
        bail!("terminal {tid:?} has exited");
    }
    if !text.is_empty() {
        win::write_handle(pty.input, typed(text).as_bytes())?;
    }
    for (i, b) in seqs.iter().enumerate() {
        if i > 0 && delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        win::write_handle(pty.input, b)?;
    }
    Ok(json!({"terminal_id": tid, "app_id": app_id, "text_chars": text.chars().count(), "keys": keys.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_line_break_is_one_enter() {
        assert_eq!(typed("dir\r\ncd ..\r\n"), "dir\rcd ..\r");
        assert_eq!(typed("a\nb\r"), "a\nb\r");
    }

    #[test]
    fn a_terminal_starts_the_program_that_was_checked() {
        let p = |v: Value| program_of(&v);
        assert_eq!(p(json!({"command": ["a.exe", "-x"]})).unwrap(), ("a.exe".to_string(), vec!["-x".to_string()]));
        assert_eq!(p(json!({"terminal_program": "pwsh.exe"})).unwrap().0, "pwsh.exe");
        assert_eq!(p(json!({"command": []})).unwrap().0, "cmd.exe");
        assert_eq!(p(json!({"command": ["a.exe", "--port", 8080]})).unwrap().1, ["--port", "8080"]);
        assert_eq!(p(json!({"command": [1, "b.exe"], "terminal_program": "a.exe"})).unwrap().0, "1");
        assert!(p(json!({"command": [null, "b.exe"], "terminal_program": "a.exe"})).is_err());
        assert!(p(json!({"command": "a.exe"})).is_err());
    }

    #[test]
    fn a_terminal_log_starts_with_its_own_session() {
        let w = crate::testkit::Workspace::start("termlog");
        let log = |word: &str| {
            // To the console itself: Wine gives a console program no other way to it.
            run(&w.id, &json!({"command": ["cmd.exe", "/c", format!("echo {word}> CON")], "terminal_id": word})).unwrap();
            let t0 = std::time::Instant::now();
            loop {
                let r = ws::read_app_log(&w.id, "app-1", "stdout", 4000).unwrap();
                let text = r["stdout"]["text"].as_str().unwrap_or("").to_string();
                if text.contains(word) || t0.elapsed() > Duration::from_secs(10) {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let text = log("first");
        assert!(text.contains("first"), "{text:?}");
        // Stopped and started again: the numbers of the apps start again too.
        ws::stop(&w.id, false).unwrap();
        ws::start(&w.id, None, None, None).unwrap();
        let text = log("second");
        assert!(text.contains("second"), "{text:?}");
        assert!(!text.contains("first"), "app-1 of this session shows the output of app-1 of the session before: {text:?}");
    }
}

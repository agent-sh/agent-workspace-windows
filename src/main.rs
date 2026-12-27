//! agent-workspace-windows: a hidden Windows desktop that an AI agent controls over MCP.
// A windowed program: a double-click shows only the setup dialogs, no console. MCP still works
// over the pipes Claude passes in; command-line subcommands attach to the caller's console.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod actions;
#[cfg(windows)]
mod browser;
#[cfg(windows)]
mod cdp;
#[cfg(windows)]
mod daemon;
#[cfg(windows)]
mod guides;
#[cfg(windows)]
mod installer;
#[cfg(windows)]
mod learn;
#[cfg(windows)]
mod look;
#[cfg(windows)]
mod profile;
#[cfg(windows)]
mod recipes;
#[cfg(windows)]
mod server;
#[cfg(windows)]
mod term;
#[cfg(all(test, windows))]
mod testkit;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod ux;
#[cfg(windows)]
mod viewer;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod ws;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Spawn-time ceiling: when a permissions file lists apps, only those programs may be launched.
/// The server's own rules said no. A batch never passes over this, not even for an optional step.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Permissions {
    pub configured: bool,
    pub path: Option<String>,
    /// Lower-case program file names (for example "revit.exe"). Empty means no app limit.
    pub apps: Vec<String>,
    pub restricted: bool,
}

/// The program named by `command`: one file name or path, with or without quotes round it.
/// Anything a file name cannot hold is refused. A quote or a tab inside would end the name where
/// Windows reads it, and another program would start than the one that was checked.
pub fn program(command: &str) -> Result<&str> {
    let c = command.trim();
    let exe = c.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(c).trim();
    if exe.is_empty() {
        bail!("the command names no program");
    }
    // \\?\ in front of a long or canonical path is part of it; a ? anywhere else is not.
    if exe.strip_prefix(r"\\?\").unwrap_or(exe).chars().any(|c| c.is_control() || matches!(c, '"' | '<' | '>' | '|' | '*' | '?')) {
        return Err(Refused(format!("{command:?} is not one program: give its path alone, and its arguments in args (in a terminal, as further items of command)")).into());
    }
    Ok(exe)
}

/// One argument as Windows programs read it back: quoted when it has to be, with the backslashes
/// before a quote doubled. An argument that comes with its own quotes around its value
/// ("C:\a b", NAME="C:\a b", /select,"C:\a b") stays as it is.
pub fn quote_arg(a: &str) -> String {
    let own_quotes = a.len() > 1 && a.ends_with('"') && a.matches('"').count() == 2 && {
        let before = a.split('"').next().unwrap_or("");
        !before.contains(char::is_whitespace) && (before.is_empty() || before.ends_with(['=', ',', ':']))
    };
    if own_quotes || (!a.is_empty() && !a.contains(|c: char| c.is_whitespace() || c == '"')) {
        return a.to_string();
    }
    let (mut out, mut slashes) = (String::from("\""), 0);
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

/// `program` in quotes, then its arguments as that program reads them.
/// The program is always quoted: for a bare name that is not found, Windows goes on to try the
/// name joined with the words after it, and an argument could become the program.
pub fn line_for(program: &str, args: &[String]) -> Result<String> {
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program).trim_end_matches(['.', ' ']).to_ascii_lowercase();
    let batch = name.ends_with(".bat") || name.ends_with(".cmd");
    if batch && program.contains('%') {
        return Err(Refused(format!("{program:?} is a batch file with % in its path: cmd.exe reads it again and could start another program from it")).into());
    }
    let mut line = format!("\"{program}\"");
    for a in args {
        line.push(' ');
        if matches!(name.as_str(), "cmd" | "cmd.exe") {
            // cmd.exe knows no \" and drops one outer pair of quotes after /c or /k.
            line.push_str(&if a.contains(' ') || a.is_empty() { format!("\"{a}\"") } else { a.clone() });
            continue;
        }
        if batch {
            if a.contains(|c: char| c.is_control() || c == '"' || c == '%') {
                return Err(Refused(format!("{a:?} cannot be an argument of a batch file: cmd.exe reads it again and could start another program from it")).into());
            }
            // In quotes the other signs of cmd.exe are plain text.
            let plain = !a.is_empty() && !a.contains(|c: char| c.is_whitespace() || "&|<>^!,;=()".contains(c));
            line.push_str(&if plain { a.clone() } else { format!("\"{a}\"") });
            continue;
        }
        line.push_str(&quote_arg(a));
    }
    Ok(line)
}

/// A Microsoft Store app alias: it would open on the user's own desktop.
pub fn store_alias(path: &str) -> bool {
    path.to_ascii_lowercase().replace('/', "\\").contains(r"\windowsapps\")
}

/// The file given with --permissions on the server's command line. Anything else there is an
/// error: passed over, a slip in this option would start the server with no app limit.
pub fn permissions_arg(args: &[String]) -> Result<Option<String>> {
    let mut path = None;
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        let file = match a.strip_prefix("--permissions") {
            Some("") => it.next().map(String::as_str).unwrap_or(""),
            Some(rest) if rest.starts_with('=') => &rest[1..],
            _ => bail!("unknown argument {a:?}; use: mcp [--permissions FILE]"),
        };
        if file.trim().is_empty() || file.starts_with("--") {
            bail!("--permissions needs a file: --permissions FILE or --permissions=FILE");
        }
        if path.replace(file.to_string()).is_some() {
            bail!("--permissions is given twice; one file sets the limit");
        }
    }
    Ok(path)
}

impl Permissions {
    pub fn load(path: Option<String>) -> Result<Self> {
        let p = match path.map(Ok).unwrap_or_else(|| std::env::var("AGENT_WORKSPACE_PERMISSIONS")) {
            Ok(p) => p,
            Err(std::env::VarError::NotPresent) => return Ok(Self::default()),
            Err(e) => bail!("AGENT_WORKSPACE_PERMISSIONS: {e}"),
        };
        #[derive(Deserialize)]
        struct File {
            // No default: with the key misspelt, the list would be empty and set no limit.
            apps: Vec<String>,
        }
        let text = std::fs::read_to_string(&p).with_context(|| format!("could not read the permissions file {p}"))?;
        let f: File = serde_json::from_str(text.trim_start_matches('\u{feff}')).with_context(|| format!("the permissions file {p} must be {{\"apps\": [\"name.exe\"]}}, or {{\"apps\": []}} for no limit"))?;
        let apps: Vec<String> = f.apps.iter().map(|a| a.to_lowercase()).collect();
        Ok(Self { configured: true, path: Some(p), restricted: !apps.is_empty(), apps })
    }

    pub fn check_app(&self, command: &str) -> Result<()> {
        let exe = program(command)?;
        if !self.restricted {
            return Ok(());
        }
        let base = exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_lowercase();
        if self.apps.iter().any(|a| a == &base || a == &exe.to_lowercase()) {
            Ok(())
        } else {
            Err(Refused(format!("{base} is not in the app allowlist ({:?}) this server was started with", self.apps)).into())
        }
    }
}

#[cfg(windows)]
const USAGE: &str = "use: agent-workspace-windows COMMAND
  mcp [--permissions FILE]   the MCP server, on stdin and stdout; FILE is {\"apps\": [\"name.exe\"]}
  install                    set up for this user and add the server to Claude Desktop (also a double click)
  uninstall                  take the server out of Claude Desktop's settings
  doctor                     check this PC
  viewer [ID]                the small window that shows a workspace
  version";

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // Work in real pixels. Without this, on a scaled display Windows shrinks every size and
    // position it reports, while windows still draw in real pixels: pictures come out cut off
    // and clicks land beside their target.
    unsafe { windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let args: Vec<String> = std::env::args().collect();
    if matches!(args.get(1).map(String::as_str), Some("doctor") | Some("version") | Some("--version") | Some("install") | Some("uninstall") | Some("help") | Some("--help") | Some("-h")) {
        unsafe { windows_sys::Win32::System::Console::AttachConsole(u32::MAX) };
    }
    match args.get(1).map(String::as_str) {
        Some("mcp") => server::serve(Permissions::load(permissions_arg(&args)?)?).await,
        // Double-clicked (no arguments): set up for this user.
        None => installer::run(),
        Some("install") => {
            let i = installer::install()?;
            println!("installed; Claude restarted: {}", i.restarted);
            if let Some(list) = i.apps_kept {
                println!("kept the list of allowed apps in {}", list.display());
            }
            Ok(())
        }
        Some("uninstall") => {
            let u = installer::uninstall()?;
            if u.removed {
                println!("removed agent-workspace from {}; the file as it was is next to it. Quit Claude and open it again.", u.config.display());
            } else {
                println!("agent-workspace is not in {}; nothing was changed", u.config.display());
            }
            for other in u.others {
                println!("agent-workspace is also in {}, which another copy of Claude may read; take it out there by hand", other.display());
            }
            Ok(())
        }
        Some("doctor") => {
            println!("{}", serde_json::to_string_pretty(&server::doctor())?);
            Ok(())
        }
        Some("daemon") => daemon::serve(args.get(2).map(String::as_str).unwrap_or(ws::DEFAULT_ID)),
        Some("viewer") => viewer::run(args.get(2).map(String::as_str).unwrap_or(ws::DEFAULT_ID)),
        // Internal, see win::start_apart: start one thing and end, with its pid as exit code.
        Some("start") => std::process::exit(ws::start_command(&args[2..]) as i32),
        Some("version") | Some("--version") => {
            println!("agent-workspace-windows {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

#[cfg(not(windows))]
fn main() {
    let _ = Permissions::default();
    eprintln!("agent-workspace-windows runs on Windows only.");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(app: &str) -> Permissions {
        Permissions { configured: true, path: None, apps: vec![app.into()], restricted: true }
    }

    #[test]
    fn the_allowlist_judges_the_program_that_starts() {
        let p = only("revit.exe");
        for ok in ["revit.exe", r"C:\Program Files\Autodesk\Revit.exe", r#""C:\Program Files\Autodesk\Revit.exe""#] {
            assert!(p.check_app(ok).is_ok(), "{ok}");
        }
        for no in [r"C:\Windows\cmd.exe", r#""C:\Windows\cmd.exe" "C:\revit.exe""#, "C:\\Windows\\cmd.exe\t/c\t\\revit.exe", r#"cmd.exe" /c \revit.exe"#, r#""""#, ""] {
            assert!(p.check_app(no).is_err(), "{no}");
        }
    }

    #[test]
    fn a_name_that_is_not_one_program_is_refused_without_an_allowlist_too() {
        assert!(Permissions::default().check_app(r#""a.exe" "b.exe""#).is_err());
        assert!(Permissions::default().check_app(r"C:\Program Files\a b.exe").is_ok());
        assert!(Permissions::default().check_app(r"\\?\C:\Autodesk\Revit.exe").is_ok());
        assert!(Permissions::default().check_app(r"C:\Autodesk\Rev?t.exe").is_err());
    }

    #[test]
    fn cmd_and_batch_files_have_their_own_rules() {
        let line = |c: &str, a: &[&str]| line_for(c, &a.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(line("cmd.exe", &["/c", r#""C:\Program Files\App\a.exe" -x"#]).unwrap(), r#""cmd.exe" /c ""C:\Program Files\App\a.exe" -x""#);
        assert_eq!(line(r"C:\w\build.cmd", &["a b", "8080"]).unwrap(), r#""C:\w\build.cmd" "a b" 8080"#);
        assert_eq!(line(r"C:\w\build.cmd", &[r"C:\R&D docs\plan.txt", "&calc.exe", "fix it!"]).unwrap(), r#""C:\w\build.cmd" "C:\R&D docs\plan.txt" "&calc.exe" "fix it!""#);
        assert!(line(r"C:\w\%Q%\..\build.cmd", &[]).is_err());
        for no in [r#"x" &calc.exe"#, "%COMSPEC%", "a\nb"] {
            assert!(line(r"C:\w\build.cmd", &[no]).is_err(), "{no}");
        }
    }

    #[test]
    fn an_argument_comes_back_whole() {
        for (a, q) in [("plain", "plain"), ("", r#""""#), ("a b", r#""a b""#), (r"C:\a b\", r#""C:\a b\\""#), (r#"{"a":1}"#, r#""{\"a\":1}""#), ("a\tb", "\"a\tb\""), (r"C:\a\", r"C:\a\"), (r#"/select,"C:\a b.txt""#, r#"/select,"C:\a b.txt""#), (r#""C:\a b""#, r#""C:\a b""#), (r#"say "hi""#, r#""say \"hi\"""#)] {
            assert_eq!(quote_arg(a), q);
        }
    }

    #[test]
    fn permissions_on_the_command_line_are_never_passed_over() {
        let arg = |a: &[&str]| permissions_arg(&["aw.exe", "mcp"].iter().chain(a).map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(arg(&[]).unwrap(), None);
        assert_eq!(arg(&["--permissions", r"C:\p.json"]).unwrap().as_deref(), Some(r"C:\p.json"));
        assert_eq!(arg(&[r"--permissions=C:\p.json"]).unwrap().as_deref(), Some(r"C:\p.json"), "the server starts with no app limit");
    }

    #[test]
    fn permissions_with_no_file_are_an_error() {
        let r = permissions_arg(&["aw.exe".into(), "mcp".into(), "--permissions".into()]);
        assert!(r.is_err(), "{r:?}: the server starts with no app limit");
        for bad in [&["--permissions="][..], &["--permissions", ""], &["--permissions", "--permissions", "p.json"], &["--permission", "p.json"], &["--permissions:p.json"], &["p.json"], &["--permissions", "p.json", "--permissions=q.json"]] {
            let r = permissions_arg(&["aw.exe", "mcp"].iter().chain(bad).map(|x| x.to_string()).collect::<Vec<_>>());
            assert!(r.is_err(), "{bad:?} gives {r:?}");
        }
    }

    fn load(name: &str, body: &str) -> Result<Permissions> {
        let p = std::env::temp_dir().join(format!("agentws-permissions-{name}-{}.json", std::process::id()));
        std::fs::write(&p, body).unwrap();
        let r = Permissions::load(Some(p.display().to_string()));
        std::fs::remove_file(p).unwrap();
        r
    }

    #[test]
    fn a_permissions_file_without_a_list_of_apps_does_not_mean_no_limit() {
        assert!(load("good", r#"{"apps":["revit.exe"]}"#).unwrap().check_app("cmd.exe").is_err());
        assert!(load("none", r#"{"apps":[]}"#).unwrap().check_app("cmd.exe").is_ok());
        for bad in [r#"{"app":["revit.exe"]}"#, r#"{"Apps":["revit.exe"]}"#] {
            let lets_cmd_run = load("bad", bad).is_ok_and(|p| p.check_app("cmd.exe").is_ok());
            assert!(!lets_cmd_run, "{bad} lets every program start");
        }
        // A key the server does not know, next to the list, is no reason to refuse the file.
        assert!(load("note", r#"{"note":"for the office","apps":["revit.exe"]}"#).unwrap().restricted);
    }

    #[test]
    fn a_permissions_file_may_start_with_a_byte_order_mark() {
        let p = load("bom", "\u{feff}{\"apps\":[\"revit.exe\"]}");
        assert!(p.as_ref().is_ok_and(|p| p.restricted), "the server does not start: {p:?}");
    }
}

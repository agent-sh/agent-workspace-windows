//! An MCP client may end its server together with everything the server started
//! (taskkill /T /F), for example after a call that took long. The workspace, its launched programs
//! and their unsaved work must still be there for the next server.
#![cfg(windows)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Server {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
    n: u64,
}

impl Server {
    fn start(home: &std::path::Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-workspace-windows")).arg("mcp").env("LOCALAPPDATA", home).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server { child, out, n: 0 };
        s.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}));
        s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }

    fn send(&mut self, v: Value) {
        let w = self.child.stdin.as_mut().unwrap();
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.n += 1;
        let id = self.n;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "the server ended during {method}");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v["result"].clone();
            }
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        let t = r["content"][0]["text"].as_str().unwrap_or_default().to_string();
        assert_ne!(r["isError"], true, "{name}: {t}");
        serde_json::from_str(&t).unwrap_or(Value::String(t))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ends the workspace and removes the test's state, also when a check fails.
struct Cleanup {
    home: std::path::PathBuf,
    id: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Server::start(&self.home).tool("workspace_stop", json!({"id": self.id}));
        std::thread::sleep(Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn is_ours(pid: &Value) -> bool {
    let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).contains("agent-workspace")
}

#[test]
fn a_workspace_outlives_a_server_ended_with_its_process_tree() {
    let home = std::env::temp_dir().join(format!("agentws-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let id = format!("outlive{}", std::process::id());
    let _cleanup = Cleanup { home: home.clone(), id: id.clone() };
    let mut a = Server::start(&home);
    let started = a.tool("workspace_start", json!({"id": id, "acknowledge_hidden_workspace": true, "open_viewer": true}));
    assert_eq!(started["daemon"], "running", "{started}");
    assert!(started["viewer"]["pid"].as_u64().unwrap_or(0) > 0, "{started}");
    a.tool("workspace_launch_app", json!({"id": id, "command": r"C:\Windows\System32\charmap.exe"}));
    let before = a.tool("workspace_status", json!({"id": id}));
    assert_eq!(before["apps"][0]["running"], true, "{before}");

    let log = std::fs::read_to_string(home.join("agent-workspace-windows").join(&id).join("events.jsonl")).unwrap();
    let daemon = log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|e| e["kind"] == "daemon_start").unwrap()["detail"]["pid"].clone();
    assert!(is_ours(&daemon) && is_ours(&started["viewer"]["pid"]));

    let ended = Command::new("taskkill").args(["/T", "/F", "/PID", &a.child.id().to_string()]).output().unwrap();
    assert!(ended.status.success(), "{ended:?}");
    a.child.wait().unwrap();
    std::thread::sleep(Duration::from_secs(1));

    let mut b = Server::start(&home);
    let after = b.tool("workspace_status", json!({"id": id}));
    assert_eq!(after["live"], true, "{after}");
    assert_eq!(after["apps"][0]["running"], true, "{after}");
    assert_eq!(after["apps"][0]["pid"], before["apps"][0]["pid"]);
    assert!(is_ours(&daemon), "the daemon went with the server");
    assert!(is_ours(&started["viewer"]["pid"]), "the viewer went with the server");
}

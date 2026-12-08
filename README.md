# agent-workspace-windows

A hidden Windows desktop that an AI agent controls over MCP. Apps run there, never on the user's screen; the user's mouse, keyboard and focus stay theirs. The Windows sibling of [agent-workspace-linux](https://github.com/agent-sh/agent-workspace-linux), with the same tool names where the meaning is the same.

## How it works

- **Workspace** = a named Win32 desktop (`CreateDesktop`) in the user's session plus a job object that holds every app launched into it. `workspace_stop` ends the job.
- **Daemon** = one helper process per workspace, started inside that desktop and job, reached over a named pipe (`\\.\pipe\agentws-<id>`). Input and UI Automation run there, like the per-display daemon on Linux. It also keeps the desktop alive.
- **Screenshots** = every window captured with `PrintWindow(PW_RENDERFULLCONTENT)` and composited in stacking order.
- **Input** = posted window messages (clicks, keys, Unicode text) to the target control, with modifier state shared through the target's input queue; UI Automation for controls that ignore posted clicks.
- **Viewer** = a small always-on-top window on the user's screen that mirrors the workspace, with P pause, R resume, S stop.
- **Batches and recipes**: `workspace_batch` runs many steps in one call with one screenshot at the end; every step is logged, and `recipe_save` turns a run that worked into a reusable recipe with `{{params}}`; `recipe_run` replays it. The agent keeps its own recipe book.

## Measured (Windows 11 26100, VM without GPU)

| Operation | Time |
|---|---|
| Classic controls: click, key, type, WM_SETTEXT, BM_CLICK | 4-70 ms |
| UI Automation reads (tree, find, read) | 20-60 ms |
| UI Automation actions (Invoke, SetValue, SetFocus) on WPF | ~2000 ms |
| Full workspace screenshot 1280x800 | ~40 ms |
| 9-step batch on a Win32 dialog | ~0.5 s |

The 2 s on UI Automation actions is Windows' own behaviour on a desktop that is not the input desktop: Microsoft's managed UIA client inside a hidden desktop measured 2002-2009 ms per Invoke, against 1-8 ms on the normal desktop. Prefer keyboard routes (shortcuts, Tab, Enter, Alt key tips) for WPF apps; use UIA actions where nothing else reaches.

## Limits

- Needs the user's logged-in session (Claude Desktop runs MCP servers there). An ssh or service session has no desktop to create workspaces in.
- WPF apps draw nothing on a hidden desktop unless launched with `software_render=true` (turns WPF software rendering on for the user just around the launch).
- WPF ignores posted mouse clicks (it reads the real cursor); use keys or `workspace_ui_invoke`.
- Microsoft Store apps open on the user's desktop; launch classic programs only (refused by path).
- The clipboard is shared with the user (window station wide); typing uses `WM_CHAR`, not the clipboard.
- Not a sandbox: apps run as the user with the user's files and network.

## Build

Cross-compiled from Linux: `cargo build --release --target x86_64-pc-windows-gnu` (needs `mingw-w64`).

## Use

```json
{ "mcpServers": { "agent-workspace": { "command": "C:\\path\\agent-workspace-windows.exe", "args": ["mcp"] } } }
```

`agent-workspace-windows doctor` checks the machine. Options: `--permissions FILE` (`{"apps": ["revit.exe"]}` limits what can be launched), `AGENT_WORKSPACE_RECIPES` (recipe folder).

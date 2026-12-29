# agent-workspace-windows

A hidden Windows desktop that an AI agent controls over MCP. Apps run there, never on the user's screen; the user's mouse, keyboard and focus stay theirs. The Windows sibling of [agent-workspace-linux](https://github.com/agent-sh/agent-workspace-linux), with the same tool names where the meaning is the same.

## How it works

- **Workspace** = a named Win32 desktop (`CreateDesktop`) in the user's session plus a job object that holds every app launched into it. `workspace_stop` ends the job. An app is known by its pid and its start time, so a program that got the pid of an app that had ended is never taken for it.
- **Daemon** = one helper process per workspace, started inside that desktop and job, reached over a named pipe (`\\.\pipe\agentws-<id>`). Input and UI Automation run there, like the per-display daemon on Linux. It also keeps the desktop alive.
- **A server that ends** = the daemon, the viewer and launched programs are no descendants of the MCP server, so a client that ends its server with the whole process tree (`taskkill /T`, for example after a long call), or that quits, leaves the workspace and unsaved work in place, and the next server picks it up. It runs until `workspace_stop`, Stop in the viewer or sign-out. A `workspace_run_app` command is still a child of its server and ends with its process tree. The daemon and the viewer keep the exe open: stop the workspaces before replacing it by hand.
- **A program that hangs** = a step waits at most 5 s for each answer it needs from a program, then goes on or says that the program does not answer. A picture is taken without the window of a program that does not draw it in time, with a note that names it. `workspace_stop` always ends such a program.
- **Screenshots** = every window captured with `PrintWindow(PW_RENDERFULLCONTENT)` and composited in stacking order.
- **Input** = posted window messages (clicks, keys, Unicode text) to the target control, with modifier state shared through the target's input queue; UI Automation for controls that ignore posted clicks.
- **Window targets** = tools and steps name a window by `title_contains`, `class_contains`, `window_id`, `pid` or `app` (the name or app_id from launch; of several apps with one name, the one started last that still runs). An app the workspace never started, or a value that cannot be read, is an error, never "any window". A step with no target takes the window of the step before it, else the one on top. In a batch, a field that an action does not take (`title` where it is `title_contains`) is refused by name before any step runs, in saved recipes too.
- **Finding controls** = one UI Automation search that runs in the app's own process and returns every match with its properties in one call, shallowest match first. If an app refuses it, the daemon walks the tree one element at a time. In Revit's main window the search runs while the window's system menu is open, for about a second: Revit then does no other work between two answers, and a search that took 20 s and more takes 1 to 2 s. The selection and a running command stay. The searches of one step end after 30 s in all with an error that says so; a step that ends like that has pressed nothing and will not press later. `ui_wait` ends at its `timeout_ms`, or up to about 9 s later when a search is still under way. While the agent is paused no menu is opened, so a search of Revit's main window is as slow as before and may run out of time.
- **Revit's drawing** = `workspace_look`. Direct3D presents nothing on a desktop nobody looks at, so the drawing area is blank in every window capture. Revit can still render it: `look` drives its Export Image dialog (visible part of the window, at the drawing area's own width) and pastes the picture in place, so the result is in workspace pixels and can be clicked. With `x`, `y`, `width`, `height` it returns that part enlarged. It works in sketches and keeps the selection. Shortcuts (one to three letters in a `keys` step) go to the drawing whatever has the keyboard, and a typed length goes on into the box Revit opens for it. It needs a keyboard shortcut for the command `ID_FILE_PRINT_TO_IMAGE` and says so when there is none.
- **Revit's commands** = the batch step `{"action":"command","name":"Project Information"}` (or an id such as `ID_EXPORT_PDF`) reads the user's own `KeyboardShortcuts.xml` and sends the shortcut set there, so remembered keys that the user changed do no harm. Revit writes that file the first time a shortcut is changed. It works for commands that have a shortcut (letters, a function key or a chord), while a drawing view is open. A name that fits several commands, or none, is refused with the candidates. `ui_invoke` with a command id takes the same route when it has a shortcut.
- **Waiting** = `{"action":"wait_ready"}` returns as soon as the program's window answers at once and its process has been quiet for `quiet_ms` (400), and fails after `timeout_ms` (30 s). After `launch` it waits for that program's window. It does not see work done by another process or a server; wait for the result there.
- **Learning** = give `workspace_batch` a `goal` and a batch that works is kept as a draft recipe (the rounds of one job, given the same goal, become one draft; the newest 40 stay); a draft that later runs through `recipe_run` moves into the book. Batches with `recordable=true`, console commands, arguments, environment variables or addresses with a query are never kept by themselves. `note_add` keeps one lesson under a topic; `guide_search` returns the best sections of the guides, the notes and the recipes. Notes live in `AGENT_WORKSPACE_NOTES`, else in `learned` next to the recipe folder, with a `journal.jsonl` of every batch.
- **Viewer** = a small always-on-top window on the user's screen that mirrors the workspace, with Pause and Stop buttons (keys P, R, S) and the workspace's purpose. It opens with a new workspace without taking the keyboard, keeps the place and size the user gave it, closes with the workspace, and speaks English or Hebrew after the Windows display language. `open_viewer=false` leaves it out. Revit's drawing shows as of the last `workspace_look`, as long as the same view is open.
- **Batches and recipes**: `workspace_batch` runs many steps in one call with one screenshot at the end; every step is logged, and `recipe_save` turns a run that worked into a reusable recipe with `{{params}}`; `recipe_run` replays it. A step with `optional: true` may fail without stopping the batch, and one with `unless_window` is skipped while that window is open. The agent keeps its own recipe book. A recipe goes by the name of its file, and `recipe_list` also names the files it cannot use, with the reason.
- **Browser** = `workspace_open_browser` starts Chrome (or Edge, which every Windows 11 PC has) inside the workspace with its own `--user-data-dir` in the workspace state folder and DevTools on `127.0.0.1` with a random port. `workspace_browser_*` tools talk to it over the Chrome DevTools Protocol (a small built-in WebSocket client, no extra dependency): snapshot (title, url, text, headings, links, inputs with selectors), navigate, click (CSS selector, visible text or viewport point; trusted DevTools mouse events, DOM events as a fallback), type (`Input.insertText`, optional Enter), search results, screenshot (`Page.captureScreenshot`). None of it needs the window to paint. The user's own browser and profiles are never touched.
- **Commands** = `workspace_run_app` runs a console command on the hidden desktop, inside the workspace job and a job of its own (so `kill_on_timeout` ends the whole tree), with stdout and stderr in files; only those handles are inherited.
- **Clipboard** = the Windows clipboard belongs to the window station, which the workspace shares with the user, so the agent never uses it. `workspace_set_clipboard` / `workspace_get_clipboard` keep a private, per-workspace clipboard (a file in the state folder, at most 64 KiB, its text never in the event log), and `workspace_paste_text` inserts text directly: DevTools `insertText` in a workspace browser page, `EM_REPLACESEL` in Edit and RichEdit controls (WinForms TextBox included), Unicode `WM_CHAR` anywhere else. Copy and paste key chords are intercepted (next point); copy and paste that an app does from its own menus or buttons still go through the shared clipboard, so do not use those.
- **Terminals** = `workspace_run_in_terminal` starts a program in a Windows pseudo console (ConPTY) owned by the workspace daemon, on the workspace desktop and inside its job. There is no window: input goes straight into the console's input pipe (`workspace_terminal_input`, tmux key names), and the output feeds a VT screen model (the `vt100` crate), so `workspace_terminal_read` returns the screen as exact text, cursor and exit code included; `attributes=true` adds `styled_lines` (runs of text with colors and bold, dim, italic, underline, inverse).
- **App logs** = every app started in the workspace (launch, run_app, terminals, profile apps) writes stdout and stderr to files in the state folder (a terminal keeps its raw console output); `workspace_read_app_log` reads them, also after the app ended or the workspace stopped, and `workspace_wait_app` waits for an exit (`kill_on_timeout`). Apps also get `AGENT_WORKSPACE_ID`, `_SESSION_ID`, `_RUNTIME_DIR`, `_DESKTOP` and `_PIPE` (`workspace_env`).
- **Copy, cut and paste keys** = `ctrl+c` / `ctrl+insert`, `ctrl+x` / `shift+delete` and `ctrl+v` / `shift+insert` (in `key` steps, `workspace_key`, `workspace_key_window` and batches) never reach the app, because the app would use the user's clipboard. Copy and cut read the selection of the focused control instead: a workspace browser page through DevTools (the focused field's selected range, else `window.getSelection()`), an Edit control with `EM_GETSEL` + `WM_GETTEXT`, anything else through UI Automation's TextPattern. The text goes to the workspace's private clipboard; cut also deletes the selection. Paste inserts the private clipboard the way `workspace_paste_text` does. The step result names the route. If the selection cannot be read, or nothing is selected, the step fails and no key is sent.
- **Privacy of typed text** = steps that type, paste or set text log only its size unless the batch or recipe run has `recordable=true`; `recipe_save` turns text it did not log into `{{text_1}}`, `{{text_2}}` parameters. Live control is checked again before every batch step.
- **Recipe targets** = a step logged with a window named only by session ids (window_id, pid, a generated app id) also gets a lasting target: `class_contains` with the class's stable part (no WinForms app-domain hash, WPF GUID or MFC address), plus `title_contains` (the title without unsaved markers such as `*` or `●`) when other windows share that class and class plus title is unique. `recipe_save` drops the session ids and refuses steps that have no lasting target, as on Linux.
- **Profiles** = saved setups in `%LOCALAPPDATA%\agent-workspace-windows\profiles.json` (size, cwd, env, setup commands, startup apps), shaped like the Linux version's; `{workspace_dir}` in a command stands for the workspace state folder. `workspace_open_profile` starts the workspace, runs the setup commands and launches the apps in one call.
- **App limit** = `mcp --permissions FILE`, or `AGENT_WORKSPACE_PERMISSIONS`, names the file that lists which programs may start. The server refuses to start when it cannot follow that: an option without its file, given twice or misspelt, or a file without a list named `apps`. An empty list sets no limit.

## Measured (Windows 11 26100, VM without GPU)

| Operation | Time |
|---|---|
| Classic controls: click, key, type, WM_SETTEXT, BM_CLICK | 4-70 ms |
| Paste 16-30 characters (EM_REPLACESEL, WM_CHAR, browser insertText) | 43-64 ms |
| `workspace_open_browser` (Edge, fresh profile, page loaded) | 0.3-0.4 s |
| Browser snapshot, navigate (local page), type | 4-30 ms |
| Browser click (DevTools mouse, includes a 80 ms settle check) | ~250 ms |
| Browser screenshot 1256x708 (DevTools) | 31-45 ms |
| `workspace_run_app` `cmd /c echo` | 24-60 ms |
| `workspace_open_profile` (setup command + Edge) | ~0.35 s |
| `workspace_run_in_terminal` (cmd.exe, first screen) | ~0.37 s |
| `workspace_terminal_input` / `workspace_terminal_read` | 2-45 ms (+ wait_ms) |
| Per-window click, drag, scroll, key, type, paste | 43-110 ms |
| `workspace_read_app_log`, manifest, artifacts, env, ipc_info | 0-16 ms |
| UI Automation reads (tree, find, read) | 20-60 ms |
| UI Automation actions (Invoke, SetValue, SetFocus) on WPF | ~2000 ms |
| Revit LT 2027 (hidden, 388 controls): click a ribbon tab or button by position | 2.5-2.8 s (finding it: 0.3 s) |
| Revit LT 2027: `workspace_look`, 3319x1700 drawing area | 2.0-2.9 s |
| Revit LT 2027: press a ribbon tab by name, first time / again | ~34 s / ~2.5 s |
| Full workspace screenshot 1280x800 | ~40 ms |
| 9-step batch on a Win32 dialog | ~0.5 s |

The 2 s on UI Automation actions is Windows' own behaviour on a desktop that is not the input desktop: Microsoft's managed UIA client inside a hidden desktop measured 2002-2009 ms per Invoke, against 1-8 ms on the normal desktop. Prefer keyboard routes (shortcuts, Tab, Enter) for WPF apps; use UIA actions where nothing else reaches. The menus of a plain WPF menu bar close again at once on such a desktop, by UIA and by Alt keys, so use the shortcut of the command or a button for it; the step says so when it happens.

## Limits

- Needs the user's logged-in session (Claude Desktop runs MCP servers there). An ssh or service session has no desktop to create workspaces in.
- Revit's drawing area comes out blank in plain screenshots of a hidden desktop; use `workspace_look`. Clicks, keys and shortcuts do reach it. The picture is an export, so it does not show the highlight of selected elements, temporary dimensions or the cursor's preview; the ribbon and Properties show what is selected.
- WPF apps draw nothing on a hidden desktop unless launched with `software_render=true` (turns WPF software rendering on for the user just around the launch, then puts the user's own setting back; if the server ends in between, the next one does that when it starts). Two such launches of two servers take turns.
- WPF ignores posted mouse messages (it reads the real cursor). A single left click in a WPF window therefore presses the control under the point through UI Automation; right clicks, double clicks and drags do not reach WPF. A web page embedded in one (WebView2, such as Revit's Project Browser) takes them all.
- Microsoft Store apps open on the user's desktop; launch classic programs only (refused by path).
- A link or a Help button that a program hands to Windows opens in the user's own browser, and that may be on the user's desktop. Open pages with `workspace_open_browser`.
- The clipboard is shared with the user (window station wide), so the agent has a private workspace clipboard instead and pastes by inserting text. Copy/cut/paste key chords are handled with that private clipboard; an app's own Copy or Paste menu item still uses the shared one. The `keys` step sends plain keys only (no chords).
- The workspace has no foreground window: Windows keeps activation per thread on a desktop nobody looks at, so `workspace_active_window` reports the window that holds it (or the top one) and its focused control.
- Browser tools reach only browsers the workspace started (found from the app's `--user-data-dir` and its `DevToolsActivePort` file). A `browser-session` profile opens an existing profile folder with its logins: use a copy, since a browser opens one profile in one process.
- Terminals live in the workspace daemon: a daemon that ends (`workspace_stop`) takes its terminals' screen models with it; the logs stay. The console has no window, so there is nothing to screenshot; read it as text.
- The workspace pointer is virtual: posted input carries coordinates and `workspace_pointer` reports where the last pointer input went. The real cursor is the user's and never moves.
- `workspace_wait_app` reports the exit code of terminals and of apps it saw exit; for an app that had already exited before the call, Windows no longer has its code.
- `workspace_paste_window` accepts Linux's `key` (paste chord) and ignores it: nothing is pasted through the clipboard.
- Not a sandbox: apps run as the user with the user's files and network.


## Compared with agent-workspace-linux

| Area | Linux | Windows (this repo) |
|---|---|---|
| Isolation | Own display server per workspace (6 backends: X11, i3, KWin, GNOME, Hyprland, COSMIC); private input, focus, clipboard | Own Win32 desktop in the user's session; private input and focus; clipboard shared with the user |
| Daemon + IPC | Per-workspace daemon, Unix socket | Per-workspace daemon inside the hidden desktop, named pipe |
| Apps | launch, run_app (stdout), terminal/TUI tools, app logs, wait_app, profiles with setup and startup apps | launch (job object, dry_run), run_app (exit code, stdout/stderr tails, kill_on_timeout ends the tree), list, kill, read_app_log, wait_app; software_render for WPF |
| Terminals | xterm + tmux: run_in_terminal, terminal_read, terminal_input | ConPTY in the workspace daemon + VT screen model: run_in_terminal (dry_run), terminal_read, terminal_input (tmux key names); no window needed |
| Profiles | path, list, get, check, validate, template, put, import, export, delete, open_profile, run_profile_setup, launch_profile_apps | the same tools; JSON with `{workspace_dir}` placeholders |
| Browser | Workspace-owned Chrome over CDP: open, targets, snapshot, navigate, search results, click | Workspace-owned Chrome or Edge over CDP: open, targets, snapshot (with inputs), navigate, search results, click, plus type and screenshot; browser steps in batches and recipes |
| Windows | list, active, wait, focus/raise/minimize/show/move/resize/close, per-window screenshot | the same, plus focus/close_matching |
| Input | click, move, drag, scroll, key, type, paste, clipboard get/set, pointer; *_window variants | the same tools and *_window variants (window-relative coordinates); paste inserts text instead of sending a chord; the clipboard tools use a private workspace clipboard; the pointer is virtual (the real cursor is the user's) |
| Accessibility | not exposed as tools | ui_tree, ui_find, ui_invoke, ui_set_value, ui_read (UI Automation) |
| Speed features | none | workspace_batch (many steps, one screenshot), recipe book (recipe_save from the event log, recipe_run) |
| Agent UX | agent_context, session_brief, task_plan, action_catalog, guardrails, manifest, artifacts, env, ipc_info, cleanup_stale | the same tools, plus doctor, status, events, guides; env lists the AGENT_WORKSPACE_* variables and the desktop name (Windows has no DISPLAY) |
| Viewer | GPUI monitor, list/close viewers | Win32 mirror window with pause/resume/stop; list/close viewers from its own registry |
| Recorded text | typed text logged only with recordable=true | the same |
| Setup | install.sh, npm, Codex page | double-click self-installer (optional build-time profile and bundled skills/guides) |
| Control and permissions | live control, app allowlist ceiling | same model: mutating tools are blocked while paused or read_only, or while the file that holds this cannot be read (dry runs allowed; stop, kill, closing viewers and the viewer itself stay available), batches stop before the next step when control changes, and the allowlist covers launch, run_app, terminals, the browser and profile apps |

## Build

Cross-compiled from Linux: `cargo build --release --target x86_64-pc-windows-gnu` (needs `mingw-w64`); unit tests run under Wine (`cargo test --target x86_64-pc-windows-gnu --no-run`, then run the test exe with `wine64`). CI builds on `windows-latest` with clippy `-D warnings` and `cargo test`; a `v*` tag builds the release exe and attaches it with a `.sha256` and the skill folder as a zip.

## Use

```json
{ "mcpServers": { "agent-workspace": { "command": "C:\\path\\agent-workspace-windows.exe", "args": ["mcp"] } } }
```

`agent-workspace-windows doctor` checks the machine. Double-clicked, the exe installs itself for the current user and adds itself to Claude Desktop; build with `AW_SETUP_PROFILE=profile.json` (apps, recipe folder, dialog text, `rtl`) and `AW_BUNDLE_GUIDES=dir` (skills to install into `%USERPROFILE%\\.claude\\skills`) to tailor it. Options: `--permissions FILE` (`{"apps": ["revit.exe"]}` limits what can be launched), `AGENT_WORKSPACE_RECIPES` (recipe folder), `AGENT_WORKSPACE_NOTES` (learned notes).

Setup can run again over an older copy. It checks Claude's config first and then ends the copy that runs: open workspaces lose their viewer and their terminals. It keeps what you added to its entry in Claude's config, and a list of allowed apps that is already on the PC, in `%LOCALAPPDATA%\AgentWorkspace\permissions.json`. A build with a list of its own sets it only when there is no list yet or the list is empty, and setup says when it kept another one; delete the file to get the build's list.

`agent-workspace-windows uninstall` takes the server out of Claude Desktop's config. Only its own entry goes, the file is replaced in one step, and a copy of it as it was stays next to it. Quit Claude and open it again afterwards. The program (`%LOCALAPPDATA%\AgentWorkspace`), profiles and logs (`%LOCALAPPDATA%\agent-workspace-windows`), installed skills, recipes and notes stay; delete them by hand if you do not want them.

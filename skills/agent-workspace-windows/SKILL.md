---
name: agent-workspace-windows
description: Use when a task needs a Windows app driven in the background without touching the user's screen, mouse or keyboard - a hidden Windows desktop the agent owns (agent-workspace-windows MCP tools), for app work such as Revit LT, dialogs, forms, exports, or app QA. Covers starting a workspace, launching apps (software_render for WPF), working in batches, keyboard versus UI Automation, and keeping a recipe book of jobs that worked. Not for the user's own desktop windows.
---

# agent-workspace-windows

A desktop of your own on the user's PC. Apps you launch there stay off their screen, except for one small window that shows your work live, and your input never moves their mouse. It is not a sandbox: apps act as the user.

## Start of a task

1. `workspace_doctor` once per session; `mcp_agent_context` to see control mode, workspaces, apps, windows and browser pages in one call; `recipe_list` every task. A recipe whose `use_when` fits turns the job into one `recipe_run`; files under `unreadable` cannot be used, for the reason given there. `profile_list`: a saved profile starts everything with one `workspace_open_profile`.
2. `workspace_start` with `acknowledge_hidden_workspace=true` and a short purpose in the user's language. A small window opens on their screen and shows your work live, with that purpose and Pause and Stop buttons; `open_viewer=false` only when they do not want it. In Revit it shows the drawing as of your last look, so end a batch with a look.
3. `workspace_launch_app` with the full path of a classic program. WPF apps (Revit and its ribbon) need `software_render=true`, or their windows capture blank.

## Work in rounds, not single actions

Look once (`workspace_observe`), plan the next 3-15 steps you are sure of, run them in one `workspace_batch`, look at the one screenshot it returns. The batch stops at the first failing step and says which and why. A step with a field its action does not take is refused before anything runs, and so is a recipe saved with one: repair it with `recipe_save` and `replace=true`.

Pick the fastest route per control:
- **Keys** (about 70 ms): shortcuts (`{"action":"keys","keys":"VG"}`), `key` with modifiers (`ctrl+s`), Tab, Enter, Esc, and Alt keys for the menus of classic apps. Works for WPF and classic apps, but a plain WPF menu bar closes its menus again at once: use the shortcut of the command, or a button for it.
- **Classic Win32 and Windows Forms controls** (a few ms): `click` at coordinates, `type`, `ui_invoke` / `ui_set_value` on buttons and edit boxes (sent as window messages). Clicks and `ui_invoke` also work on their menus and on the buttons of the title bar; open the menu in one step, press its entry in the next.
- **UI Automation reads** (20-60 ms): `workspace_ui_tree`, `ui_find`, `ui_read` to locate and check controls.
- **UI Automation actions on WPF** (about 2 s each, a Windows limit on hidden desktops): `ui_invoke`, `ui_set_value`. Use them when no key route exists.
- A single left `click` in a WPF window presses the control under the point (0.3.2 and later). In large windows such as Revit this is the fast way: take the position from the screenshot, divided by its `scale`. Finding a control by name there takes about half a minute the first time and is quick when repeated. Right clicks, double clicks and drags do not reach WPF, but they do reach web panels inside it, such as Revit's Project Browser.

### Revit

- See the drawing with `workspace_look` or a `{"action":"look"}` step at the end of a batch: plain screenshots show the drawing area blank. Pass `x`, `y`, `width`, `height` to enlarge a part. What you see there you can click.
- Prefer shortcuts (`{"action":"keys","keys":"WA"}`) to ribbon clicks. Views open with a `double_click` in the Project Browser.
- Select many things with a `drag` across the drawing (left to right takes what is wholly inside, right to left everything it touches), then the ribbon's Filter: `workspace_ui_tree` lists its categories with their positions. `delete` and `ctrl+z` go to the drawing after a click or a drag there.
- Look after every change. The picture does not highlight the selection: read it from the ribbon tab (Modify | Walls) and Properties.

Never put deleting, overwriting files, or anything the user must approve into a batch.

## Web pages: the workspace browser

- `workspace_open_browser` (Chrome when installed, else Edge) starts a browser inside the workspace on its own fresh profile. Never point `user_data_dir` at the user's own browser profile.
- Read with `workspace_browser_snapshot` (text, links, and inputs with ready CSS selectors); act with `workspace_browser_navigate`, `workspace_browser_click` (selector, visible text, or viewport point), `workspace_browser_type` (`submit=true` presses Enter, with `wait_ms` for a login that a script of the page takes long over; in a list it picks the entry). Look with `workspace_browser_screenshot`: its pixels are the page viewport, the same numbers `viewport_x`/`viewport_y` take.
- A box of the page (alert, confirm, "leave this page?") stops the page until it is answered. The step that opened it returns `dialog` with its text: press its button with `workspace_ui_invoke` in the browser window (`name="OK"`, `class_contains="Chrome_WidgetWin"`), and do not repeat the click.
- In batches: `browser_navigate`, `browser_click`, `browser_type`, `browser_snapshot`, `browser_search_results`, `browser_screenshot`, `browser_open`. They work in recipes like any step.

## Terminals and command-line programs

- `workspace_run_in_terminal` (a pseudo console with no window), then `workspace_terminal_read` for the screen as text and `workspace_terminal_input` for text and keys (`Enter`, `Up`, `C-c`, ...). Read with `wait_ms` after input so the program has time to draw; `attributes=true` adds colors and styles when they matter (highlighted menu items, errors in red). Prefer this to screenshots for TUIs and shells.
- `workspace_read_app_log` gives any app's stdout/stderr, also after it ended; `workspace_wait_app` waits for an exit (`kill_on_timeout=true` for things that may hang).

## Commands, text and the clipboard

- `workspace_run_app` runs a console command inside the workspace and returns its exit code and output; set `timeout_ms` and `kill_on_timeout=true` for anything that may hang.
- The Windows clipboard is the user's. Copy/cut/paste chords (`ctrl+c`, `ctrl+x`, `ctrl+v`, `ctrl+insert`, `shift+delete`, `shift+insert`) sent with `key` are handled inside the workspace: copy and cut read the selection into the private clipboard (cut deletes it), paste inserts the private clipboard. If the selection cannot be read the step fails and nothing is sent. Use `workspace_paste_text` (inserts text into the focused field: browser, Edit, or any control) and the private `workspace_set_clipboard` / `workspace_get_clipboard`. Pasted text is logged only as its size (unless the batch is `recordable=true`), so a recipe saved from it asks for `text_1`, `text_2`, ... as parameters.

## Windows

Do not press a program's Help buttons and web links: Windows may open them in the user's own browser on the user's desktop. Open pages with `workspace_open_browser`.

Every window filter takes `title_contains`, `class_contains`, `window_id`, `pid` or `app` (the name or app_id from launch), which is the program's window or dialog even while a menu of it is open. A window that waits for a dialog takes no clicks, keys, text or values: the error names the dialog, so answer that first. An `app` the workspace did not start is an error that lists the apps it did.

`workspace_active_window` says where keys go. `workspace_click_window`, `_drag_window`, `_scroll_window` (direction + amount), `_key_window` (chords such as `ctrl+s`), `_type_window`, `_paste_window` and `_move_pointer_window` take coordinates relative to the window's top-left corner. `workspace_raise_window`, `workspace_minimize_window`, `workspace_show_window` (also finds minimized windows), `workspace_focus_matching_window` and `workspace_close_matching_window` (`dry_run=true` first) wait for a matching window when given `timeout_ms`.

## Keep the recipe book (your own tool, write it while you work)

- Give every `workspace_batch` a `goal` in the user's words. A batch that works is kept as a draft recipe; a draft that works again through `recipe_run` joins the book.
- `guide_search` before each kind of task and whenever a step fails: it covers guides, notes and recipes. `note_add` after finding a way around a problem or being corrected.
- When a step fails, find another way (search, look again, another route) before reporting that it cannot be done.
- After any job of two or more rounds that worked and that the user may ask for again, call `recipe_save` with `from_events_since` (from the batch result), a `use_when` in the user's words, `before`, `check`, and `{{params}}` for values that change. Prefer keys and names over coordinates; record `window_size` when you use coordinates.
- Use: `recipe_run` with params, then check the screenshot against `check`.
- An app that has just started may drop a key. Repeat this pair a few times: `{"action":"key","key":"ctrl+n","optional":true,"unless_window":{"title_contains":"New Project"}}`, then `{"action":"wait_window","title_contains":"New Project","timeout_ms":6000,"optional":true,"unless_window":{"title_contains":"New Project"}}`. The wait between the presses is what keeps the key from being sent twice. End with a plain `wait_window` that must succeed. A step with `unless_window` is skipped while that window is open; `optional` never passes over a pause, a stop or an app that is not allowed.
- After a step that makes the program work, use `{"action":"wait_ready"}` instead of a fixed `wait`: it returns as soon as the program answers and is quiet. For work another process does (a download, a converter), wait for its result instead.
- Revit commands: `{"action":"command","name":"Project Information"}` sends the shortcut set on this computer, while a drawing view is open; a command without one is refused, and then its button is pressed. Do not type shortcuts from memory, the user may have changed them.
- A recipe that clicks or draws at fixed places starts with a `wait_window` on the exact window it was made for, so that it stops anywhere else.
- Repair: when a recipe fails, finish the job step by step, then `recipe_save` the same name with `replace=true`. A recipe that failed twice in a row is marked broken; a run ended by a pause or by a workspace that is stopped or gone does not count.
- No passwords or private content in recipes.

## Control and teardown

- If `mcp_control_state` is paused or read_only, stop acting and tell the user; resume only when they ask (`confirmed_user_request=true`).
- `workspace_stop` when the work is done or the user asks; `dry_run=true` shows what would close. `workspace_cleanup_stale` (`dry_run=true` first) removes state folders of stopped workspaces.
- Typed, pasted and set text is logged only as its size. Pass `recordable=true` to `workspace_batch` / `recipe_run` only when the text may be stored; a recipe saved from unrecorded steps asks for `text_1`, `text_2` ... as parameters.
- `workspace_guardrails` has the rules in machine-readable form; `mcp_session_brief` and `mcp_task_plan` suggest the next tools and where to stop for approval.
- `mcp_action_catalog` lists every tool with whether it is read-only, destructive, takes `dry_run`, and is blocked while paused.

---
name: agent-workspace-windows
description: Use when a task needs a Windows app driven in the background without touching the user's screen, mouse or keyboard - a hidden Windows desktop the agent owns (agent-workspace-windows MCP tools), for app work such as Revit LT, dialogs, forms, exports, or app QA. Covers starting a workspace, launching apps (software_render for WPF), working in batches, keyboard versus UI Automation, and keeping a recipe book of jobs that worked. Not for the user's own desktop windows.
---

# agent-workspace-windows

A hidden desktop of your own on the user's PC. Apps you launch there never appear on their screen and your input never moves their mouse. It is not a sandbox: apps act as the user.

## Start of a task

1. `workspace_doctor` once per session; `recipe_list` every task. A recipe whose `use_when` fits turns the job into one `recipe_run`.
2. `workspace_start` with `acknowledge_hidden_workspace=true` and a short purpose. Offer the viewer (`open_viewer=true`) when the user wants to watch.
3. `workspace_launch_app` with the full path of a classic program. WPF apps (Revit and its ribbon) need `software_render=true`, or their windows capture blank.

## Work in rounds, not single actions

Look once (`workspace_observe`), plan the next 3-15 steps you are sure of, run them in one `workspace_batch`, look at the one screenshot it returns. The batch stops at the first failing step and says which and why.

Pick the fastest route per control:
- **Keys** (about 70 ms): shortcuts (`{"action":"keys","keys":"VG"}`), `key` with modifiers (`ctrl+s`), Tab, Enter, Esc, Alt key tips. Works for WPF and classic apps.
- **Classic Win32 controls** (a few ms): `click` at coordinates, `type`, `ui_invoke` / `ui_set_value` on buttons and edit boxes (sent as window messages).
- **UI Automation reads** (20-60 ms): `workspace_ui_tree`, `ui_find`, `ui_read` to locate and check controls.
- **UI Automation actions on WPF** (about 2 s each, a Windows limit on hidden desktops): `ui_invoke`, `ui_set_value`. Use them when no key route exists.
- WPF ignores posted mouse clicks. Do not click WPF controls by coordinates.

Never put deleting, overwriting files, or anything the user must approve into a batch.

## Keep the recipe book (your own tool, write it while you work)

- After any job of two or more rounds that worked and that the user may ask for again, call `recipe_save` with `from_events_since` (from the batch result), a `use_when` in the user's words, `before`, `check`, and `{{params}}` for values that change. Prefer keys and names over coordinates; record `window_size` when you use coordinates.
- Use: `recipe_run` with params, then check the screenshot against `check`.
- Repair: when a recipe fails, finish the job step by step, then `recipe_save` the same name with `replace=true`. A recipe that failed twice in a row is marked broken.
- No passwords or private content in recipes.

## Control and teardown

- If `mcp_control_state` is paused or read_only, stop acting and tell the user; resume only when they ask (`confirmed_user_request=true`).
- `workspace_stop` when the work is done or the user asks; `dry_run=true` shows what would close.

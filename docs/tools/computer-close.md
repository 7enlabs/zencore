# computer_close

Close one desktop window and verify it left the window list.

## Parameters

- `window_id` (integer, required): Window id from `computer_windows`.

## Behavior

- Sends the OS close request for the window (EWMH `_NET_CLOSE_WINDOW` on X11, `WM_CLOSE` on Windows, Accessibility `AXClose` on macOS), then re-reads the window list until the id disappears. The request asks the app to close; it never force-kills the process. If the window stays open — typically because the app is showing a save prompt — the tool reports that with the attempts and elapsed time so the prompt can be answered with `computer_screenshot`/`computer_click` before retrying.
- Unsaved changes: no supported OS exposes a reliable per-window dirty flag to another process (X11 has no standard flag), so the backend reports the state as unknown and close always needs its own separate approval on top of the tool approval. The result states the unsaved state the backend reported (`clean`, `dirty`, or `unknown`).
- On Windows, a window owned by an elevated process is refused with a UIPI explanation (a non-elevated agent cannot act on it); run the agent elevated or close the window manually.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode, plus the separate unsaved-changes approval above. Unlike the Phase 2 input tools, no allow rule ever auto-allows it, in any mode. `dontAsk` still asks. Blocked in `plan` mode. A password, destructive, or unclassified target window needs its own separate approval as well; the gate re-checks the live target at execution time and refuses when the approved window is no longer the target.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Backends: Linux X11 via EWMH (needs a window manager; openbox works — see `docs/plans/DECISION-computer-use-phase0.md`). On Wayland, window management needs the desktop portal per session and this build reports unavailability instead of injecting silently. macOS needs the Accessibility grant (System Settings > Privacy & Security > Accessibility); a denial is reported with that path, and a window whose title cannot be read is refused because its Accessibility window cannot be identified safely. Windows headed behavior is implemented but unmeasured in Phase 3.

## Phase bundle

`exec` (execution).

# computer_focus

Bring one desktop window to the foreground and verify it became the focused window.

## Parameters

- `window_id` (integer, required): Window id from `computer_windows`.

## Behavior

- Sends the OS focus request for the window (EWMH `_NET_ACTIVE_WINDOW` on X11, `SetForegroundWindow` on Windows, System Events frontmost-by-pid on macOS), then re-reads the window list until the window's focused flag is set. Returns the window in the `computer_windows` line format. If the flag never moves, the tool reports the failure with the attempts and elapsed time instead of claiming success.
- On Windows, a window owned by an elevated process is refused with a UIPI explanation (a non-elevated agent cannot act on it); run the agent elevated or focus the window manually.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode. Unlike the Phase 2 input tools, no allow rule ever auto-allows it, in any mode. `dontAsk` still asks. Blocked in `plan` mode. A password, destructive, or unclassified target window (its title could not be read, or it is not in the window list) needs a separate approval for that specific action; the gate re-checks the live target at execution time and refuses when the approved window is no longer the target.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Backends: Linux X11 via EWMH (needs a window manager; openbox works — see `docs/plans/DECISION-computer-use-phase0.md`). On Wayland, window management needs the desktop portal per session and this build reports unavailability instead of injecting silently. macOS needs the Accessibility grant (System Settings > Privacy & Security > Accessibility); a denial is reported with that path. Windows headed behavior is implemented but unmeasured in Phase 3.

## Phase bundle

`exec` (execution).

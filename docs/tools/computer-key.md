# computer_key

Press a key or key chord in the focused window.

## Parameters

- `key` (string, required): Key or chord, e.g. `enter`, `ctrl+c`, `alt+tab`, `ctrl+shift+t`, `f5`. Named keys: enter, tab, esc, space, backspace, delete, insert, home, end, pageup, pagedown, up, down, left, right, f1-f32, capslock, numlock, scrolllock, pause, printscreen, menu. Modifiers: ctrl, alt, shift, meta (super/cmd/win).

## Behavior

- Presses the modifiers, presses the key, then releases the modifiers in reverse order. A chord must end with a non-modifier key.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode. `bypassPermissions` never auto-allows it and `acceptEdits` does not waive the ask; `dontAsk` denies plain calls, while password and destructive targets still ask for their own approval (next bullet). Blocked in `plan` mode. An explicit user allow rule (for example `allow ComputerType`) can allow plain calls in `default` mode; it never overrides the password/destructive approval or the `bypassPermissions` ask.
- The tool binds the call to a session screenshot (taking a fresh one when the session has none) and reports it, so the target window is named in every result.
- Password, destructive, and unclassified windows (no focused window, or a window whose title cannot be read) need a separate approval for that specific action (plan section 6); the gate re-checks the focused window at execution time, and input is refused when focus vanishes after approval.
- Destructive chords (alt+f4, ctrl+q, ctrl+w, super+l, and cmd+q/cmd+w on macOS) always need the destructive-action approval, in any window.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- On macOS the enigo backend has no Insert, PrintScreen or F21-F32 keys; those return an error instead of pressing a wrong key.
- Input goes through enigo (X11 on Linux). On a headless host the tool returns an error instead of acting. See `docs/plans/DECISION-computer-use-phase0.md` for the per-OS matrix (Wayland needs a portal backend; macOS needs the Accessibility grant; Windows cannot inject into elevated windows).

## Phase bundle

`exec` (execution).

# computer_key

Press a key or key chord in the focused window.

## Parameters

- `keys` (string, required): Key or chord, e.g. `enter`, `ctrl+c`, `alt+tab`, `ctrl+shift+t`, `f5`. Named keys: enter, tab, esc, space, backspace, delete, insert, home, end, pageup, pagedown, up, down, left, right, f1-f32, capslock, numlock, scrolllock, pause, printscreen, menu. Modifiers: ctrl, alt, shift, meta (super/cmd/win).

## Behavior

- Presses the modifiers, clicks the key, then releases the modifiers in reverse order. A chord must end with a non-modifier key.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode, including `bypassPermissions`. Blocked in `plan` mode.
- The tool binds the call to a session screenshot (taking a fresh one when the session has none) and reports it, so the target window is named in every result.
- Password and destructive windows need a separate approval for that specific action (plan section 6); the gate re-checks the focused window at execution time.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Input goes through enigo (X11 on Linux). On a headless host the tool returns an error instead of acting. See `docs/plans/DECISION-computer-use-phase0.md` for the per-OS matrix (Wayland needs a portal backend; macOS needs the Accessibility grant; Windows cannot inject into elevated windows).

## Phase bundle

`exec` (execution).

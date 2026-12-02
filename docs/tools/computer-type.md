# computer_type

Type text verbatim into the focused window.

## Parameters

- `text` (string, required): Text to type. Must not be empty or contain NUL characters.
- `window_id` (integer, optional): Target window id from `computer_windows`. Typing fails unless that window is focused; it never focuses the window for you.

## Behavior

- Types the text into whichever window is focused; the result reports only the character count, never the text itself.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode. `bypassPermissions` never auto-allows it and `acceptEdits` does not waive the ask; `dontAsk` denies plain calls, while password and destructive targets still ask for their own approval (next bullet). Blocked in `plan` mode. An explicit user allow rule (for example `allow ComputerType`) can allow plain calls in `default` mode; it never overrides the password/destructive approval or the `bypassPermissions` ask.
- The tool binds the call to a session screenshot (taking a fresh one when the session has none) and reports it, so the target window is named in every result.
- Password, destructive, and unclassified windows (no focused window, or a window whose title cannot be read) need a separate approval for that specific action (plan section 6); the gate re-checks the focused window at execution time, and input is refused when focus vanishes after approval.
- One call types at most 10,000 characters; split longer text into several calls.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Input goes through enigo (X11 on Linux). On a headless host the tool returns an error instead of acting. See `docs/plans/DECISION-computer-use-phase0.md` for the per-OS matrix (Wayland needs a portal backend; macOS needs the Accessibility grant; Windows cannot inject into elevated windows).

## Phase bundle

`exec` (execution).

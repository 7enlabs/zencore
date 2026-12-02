# computer_scroll

Scroll the mouse wheel at absolute screen coordinates.

## Parameters

- `x` (integer, required): Absolute X coordinate in desktop pixels.
- `y` (integer, required): Absolute Y coordinate in desktop pixels.
- `delta_x` (integer, optional): Horizontal wheel clicks, -100 to 100; positive scrolls right. Default 0.
- `delta_y` (integer, optional): Vertical wheel clicks, -100 to 100; positive scrolls down. Default 0.

## Behavior

- Moves the pointer to (x, y), then scrolls by the given wheel clicks. At least one delta must be non-zero.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode. `bypassPermissions` never auto-allows it and `acceptEdits` does not waive the ask; `dontAsk` denies plain calls, while password and destructive targets still ask for their own approval (next bullet). Blocked in `plan` mode. An explicit user allow rule (for example `allow ComputerType`) can allow plain calls in `default` mode; it never overrides the password/destructive approval or the `bypassPermissions` ask.
- Coordinates are absolute desktop pixels and must fall inside a monitor; the tool takes a fresh screenshot first when the session has none, and reports the screenshot the coordinates refer to, including the captured size behind the downscaled image (long edge capped at 1280 px), so image coordinates scale by captured/saved on each axis.
- Password, destructive, and unclassified windows (no focused window, or a window whose title cannot be read) need a separate approval for that specific action (plan section 6); the gate re-checks the focused window at execution time, and input is refused when focus vanishes after approval.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Input goes through enigo (X11 on Linux). On a headless host the tool returns an error instead of acting. See `docs/plans/DECISION-computer-use-phase0.md` for the per-OS matrix (Wayland needs a portal backend; macOS needs the Accessibility grant; Windows cannot inject into elevated windows).

## Phase bundle

`exec` (execution).

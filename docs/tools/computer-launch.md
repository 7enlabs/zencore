# computer_launch

Launch a desktop app by name or path, or open an http(s) URL in the default browser, and return the new window's id.

## Parameters

- `app` (string, optional): App name (resolved by the OS) or executable path. Pass exactly one of `app` and `url`.
- `url` (string, optional): http(s) URL to open in the default browser.
- `args` (array of strings, optional): Structured argv for app launches. Never a shell string; cannot combine with `url`.

## Behavior

- Snapshots the open windows, launches through the OS (structured argv on Linux/Windows, `open -a` on macOS), then polls the window list until the launched window appears: the window owned by the spawned pid (`_NET_WM_PID` on X11, `EnumWindows` on Windows) wins, otherwise the first new window id. Returns the window in the `computer_windows` line format, including its `id`.
- A URL goes through the same target check as `browser_navigate` first (`check_fetch_target`): non-public targets are refused unless the session allows private networking, so the desktop cannot bypass the browser network rules (plan risk 6). Only `http://` and `https://` URLs are opened.
- Mutating tool (same group as `Write`/`Bash`): asks for approval in every permission mode. Unlike the Phase 2 input tools, no allow rule ever auto-allows it, in any mode — launching an arbitrary app is strictly more powerful than a click. `dontAsk` still asks (it never auto-allows or silently denies a launch). Blocked in `plan` mode. An app name that hints at a destructive action needs a separate approval for that specific launch.
- If the app exits without opening a window, or no new window appears within the poll budget, the tool reports the failure with the attempts and elapsed time instead of inventing a window id.
- Sandbox note (Q6, measured in Phase 1): the Linux Landlock/seccomp sandbox does not block X11, so a sandboxed `Bash` command can drive the desktop around this permission gate. These tools are gated; the sandbox is not a desktop boundary.
- Backends: Linux X11 via EWMH (needs a window manager; openbox works, bare Xvfb and xfwm4 on the dev box do not — see `docs/plans/DECISION-computer-use-phase0.md`). On Wayland, window management needs the desktop portal per session and this build reports unavailability instead of injecting silently. macOS needs the Accessibility grant for focus/close (launch itself uses `open`). Windows headed behavior is implemented but unmeasured in Phase 3.

## Phase bundle

`exec` (execution).

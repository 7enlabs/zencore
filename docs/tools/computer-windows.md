# computer_windows

List the open desktop windows with id, title, app, geometry and which one is focused.

## Parameters

None.

## Behavior

- Returns one line per window: `id`, title, app, size and position, and whether it is focused.
- A window whose title cannot be read still appears in the list (empty title); a window with no readable id is skipped.
- Needs a window manager that publishes `_NET_CLIENT_LIST_STACKING` (openbox works; bare Xvfb and xfwm4 on the dev box do not — see `docs/plans/DECISION-computer-use-phase0.md`).
- Read-only tool: runs without approval in `default` mode. Blocked in `plan` mode.

## Phase bundle

`read` (exploration).

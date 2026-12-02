# Computer-use Phase 3 demo

Live proof for `computer_launch`, `computer_focus` and `computer_close` (plan Phase 3 demo: launch calculator, compute 2+3, screenshot the result).

- Machine/OS: InstaBox `zencode`, Debian 13 (trixie) x86_64, headless box with Xvfb `:99` (1280x800) + openbox.
- Backends: xcap 0.9.11 (windows/screenshot), enigo 0.6.1 (input), x11rb EWMH (launch pid matching, `_NET_ACTIVE_WINDOW` focus, `_NET_CLOSE_WINDOW` close).
- App: `xcalc` (x11-apps), launched through `computer_launch`.
- Sequence (all through the `Tool` trait, test `live_phase3_launch_focus_type_close` in `crates/zen-tools/src/computer.rs`): launch xcalc and receive its window id, focus it and verify the focused flag in `computer_windows`, type `2+3` with `computer_type`, press Enter with `computer_key`, screenshot with `computer_screenshot` (the frame in this directory: xcalc focused, display shows 5), close with `computer_close`, and confirm the window id left the `computer_windows` list.
- Gate marks were classified before focus/type/key/close the way the permission gate does; the close mark carried `unsaved: true` because X11 reports the unsaved state as unknown, so the separate unsaved-changes approval applied.
- One xcap quirk showed up again: xcalc reports an empty title through xcap (its `WM_NAME` is not `COMPOUND_TEXT`), so the focus mark was `unclassified: true`; app, geometry and the focused flag were correct.

Reproduce on a headed Linux machine with xcalc installed:

```sh
Xvfb :99 -screen 0 1280x800x24 &
DISPLAY=:99 openbox &
DISPLAY=:99 cargo test -p zen-tools live_phase3_launch_focus_type_close -- --ignored --nocapture
```

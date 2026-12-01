# computer_screenshot

Capture a screenshot of the desktop as a PNG image.

## Parameters

- `monitor` (integer, optional): 0-based monitor index for a full-screen capture. Omit for the primary monitor.
- `window_id` (integer, optional): Capture one window by the id `computer_windows` reports. Cannot combine with `region` or `monitor`.
- `region` (object, optional): Absolute-screen rectangle `{x, y, width, height}` to capture. Cannot combine with `window_id` or `monitor`.

## Behavior

- Returns the screenshot as a PNG image saved under the session work dir, with the file path, size and dimensions.
- The long edge of the image is capped at 1280 px by default (downscaled with Lanczos3); use `region` to look at a small area at full detail.
- Read-only tool: runs without approval in `default` mode. Blocked in `plan` mode.

## Phase bundle

`read` (exploration).

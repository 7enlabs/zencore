# browser-cdp-spike

Spike for `docs/browser-agent-spec.md` (Stage 1, spec + spike, no feature implementation).

Proves that Rust can drive headless Chromium over raw CDP (WebSocket,
`tokio-tungstenite` 0.26.2): navigate to a public page with JS, read text after
JS runs, capture a real PNG screenshot. No credentials, no login.

## Run

```sh
cargo run --release [-- <url>] [--out <png path>]
```

Defaults: url `https://quotes.toscrape.com/js/`, image `./screenshot.png`.

## Verified environment (box `zencode`, 27/11/2026)

- System Chromium `155.0.8059.79` (Debian package `155.0.8059.79-1~deb13u1`,
  `sudo apt install chromium`), CDP protocol 1.3, V8 15.5.35.23.
- The screenshot SHA is tied to exactly this Chromium version: a re-run on
  27/11/2026 on the box (still `155.0.8059.79`) reproduced exactly 75878 bytes,
  SHA256 `e03d9338...`; Z Tester ran on Chromium `154.0.8037.57` and got 77077
  bytes, SHA256 `5988988d...` — a different version gives a different image; the
  committed image is not wrong. See `RUN_LOG.md`.
- cargo 1.99.0, rustc 1.99.0.
- Standalone crate (its own `[workspace]`), not part of the ZenCore workspace.

## Run results

See `RUN_LOG.md` (the real run log on the box, including the screenshot path + size).

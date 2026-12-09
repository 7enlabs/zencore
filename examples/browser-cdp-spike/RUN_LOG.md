# RUN_LOG — browser-cdp-spike

Real run on box `zencode`, 27/11/2026 ~20:40 Asia/Saigon (13:40 UTC).

## Command

```sh
cd examples/browser-cdp-spike
cargo build --release
./target/release/browser-cdp-spike
```

## Build result

- `Finished release profile [optimized] target(s) in 29.73s`, exit 0.
- Rebuild after the code fix: 2.91s.

## Run result (exit 0)

```text
chromium: /usr/bin/chromium (Chromium 155.0.8059.79 built on Debian GNU/Linux 13 (trixie))
launched headless Chromium, remote-debugging-port=40139
CDP: browser=Chrome/155.0.8059.79 protocol=1.3 v8=15.5.35.23
navigated to https://quotes.toscrape.com/js/
page load event fired
diagnostics: readyState="complete" jQuery="function" innerText_len=1499
JS-rendered quotes found: 10
--- innerText (first 500 chars) ---
Quotes to Scrape

Login

"The world as we have created it is a process of our thinking. It cannot be changed without changing our thinking."
by Albert Einstein
Tags: change deep-thoughts thinking world
"It is our choices, Harry, that show what we truly are, far more than our abilities."
by J.K. Rowling
Tags: abilities choices
"There are only two ways to live your life. One is as though nothing is a miracle. The other is as though everything is a miracle."
by Albert Einstein
Tags: inspirational l
--- end innerText, total 1499 chars ---
screenshot: screenshot.png (75878 bytes)
OK: navigate + JS text + screenshot all worked
```

## Real screenshot

- Path (in repo): `examples/browser-cdp-spike/screenshot.png`
- Size: **75878 bytes**, PNG 1280x713, 8-bit/color RGB
- SHA256: `e03d93385e708c609110fb4f9c6380f656b0478a81e7e842467b44feb1f6b33d`
- Content verification (PNG decoded with the Python stdlib, no external library):
  10098 sampled pixels, 184 distinct colors, 760 non-white pixels — a real render,
  not a blank page.
- Cross-check: the page's raw HTML (5808 bytes, `curl`) contains no rendered `.quote`
  element — the only `class='quote'` string sits in JS `document.write`
  (line 167). Counting 10 `.quote` after load = JS really ran.

## Bugs hit while building the spike (fixed, recorded so they are not repeated)

1. First run: `JS-rendered quotes found: 0`. The cause was a bug in `eval()`:
   it read `result.result.result.value`, one level too deep (`call()` already returns `msg["result"]`).
   Fixing it to `result.result.value` counted 10 quotes.
2. `grep -c "class=.quote."` on the raw HTML returns 1 — that is the JS string, not a rendered
   element (cross-checked above).

## Re-run after review (27/11/2026 ~21:26 Asia/Saigon, 14:26 UTC)

Fixes per the Z Tester review (Telegram message 25382) / Leader fix assignment (message 25385):
`cargo fmt` for `src/main.rs`, re-run the spike, state Chromium explicitly.

## Command

```sh
cd examples/browser-cdp-spike
cargo fmt && cargo fmt --check
cargo build --release
./target/release/browser-cdp-spike
./target/release/browser-cdp-spike   # second run, reproducibility check
```

## Re-run result (exit 0, both runs identical)

```text
chromium: /usr/bin/chromium (Chromium 155.0.8059.79 built on Debian GNU/Linux 13 (trixie))
launched headless Chromium, remote-debugging-port=45099
CDP: browser=Chrome/155.0.8059.79 protocol=1.3 v8=15.5.35.23
navigated to https://quotes.toscrape.com/js/
page load event fired
diagnostics: readyState="complete" jQuery="function" innerText_len=1499
JS-rendered quotes found: 10
screenshot: screenshot.png (75878 bytes)
OK: navigate + JS text + screenshot all worked
```

- Chromium at re-run: `155.0.8059.79` (package `155.0.8059.79-1~deb13u1`, not upgraded;
  `chromium --version` + the `CDP: browser=Chrome/155.0.8059.79` line agree).
- Reproduced screenshot: **75878 bytes**, SHA256
  `e03d93385e708c609110fb4f9c6380f656b0478a81e7e842467b44feb1f6b33d` — matches the
  committed image, identical across 2 runs. No new image to commit: the committed image is already correct
  for this Chromium.
- Z Tester re-ran and got 77077 bytes, SHA256
  `5988988d1a6b2cbf34c4b881f785eef4b7ea77273ff24379e5ff5b4b2ca3708e`, with Chromium
  `154.0.8037.57` (another machine): screenshots depend on the Chromium version, a SHA is meaningful
  only together with the exact version. On a Chromium upgrade, re-run the spike and update to the new SHA.

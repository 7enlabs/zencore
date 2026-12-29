# ZenCore performance baseline

- Source: `099c58308601e3757579de0eea758b75fb2e2bff`
- Runner: z-platform, Linux x86_64, 4 available CPUs; Rust/Cargo 1.101.0.
- Build: `cargo build --release -p zen-cli` completed in 2m49s (first release build observed here, not a controlled clean-build benchmark). Binary file: 29,003,264 bytes.

## Measurements

The stock `scripts/bench_cold_start.py` aborted at `doctor`. The rows below were collected by importing its individual measurement functions against the same release binary, not by a successful full suite.

| Path | n | Median | Range |
| --- | ---: | ---: | ---: |
| `--version`, fresh binary copy | 3 | 9.69 ms | 8.01 to 10.53 ms |
| `--version`, warm | 10 | 7.26 ms | 5.65 to 8.80 ms |
| Warm `--version`, reported peak RSS | 10 | 21.90 MiB | 21.90 to 21.90 MiB |
| Headless first stdout byte, local mock | 10 | 15.29 ms | 12.28 to 57.12 ms |

The fresh-copy run does not prove cold OS page cache. The startup timing helper polls at 5 ms intervals. Treat the RSS as a harness reading pending independent validation, not an interactive memory estimate. The headless run sent 10 mock requests, but CV was 66%, above the harness limit of 30%; do not use for a regression gate without reruns.

## Reproduce the partial run

From the repository root after building:

```sh
python3 - <<'PY'
import runpy
from pathlib import Path

bench = runpy.run_path('scripts/bench_cold_start.py')
zen = str(Path('target/release/zen').resolve())
stats = bench['stats']
print('bytes', Path(zen).stat().st_size)
print('fresh-copy', stats(bench['measure_cold_startup'](zen, 3)))
warm, rss = bench['measure_warm'](zen, ['--version'], 10)
print('warm', stats(warm))
print('peak RSS', stats(rss) if rss else None)
token, requests = bench['measure_first_token'](zen, 10)
print('first stdout byte', stats(token), 'requests', requests)
PY
```

## Gate gaps

- `doctor` exits 2 with no provider API key in isolated HOME; the benchmark and its self-test expect 0. Reproduce with the stock harness before changing it.
- The isolated REPL probe exited before printing the prompt; stderr is suppressed by the harness. Cause not verified.
- No runtime code or security setting was changed. Fix and verify the benchmark fixtures before using the full suite to rank optimizations. Keep the current thresholds and make the work offline with controlled fixtures. Stop if the full suite still fails or is unstable; do not compare across different runners or build profiles.

# Known issues

Each entry has the same six fields so it can be scanned quickly:
**Where** it shows up, **What you see**, **What is not affected**, **Tip** (the fast workaround),
**Why** it happens, and **What to do**. Run `zen doctor` (or `zen doctor --json`) first: it prints the
resolved configuration, folder-trust state and environment, and most entries below are explained by it.

Remove an entry when it is fixed, and say so in the PR.

## KI-1: install.sh builds from source (the Windows installer is prebuilt)

- **Where:** `install.sh`, `install.ps1`, `zen update`.
- **What you see:** `error: cargo not found.` or a build that takes several minutes.
- **What is not affected:** a binary you already built keeps working; no sudo or administrator rights are used.
- **Tip:** install Rust with rustup, then rerun the install command from the README.
- **Why:** release v0.1.0 exists and the Windows installer downloads the prebuilt binary and verifies it by SHA-256, but `install.sh` (Linux/macOS) still clones the repo and builds from source, so it needs a Rust toolchain. There is no `SHA256SUMS.txt` file or signed binary yet.
- **What to do:** on Windows, use `install.ps1` (prebuilt, no toolchain needed). On Linux/macOS, install a Rust toolchain and rerun, until `install.sh` gains a prebuilt path. The release checklist in CONTRIBUTING.md requires checksums and a stated signing status.

## KI-3: A script that checks for exit code 2 on usage errors stops matching

- **Where:** any wrapper script around `zen` that reads the exit code.
- **What you see:** a bad flag or unknown command now exits 4, not 2; exit 2 now means an authentication failure.
- **What is not affected:** exit 0 (ok) and exit 1 (general error).
- **Tip:** `docs/exit-codes.md` has the full table and the list of what each code covers today.
- **Why:** the team exit-code table was fixed (0 ok, 1 general, 2 auth, 3 not found, 4 validation, 5 forbidden, 6 rate limit, 7 conflict). Usage errors moved from clap's default 2 to 4 on 2026-11-05.
- **What to do:** update the script to the table. Usage errors now print the mapping on stderr next to the error ("exit code 4 = validation (usage error); 2 = auth"), and `--help` lists it too. Some paths still fall back to 1; those are listed in `docs/exit-codes.md`.

## KI-4: Windows test `session::tests::latest_session_picks_newest` failed once on `main`

- **Where:** the Windows test job (`windows-check`, step `cargo test --workspace`), CI run 41992695809 after the merge of PR #44.
- **What you see:** `latest_session_for_cwd` returned `None` in that test (panic at `crates/zen-cli/src/session.rs:779`); 524 passed, 1 failed.
- **What is not affected:** the same test passed on the PR #44 branch and on the three earlier Windows runs of `main` (after #40, #42 and #43). The Linux workflow was still running when this was recorded, so its result is not known here.
- **Tip:** rerun the Windows job once; a repeat failure means it is real.
- **Why:** not proven. The test creates two sessions 30 ms apart; a timing or file-time effect on Windows is a guess, not a finding.
- **What to do:** if it fails again, reproduce on a Windows runner and fix the test or the code. Delete this entry once resolved.

## KI-5: Browser tools may retry Chromium with --no-sandbox on sandbox-less hosts

- **Where:** the browser tools (browser_navigate and friends) on Linux hosts where the Chromium sandbox cannot start, for example running as root in a container without user namespaces.
- **What you see:** one stderr line from the agent: the Chromium sandbox cannot start here, retrying with --no-sandbox. The browser tools then work normally.
- **What is not affected:** hosts with a working sandbox (including the team box zencode, verified 09/12/2026) never get the flag; the first launch always keeps the sandbox on.
- **Tip:** run the agent as a non-root user, or enable unprivileged user namespaces, and the retry disappears.
- **Why:** spec section 3.3 point (a) bans --no-sandbox by default and allows it only when the environment provably requires it. The proof is the Chromium stderr log inside the session profile dir (chromium-stderr.log): the retry fires only on sandbox startup lines such as "No usable sandbox" or "Running as root without --no-sandbox". Any other startup failure reports the original error with the sandbox still on. With --no-sandbox the renderer loses its OS-level isolation, so do not run browser sessions on a host holding sensitive data in that state.
- **What to do:** nothing on sandbox-capable hosts. On sandbox-less hosts, treat browser sessions as lower-trust: keep the private-network block on and do not open browser sessions next to untrusted processes (spec section 6 point 8).

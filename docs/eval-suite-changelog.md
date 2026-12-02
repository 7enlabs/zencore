# Eval suite changelog

The built-in eval task set (`crates/zen-cli/src/eval.rs`,
`EVAL_TASKS`) is a measuring instrument. Its identity is
frozen by `EVAL_SET_VERSION` and `EVAL_SET_HASH` in
`eval.rs`; the frozen live baseline lives in
`crates/zen-cli/eval-baseline.json`.

## Versioning convention (Leader decision, 2026-12-02)

- One monotonic integer axis. The version never decreases
  and never reuses a number.
- Any change to task content (add, remove or edit a task,
  its setup, its check tree, or its mock solution) bumps
  the version by one and updates `EVAL_SET_HASH` and
  `eval-baseline.json` in the same commit. The freeze-gate
  test `eval_set_hash_matches_locked_version` fails CI
  when the hash moves without the bump. There is no
  override label.
- The PR body carries a line `EVAL SUITE vN -> vN+1`
  with the reason and the expected effect on scores.
- Mock must stay at 100% on every set. The live gate
  passes at 80% or better with a drop of at most 10
  percentage points against the frozen baseline; one
  rerun is allowed only for an infrastructure error
  (runner loss, provider 5xx or sustained 429 that leaves
  the run incomplete), never for a failed check.
- When a change alters difficulty, re-freeze the live
  baseline in the same PR or the next one, before the
  next acceptance gate.

## v1 - 2026-12-02

- Initial freeze of the 10-task set (create-file,
  create-nested, fix-typo, fix-bug, append-log,
  rename-key, sum-script, delete-file, multi-edit,
  readme-section). SHA-256
  `eb46d7c73ac55be4789201bcdbe8d29849ccc412639012a19c8d6498fdf54bb5`
  over the canonical serialization (task count, then per
  task id, description, prompt, setup pairs, check tree,
  mock solution; every field length-prefixed).
- Mock baseline: 10/10, gated on CI by
  `zen eval --mock --min-pass-rate 1.0`.
- Live baseline: pending. The build box has no
  OpenRouter credential, so live eval returns HTTP 401
  on every task. The live gate fails closed until a real
  free-model run freezes the numbers.

## v2 - 2026-12-02

EVAL SUITE v1 -> v2: Nhom A A2 held-out acceptance set.

- Added HELD_OUT_TASKS, 10 newly authored tasks
  (held-config-port, held-csv-table, held-fix-loop,
  held-move-file, held-count-words, held-json-add-key,
  held-fix-brand, held-nested-config, held-dedupe-lines,
  held-greet-script), disjoint from the dev set in id and
  prompt. Held-out tasks gate changes only; they are
  never used to tune the prompt or the harness. Run them
  with `zen eval --held-out`.
- The locked hash now covers both sets, each serialized
  under its own name tag so the sets cannot swap places
  silently. SHA-256
  `5debdf435df88f0fa4cef44716e62723a132d1bc15fece9e5eb7df7cd44bc529`
  over the canonical serialization (per set: set name,
  task count, then per task id, description, prompt,
  setup pairs, check tree, mock solution; every field
  length-prefixed).
- Mock baseline: 10/10 dev and 10/10 held-out, gated on
  CI by `zen eval --mock --held-out --min-pass-rate 1.0`.
- Live baselines: pending for both sets, same blocker as
  v1 (no OpenRouter credential on the build box). Both
  live gates fail closed until a real free-model run
  freezes the numbers.
- Expected effect on scores: dev scores unchanged;
  held-out scores are new evidence, not comparable to
  any v1 number.
- LoopForge Chang 0 landed in the same change: run
  ledger at crates/zen-cli/eval-ledger.jsonl (`--ledger`),
  structured gate verdict and route in the report, and
  the `--loop` driver with `--max-rounds`.

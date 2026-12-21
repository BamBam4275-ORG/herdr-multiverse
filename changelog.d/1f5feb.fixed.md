- Plugin scripts: while the test guard `MV_TEST_FORBID_REAL_HERDR` is set,
  `scripts/open-dashboard.sh` refuses (exit 3) to fall back to a bare `herdr`
  on PATH, and the rehearsal scripts refuse a caller-supplied fake Herdr that
  does not resolve inside the checkout. A real install still finds Herdr
  through `HERDR_BIN_PATH` or PATH as before.
- `scripts/rehearsal/live_smoke.sh` now requires `MV_LIVE_SMOKE=1` plus
  `--confirm-real-herdr`, refuses under the test guard, and gives the seat a
  throwaway Claude config dir unless `--real-claude-config` is passed.
- Cutover and parity rehearsals keep a configured project path containing
  spaces as one project instead of splitting it; the parity scripts no longer
  rely on BSD-only `sed -i ''`, and no longer hide a failed report helper or
  setup step behind a pipeline.
- `scripts/reconcile-event.sh` serializes its per-task debounce stamp with an
  atomic lock, so concurrent events for one task reconcile once.

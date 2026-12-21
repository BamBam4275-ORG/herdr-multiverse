- CI: a CI, Release, or conformance run whose only failures are jobs GitHub
  cancelled after about 15 minutes without assigning a runner (seen on
  `macos-latest`) now reruns its failed jobs automatically, up to two times,
  through the new dispatch-only `rerun-runnerless.yml` workflow. Runs with a
  real failure, a short manual or concurrency cancel, or a newer run on the
  same branch are never rerun. Fork and Dependabot pull requests are skipped
  (their token is read-only), and the rerun workflow runs only when
  dispatched on `main`, at that commit. See
  `docs/release/publishing-checklist.md`.

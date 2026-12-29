- CI: removed the `private-names` job. CI has no deny list, so the job always
  passed. The check still runs in the pre-push hook and `scripts/ci/gate.sh`.

# Docker — temporary container discipline

This playbook is for roles that may start short-lived Docker workloads. Use it
for temporary test/build containers, never for production or another project's
containers.

---

## Skill: docker

The runner exports the full task id as `MULTIVERSE_TASK_ID`. Use the project's
configured name in lowercase for names and owner labels. Replace `multiverse`
with your project's name when working in another configured project. The
six-character task suffix is `task6`.

### One temporary container

```sh
TASK_ID="${MULTIVERSE_TASK_ID:?run this from a dispatched lane}"
TASK6="$(printf '%s' "$TASK_ID" | tail -c 6)"
docker run --rm \
  --name "multiverse-test-temp-${TASK6}" \
  --label multiverse.owner=multiverse \
  --label "multiverse.task=${MULTIVERSE_TASK_ID}" \
  --label multiverse.purpose=test \
  --label multiverse.temp=1 \
  --label multiverse.lifetime=1h \
  IMAGE:TAG COMMAND
```

The lane name is `<project>-<purpose>-temp-<task6>`. Fleet names follow
`<project>-<purpose>-<prod|test|temp>[-id]`, all lowercase; `id` is task6 when
present. Use short lowercase words for purpose. The owner label contains only
the project; the optional task label contains the full task id. Test/temp
containers need `multiverse.temp=1`, `--rm`, and an explicit
`multiverse.lifetime=<int><m|h|d>` for the longest expected run, such as `30m`,
`2h`, or `1d`. Prod uses `multiverse.temp=0` and needs no lifetime. Rename prod
containers only at their next planned deploy. Existing `mvt-*` containers count
as temp until renamed.

### A temporary Compose project

```sh
TASK_ID="${MULTIVERSE_TASK_ID:?run this from a dispatched lane}"
TASK6="$(printf '%s' "$TASK_ID" | tail -c 6)"
export MULTIVERSE_TASK_ID
docker compose -p "multiverse-test-temp-${TASK6}" run --rm \
  --name "multiverse-test-temp-${TASK6}" \
  SERVICE COMMAND
```

The Compose project name is `<project>-<purpose>-temp-<task6>`. Set the same
labels in the service definition, including on containers created by Compose:

```yaml
services:
  test:
    image: IMAGE:TAG
    labels:
      multiverse.owner: multiverse
      multiverse.task: "${MULTIVERSE_TASK_ID}"
      multiverse.purpose: test
      multiverse.temp: "1"
      multiverse.lifetime: 1h
```

### Local cleanup before finishing

Do not connect to the shared build host unless this brief names the exact command
to run there. Beyond what that exact command does itself, never delete or
overwrite anything there, including your own leftovers. List leftover paths in
result.md; the Nexus removes them.

The cleanup recipe below applies only to Docker work local to your lane.
Whoever starts a local test/temp container removes it, also after a failure. `--rm`
is required, but cleanup is still part of completion. Before writing `done`,
remove only this task's containers using BOTH the owner and task labels. Owner
alone now matches every lane of the project. List them first (`docker ps -a`
with the same two filters), then remove them in a command of its own:

```sh
TASK_ID="${MULTIVERSE_TASK_ID:?run this from a dispatched lane}"
IDS="$(docker ps -aq --filter "label=multiverse.owner=multiverse" --filter "label=multiverse.task=${TASK_ID}")"
if [ -n "$IDS" ]; then docker rm -f $IDS; fi
```

Never kill by image, by name grep, or by a broad prune. Never touch production
or another project's containers.

### Nexus one-off

A Nexus one-off has no lane task id. Use `<project>-<purpose>-temp`, omit the
task label, and set an explicit lifetime:

```sh
docker run --rm \
  --name multiverse-test-temp \
  --label multiverse.owner=multiverse \
  --label multiverse.purpose=test \
  --label multiverse.temp=1 \
  --label multiverse.lifetime=1h \
  IMAGE:TAG COMMAND
```

The Nexus removes its one-off after success or failure. Keep its container id
for cleanup; never use an owner-only cleanup filter.

# Headless Poulygon Realm client (Linux/Kubernetes)

Runs the existing `poulygon-realms` + `bedrock-core` client with no display,
GPU, input devices or audio, beside the Section 9 brain. Windows and the current Windows host
behaviour is unchanged: every change is behind `POULYGON_HEADLESS=1`.

## What changed

- `crates/poulygon-launcher/src/play/world.rs`: headless flag skips
  `Display`/GPU scene presentation and audio, drains mesh changes, and starts
  autonomy when loading completes instead of when a display presents. All
  session, physics, movement and decision code is the existing code path.
- `crates/poulygon-launcher/src/play/input.rs`: device-less `Input` that
  autonomy writes into exactly as it does for console input.
- `crates/poulygon-launcher/src/app.rs`: help text for the flag.
- Nothing in `gear/`, `manders.rs` or the capture schema was touched.

## Image (Depot only, project 04pq4c9316)

```sh
depot build --project 04pq4c9316 --platform linux/amd64 \
  --file packaging/headless/Dockerfile --build-context engine=<poulygon checkout> \
  --target headless-image --build-arg SOURCE_REVISION=<commit> \
  --build-arg BUILD_TAG=<tag> --save --save-tag <tag> .
```

Built 2026-12-22T02:42:26Z from source `93838e1ab10681baab2eef0c0ff6e070b55a95ba`
(plus the uncommitted headless changes above; review before merging):

- Image: `registry.depot.dev/04pq4c9316:headless-93838e1a`
- Digest: `sha256:1b306a1ef21ec12bb838b277bf6407830175a9990dcf9f051c4cd85a37549ddf`
- Depot build: `4czbt3231b`

## Cluster contract

- **Storage:** dedicated 16 GiB Longhorn PVC `poulygon-realm-state`
  (Bound 2026-12-22, `longhorn-rwo`). `storage.rs` is unchanged; the volume
  satisfies its 10 GiB free-space reserve with room for the 3 GiB spool cap.
- **Single active client:** the supervisor must hold the Kubernetes Lease
  `poulygon-realm-client` in `orca-workloads` before `bedrock-core` starts,
  renews it every 5 s and holds it across every reconnect attempt. A failed
  renewal is logged and retried each second. The client is stopped after 22 s
  without a confirmed renewal, before the 30 s lease can expire, and at once
  if another holder has the lease. Deployment strategy is
  `Recreate`. The Role/RoleBinding in `k8s/poulygon-realm-client.yaml` needs
  an admin to apply (the deployer service account cannot create Roles); until
  then the client fails closed — verified by smoke test below.
- **Credentials:** Secret `poulygon-realm-auth` (not yet created) is streamed
  from the current Windows host by the coordinator at cutover only. The supervisor copies
  `auth.json`/`device.json` from the read-only Secret mount into the PVC state
  dir (0700/0600, regular files) on first start only; the PVC copy, which
  carries rotated refresh tokens, is authoritative afterwards and is never
  overwritten from the Secret.
- **Brain:** `MANDERS_URL=wss://BRAIN_TLS_NAME:8443/`.
  The brain Service (in its own namespace, port 8443) serves a
  Let's Encrypt cert for the tail name only (verified 2026-12-22), so the
  manifest maps that name to the Service ClusterIP via `hostAliases`.
  `MANDERS_TOKEN` comes from Secret `manders-brain-token` when arranged.
- **Reconnect:** mirrors Run-Survival.ps1 — exit 0 stops, exit 75 drains via
  `upload-spool` (60 s retries, 15 s minimum cooldown), other failures retry
  with 15 s backoff doubling to 300 s, reset after a 120 s run. The 15 s
  spool-sealing shutdown budget and exit codes are the client's own.
- **Health:** `GET /healthz` on port 8080 reports supervisor phase and
  heartbeat age; wired as readiness and liveness probes.

## Validation so far (no sign-in performed)

- Depot build `4czbt3231b` compiled the real client and Go core for
  `linux/amd64` (three earlier builds fixed: lockfile patch, ALSA headers,
  bfd/LTO linker flags).
- Smoke deployment (2026-12-21 evening EST) with no Secret: the pod pulled
  the image, ran as uid 1000, and exited with
  `lease read failed (403); refusing to start a client` — fail-closed, no
  core started, no Realm session. The smoke Deployment was deleted; the PVC
  and ServiceAccount remain.
- Not yet validated: carrier `setup` download inside the cluster, real
  sign-in, connection, control or telemetry. Those wait for the Secret and
  the coordinated cutover window with the gameplay owner (every the current Windows host stop or
  start goes through them).

## Cutover and rollback (summary)

1. Coordinator streams `auth.json` + `device.json` from
   `%LOCALAPPDATA%\Poulygon\realms` on the current Windows host into Secret `poulygon-realm-auth`,
   only after the gameplay owner has stopped the current Windows host and confirmed their
   checklist. Nothing is copied before that window.
2. Apply RBAC, create the brain-token Secret if needed, apply the Deployment.
   The client acquires the Lease, seeds its PVC credential copy, prepares
   carriers once, and connects. Authoritative client after handoff: the
   cluster client; record the handoff time (UTC raw, America/New_York shown).
3. Require a new epoch with fresh observations/decisions in `/api/stats`
   plus a real action or respawn; otherwise roll back.
4. Rollback: delete/scale down the Deployment, confirm the Lease is released
   and the cluster client fully stopped, then the gameplay owner restarts
   the current Windows host. If the cluster client rotated the refresh token, the newer
   `auth.json` is moved back to the current Windows host the same streamed way first — the current Windows host must
   never start with its stale copy while the cluster client holds the newer
   one. The GCS archive, brain and the current Windows host host stay untouched throughout.

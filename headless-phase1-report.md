# Headless Linux/Kubernetes Cinnabar client — Phase 1 feasibility report

- Report time: 2026-12-21 09:26 PM EST (America/New_York) / 2026-12-22T02:26:29Z (UTC, raw record)
- Source inspected: this worktree (bluegill) at `93838e1ab10681baab2eef0c0ff6e070b55a95ba`, same tree as
  `/home/agent/projects/manders-integration` at the same commit, branch `fix/table-line-of-sight`.
  I verified the two `Cargo.toml` files are identical and both HEADs match. I did not build anything
  (Depot only, per instructions), did not sign in, and did not touch the current Windows host or any live service.
- Brain check (read-only): `cluster-live.py /api/stats` reports mode `drive`, model
  `outcome-20261221-164312` rev 6, observations = decisions = 3426, `last_error: null`,
  refused records 0, failed flushes 0, no quarantine. Live and healthy at report time.

## 1. What the running client actually is (this decides everything else)

There are two different clients in this repo, and only one of them is the Realm bot:

| Client | Binary | Stack | Role |
| --- | --- | --- | --- |
| Desktop Cinnabar | `cinnabar` ([app/src/main.rs](app/src/main.rs), crate `cinnabar`) | Bevy 0.20, winit, wgpu, JSON-UI/OreUI | Interactive game client for humans |
| Poulygon Realm bot | `poulygon-realms` ([crates/poulygon-launcher/src/main.rs](crates/poulygon-launcher/src/main.rs)) + `bedrock-core` ([core/cmd/bedrock-core/main.go](core/cmd/bedrock-core/main.go)) | Rust console launcher + Go core, **no Bevy** | The autonomous player that runs on the current Windows host today |

The bot never touches the desktop app. Its loop is
[poulygon-launcher app.rs](crates/poulygon-launcher/src/app.rs) (`setup|login|list|select|play|
observe|status|upload-spool`) → spawns the Go `bedrock-core` → connects through
[crates/client-session](crates/client-session/src/session.rs) → plays in
[play/world.rs](crates/poulygon-launcher/src/play/world.rs) with decision logic in `play/gear/`,
`play/observer/`, `play/manders.rs` (gameplay-owner files — I have not edited them and won't
without asking).

**Conclusion up front: a headless port is feasible without a rewrite.** The bot is already a
Linux-capable console program. It needs one display gate removed, not a new client.

## 2. Dependencies that tie the bot to Windows, a GPU, or a display

### 2.1 The one hard blocker: native presentation (GPU/display)

- `poulygon` (git dep, rev `476869043f`, source at `/home/agent/projects/poulygon-win7`) with
  feature `native` compiles a C backend (`src/native.c` on Linux, `src/windows.c` on Windows,
  see its `build.rs`). On Linux it opens `/dev/dri/card0`, takes DRM master, and talks to a
  Poulsback SGX535 GPU through private ioctls (`DRM_IOCTL_PB_*`, `vendor/poulsback`). On Windows
  it opens an OpenGL/GDI window. There is no software or null backend.
- [play/world.rs `Game::draw`](crates/poulygon-launcher/src/play/world.rs) lazily calls
  `poulygon::platform::Display::open()` the first time terrain exists. If that fails, the session
  errors out. A cluster node/pod has no `/dev/dri/card0` and no Poulsback GPU, so `play` cannot
  run there today.
- Worse, autonomy itself is gated on presentation: `game.playing` only becomes `true` when
  `game.display.is_some()` and the stream is presentable, and every gear/observer/Manders
  decision block is gated on `game.playing`. So even a session that connected and loaded terrain
  would never act. This gate — not the renderer itself — is the change that matters.
- `TerrainScene::prepare_gpu(display, …)` uploads terrain to the GPU each frame. The bot's
  decisions use `WorldStream`, physics collisions and `PlayerState`, not the GPU scene; the
  scene (plus `overlay`, `players.draw`, `props.draw`, `held` drawing) is presentation only.

### 2.2 Input devices (coupled to the display, easily bypassed)

- [play/input.rs](crates/poulygon-launcher/src/play/input.rs) on Linux scans
  `/dev/input/by-path` for `event-kbd`/`event-mouse` and errors if none exist. It's only opened
  inside `draw()`, after the display opens, so removing presentation removes this requirement.
  In autonomous (`observe` + survival) mode the physical input is not what drives the bot —
  `gear::drive` writes into the same `Input` struct programmatically — so a headless build can
  construct a default `Input` and never open a device. (Console text input in
  [play/world/input.rs](crates/poulygon-launcher/src/play/world/input.rs) already no-ops when
  `display` is `None`.)

### 2.3 Audio (not a blocker)

- [play/audio.rs](crates/poulygon-launcher/src/play/audio.rs) `Audio::open` requires the sound-bank
  carrier file to exist (setup must have run), but the output device itself is best-effort:
  `AudioDevice::open_default_once()` in
  [client-audio backend.rs](crates/client-audio/src/named_audio/backend.rs) returns a disabled
  device when no output exists. So a headless pod needs the carrier present (or audio skipped),
  not a sound card. Skipping audio entirely in headless mode is the cleaner option.

### 2.4 Windows-specific code in the bot's path (all already cfg-gated)

- [poulygon-launcher core.rs](crates/poulygon-launcher/src/core.rs): `LOCALAPPDATA` state dir,
  `bedrock-core.exe` lookup, `CREATE_NO_WINDOW`, reparse-point checks on Windows; XDG state dir,
  file lock, `POULYGON_CORE` env on Unix. Both paths exist and compile per-target.
- Go core: per-OS device-model files already exist (`device_model_linux.go`,
  `device_model_windows.go`, … in [core/authcache](core/authcache/device.go)). Go is portable;
  nothing in `core/` needs a display.
- The desktop app's Windows ties (`windows-sys` in ~12 crates, DXC shader compile via
  `packaging/windows/dxc.json`, MSI/WiX packaging) do **not** affect the bot and are out of scope
  for this port.

### 2.5 Assets / carriers (a packaging requirement, not a code blocker)

- `play` loads hash-checked compiled carriers via `Resources::load` +
  `first_run::ensure_console` (the `setup` command): world/physics, font, audio bank, starter
  skins. AGENTS.md requires valid carriers at startup. A container image must run setup at
  build time (Depot) or mount pre-built carriers; it cannot skip them. Setup's interactive
  consent prompt returns `Consent::Unavailable` on a non-terminal, which the image build must
  handle (run setup where a terminal/answer is available during the Depot build, then ship the
  compiled assets read-only).

## 3. Headless/server modes that already exist

- **Bot:** none. There is no `--headless` flag; `observe` still presents. The closest existing
  pieces are the gates above (`display: Option<Display>` already models "not yet presented",
  console input already tolerates no display).
- **Desktop app:** wgpu's `noop` backend is enabled workspace-wide but used only by render
  tests (`publication_noop_render_plugin`, offscreen screenshot fixtures); the developer-control
  `hidden_window_requested` offscreen startup still creates a GPU adapter. There is no supported
  headless desktop mode, and porting the desktop app headless would be the wrong project anyway.
- **Web:** [web/client](web/client/Cargo.toml) (wasm) + [core/cmd/bedrock-web-relay](core/cmd/bedrock-web-relay/main.go)
  reuse `protocol`, `client-session`, `bridge` and `launcher` over a WebSocket relay — proof the
  protocol/session layer is transport- and renderer-independent.
- **iOS/Android:** [packaging/ios/client](packaging/ios/client), [packaging/android/client](packaging/android/client/Cargo.toml)
  wrap the same `cinnabar` library; Android even ships box64 helpers. Shared domain crates
  (`protocol`, `client-session`, `world`, `gameplay`, …) are Bevy-free per
  `tools/architecture/policy.toml`. None of this is needed for the bot port, but it confirms the
  layering the port relies on.

## 4. Realm sign-in and where the token lives

Traced through [core/authflow/flow.go](core/authflow/flow.go),
[core/authcache/cache.go](core/authcache/cache.go) and
[core/authcache/storage.go](core/authcache/storage.go):

1. `poulygon-realms login` (or any command) spawns `bedrock-core -socket-dir <tmp>
   -auth-cache <state>/auth.json -control-status` ([core.rs `Core::start`](crates/poulygon-launcher/src/core.rs)).
2. The Go core runs a Microsoft **device-code** OAuth flow (`auth.AndroidConfig` from
   gophertunnel): it emits a verification URI + user code, a human approves in a browser on
   another device, and the core polls until approved. The Rust side just polls
   `bridge::account_status` and prints the code. No password ever touches the client.
3. The resulting OAuth token (with refresh token) is persisted to `<state>/auth.json`:
   owner-only (0700 dir / 0600 file), atomic temp-file + rename, rejected if it's a symlink or
   over-permissioned. A derived cache and a stable `device.json` device profile sit beside it.
   Refreshes reload the file under a cross-process file lock (`auth.json.lock`), persist any
   rotated refresh token before returning, and keep a per-sign-in generation UUID so a stale
   process can't adopt a newer sign-in.
4. Rust↔Go communication is a local bridge socket in a short-lived temp dir
   ([crates/bridge](crates/bridge/src/endpoint.rs)); tokens never cross it except as auth state.
5. State directory: Linux `$XDG_STATE_HOME/poulygon/realms` (fallback `~/.local/state/…`),
   Windows `%LOCALAPPDATA%\Poulygon\realms`. A `launcher.lock` `try_lock` guarantees one
   launcher per state dir **on one machine only**.

For the cluster this means: the credential is one small JSON file. It must arrive as a
Kubernetes Secret mounted at the state dir (never in git, never in an env var that gets logged,
never copied by me — coordinator to arrange, §7). The device-code flow also gives a clean
first-sign-in story for the cluster client without ever sharing the current Windows host's file.

## 5. Smallest viable headless build

Reuse `poulygon-realms` + `bedrock-core` unchanged in protocol and gameplay. Changes, all in
the platform layer I own:

1. **Headless mode flag** (e.g. `POULYGON_HEADLESS=1` / `--headless` on `play`/`observe`):
   - never call `Display::open`, never build `Frame`, skip `TerrainScene::prepare_gpu`,
     overlay/players/props/held drawing and `Input::open`;
   - set `playing = true` when the stream reports the dimension transfer presentable and
     `network.finish_loading()` succeeds — the same condition, minus `display.is_some()`;
   - keep `WorldStream`, collisions, `PlayerState`, gear, observer and the Manders link
     exactly as they are. Server-observable timing is unchanged because movement/physics
     packets already flow through `movement::advance`, not through rendering.
2. **Skip audio** in headless mode (keep the carrier check or drop `Audio::open` behind the
   same flag).
3. **Container packaging:** multi-stage Depot build — Go core (`bedrock-core`), Rust
   `poulygon-realms` for `x86_64-unknown-linux-gnu`, carriers compiled by `setup` in the build,
   slim runtime image (no `/dev/dri`, no input devices, non-root user; `core.rs` already refuses
   euid 0). Record image digest + source commit as build labels.
4. **Clean shutdown / reconnect:** the launcher already handles SIGTERM/SIGHUP/Ctrl-C, drains
   the core and seals the spool inside a 15 s budget
   ([storage.rs `SHUTDOWN_TOTAL_BUDGET`](crates/poulygon-launcher/src/storage.rs), exit code 75 =
   storage hold). Today a dropped session (`NetworkControlEvent::Stopped`, transfer) bails and
   the supervisor relaunches. For the cluster: a bounded reconnect loop around the session with
   exponential backoff, holding the single-client lease across attempts, and **never** starting
   a second core while the old one may still be draining.
5. **Telemetry spool:** already implemented and bounded — `StorageManager` caps bot bytes at
   3 GiB, seals 512 KiB segments, uploads via `spool-v1`, deletes locally only after the brain's
   durable GCS ack with matching SHA-256, and enters hold (exit 75, `upload-spool` drain mode)
   before the disk can fill. Port = mount a PVC sized against that cap and verify the
   free-space reserve math (`MIN_RESERVE_BYTES` = max(10 GiB, 10%)) against the PVC size; that
   check reads filesystem free space, so a small PVC will trip the reserve — this needs a
   decision (bigger PVC vs. reserve override for containers), not new spool code.
6. **Health checks:** add a tiny health endpoint/probe command reporting core lifecycle
   (via the existing bridge status), spool pressure and last-observation age; wire it as the
   pod's liveness/readiness probe. No such HTTP endpoint exists today.
7. **Brain link:** `MANDERS_URL`/`MANDERS_TOKEN` env (or `manders.json` beside the exe) already
   parameterise [play/manders.rs](crates/poulygon-launcher/src/play/manders.rs); point it at the
   Section 9 brain's cluster-internal address. Gameplay owner owns the capture schema — I only
   transport it.

## 6. Single-active-client design (lease)

`replicas: 1` is not enough because rollout overlap, a rescheduled pod, or the current Windows host still running
can all produce two live sessions, and Microsoft refresh-token rotation makes two concurrent
cores actively harmful (each refresh can invalidate the other's view; the file lock in
`authcache` only works on one filesystem).

Design (no operator needed):

- A Kubernetes `Lease` (`coordination.k8s.io/v1`, confirmed available in `orca-workloads` —
  this service account can create/get/update leases there) named e.g. `poulygon-realm-client`.
- The pod's entrypoint (or a small launcher wrapper) must **acquire the lease before
  `bedrock-core` starts** and renew it at <⅓ of its duration for the whole session; the client
  exits (without signing in) if it cannot acquire, and stops the session if renewal is lost.
  Lease holder identity = pod name + a per-boot UUID; transitions are recorded in the Lease
  object itself for audit.
- the current Windows host cannot hold a Kubernetes Lease, so during coexistence the rule is procedural and strict:
  the cluster client may only acquire-and-run when the coordinator confirms the current Windows host is stopped
  (the coordinated cutover). The lease then protects all cluster-side races (rollouts use
  `strategy: Recreate` plus the lease; a rollout's new pod blocks on the lease until the old
  pod's session has drained and released it).
- Token file on a `ReadWriteOnce` PVC (or Secret-mounted copy in the state dir) so a replacement
  pod reuses the same device profile and refresh generation instead of signing in fresh.

## 7. Concrete blockers and decisions needed

1. **`play/world.rs` edit permission.** The display gate and `playing` transition live in
   [play/world.rs](crates/poulygon-launcher/src/play/world.rs), which the assignment puts under
   the gameplay owner's files ("Ask me before touching those files"). I need the coordinator's /
   gameplay owner's go-ahead for a narrowly-scoped headless change there (or they make it and I
   do everything around it). `gear/` and `manders.rs` decision logic need no changes.
2. **Credential provisioning.** I need a Secret in `orca-workloads` (name TBD) holding the
   Realm account's `auth.json` (+ `device.json`), created by the coordinator — either from a
   fresh device-code `login` run for the cluster client or by securely placing the existing
   cache. I will not copy existing credentials myself. Question: fresh sign-in for the cluster
   identity, or moved cache? A fresh sign-in starts a new generation and avoids two hosts ever
   holding the same refresh token — my recommendation — but it must happen exactly once, while
   the current Windows host is still the only live session, and the token must never be used until cutover.
3. **Spool reserve vs PVC size.** The 10 GiB free-space reserve will refuse to start on a small
   volume. Decide: ≥16 GiB PVC, or a container-specific reserve override (platform-layer change
   in `storage.rs` constants/policy — allowed, but gameplay owner should agree since capture
   completeness depends on it).
4. **Carrier build in Depot.** `setup` needs a non-interactive path in the Depot build and the
   compiled carriers baked into the image; confirm the Depot project (`04pq4c9316`, from
   `poulygon-win7/depot.json`) is the right project for this image or name a new one. Nothing
   compiles locally.
5. **Reconnect semantics need gameplay-owner agreement** because relaunch touches epoch/session
   handling in `world.rs`/`progress.rs` (respawn and sealed-cover behaviour after restart is a
   known hazard — see the current Windows host notes). My loop must reuse the existing supervisor contract
   (exit codes, 15 s drain, exit-75 hold) rather than inventing new session behaviour.
6. **No live sign-in and no second session** until the cutover plan in §8 is agreed. Validation
   before cutover uses recorded Realm telemetry from the GCS archive and offline carrier checks
   only — no synthetic sessions.

## 8. Cutover and rollback plan (draft, for coordinator + gameplay owner)

Cutover (single-client, coordinated):
1. Depot-build the headless image; record digest + commit. Deploy to `orca-workloads` with the
   lease wrapper but sign-in disabled (it acquires nothing, starts no core).
2. Provision the Secret (decision §7.2). Verify spool PVC, health probes, brain reachability
   (`MANDERS_URL` cluster-internal) without starting a session.
3. Agree a window with the gameplay owner (mind sealed-cover/daylight hazards on the current Windows host).
   Stop the current Windows host via its authorised graceful stop; confirm supervisor exit, core drained, spool
   backup `bad=0`, and brain observation age stops advancing.
4. Only then enable the cluster client: it acquires the Lease, starts the core from the Secret,
   connects, and must show a new epoch with fresh observations/decisions in `/api/stats` plus a
   real action or respawn. Otherwise stop it (lease released) and restart the current Windows host — rollback is
   "stop cluster, start the current Windows host from its rollback copy", leaving the GCS archive and brain untouched.
5. Rollouts after cutover: `Recreate` + lease wait; never two pods signed in; at most one
   rollout per hour per existing safeguards.

Rollback: cluster client stopped → lease released → the current Windows host started via
`schtasks /Run /TN "Poulygon Survival"` with its pre-cutover installed hash. No data migration
back is needed because the spool uploads to the same brain/GCS archive throughout.

## 9. What I did not check

- I did not run the bot, the desktop client, or any build; did not inspect the current Windows host's live processes;
  did not read any credential file; did not check Depot project configuration beyond the
  `depot.json` id; did not verify the brain's cluster-internal DNS name for `MANDERS_URL`.
- Kits 116/117 and the gameplay owner's capture/control draft were not available to me; the
  reconnect and health designs above are written against the current tree and need their review.

**Ask:** approve Phase 2 scope (headless gate in `play/world.rs` + audio skip, container/Depot
packaging, lease wrapper, health probe, reconnect loop), decide §7.2 (fresh sign-in vs moved
cache) and §7.3 (PVC size vs reserve override), and confirm who makes the `world.rs` edit.

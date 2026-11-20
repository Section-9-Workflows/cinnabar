# Playable Poulygon client

The native client targets Bedrock servers and Realms on a VAIO P running
Poulsback, with survival, creative play and in-game text chat as the goals.
It uses abstract flat-shaded graphics and a console UI without X or Wayland.
Builds may run remotely; Realm play does not depend on a particular build host.

## Implemented foundations

- Terminal Microsoft sign-in, native Realm discovery and saved selection. Account validation and
  real practice-server login passed on a VAIO P.
- Console resource setup with the existing consent, download verification and
  asset compiler. The preparation kit ships without downloaded game assets.
- Asset-derived cube colors and ordinary opaque block-model conversion, sharing
  model tables and the mesher's rotation and lighting inputs.
- Retained terrain publications with explicit geometry capacity, transactional
  replacement, camera-relative coordinates and presentation acknowledgements.
- The original world-ingress admission module without Bevy. The default host
  remains enabled for existing upstream callers.
- Existing inventory routing over the shared player state, and UI/chat controllers
  without a desktop clipboard dependency. A compact native text HUD/chat view is implemented; full JSON-UI presentation remains incomplete.
- Session generation changes, transfer addressing and off-frame retirement are
  available with the portable UI runtime, using the same player-state owner.
- Native console text separated from demo shortcuts; keyboard/pointer events and
  held-key recovery. Display close restores signal handlers and prevents retry
  after an uncertain GPU outcome. Validate these engine changes on the target
  hardware for each release.

## Remaining implementation

1. Finish live acceptance of the native `poulygon-realms play` game host. Reuse account,
   consent, asset acquisition, session and resource-pack flows. Connect the world
   queues to terrain publication. Preserve ordered controls, inventory routing,
   server corrections, version checks and cancellable joins.
2. Complete tinted, cutout and translucent terrain, fluids, special block models,
   actors, equipment and selection/mining feedback. Unsupported required content
   must remain explicit; do not silently hide surfaces or obstacles.
3. Connect physical input to Cinnabar's semantic input and movement owners. Add
   bindings, sensitivity and console-focus handling. Keep console text separate
   from gameplay actions. Provide narrow device access without running the
   account/network client as root.
4. Adapt existing HUD, chat, inventory and screen controllers to native drawing.
   Cache fonts and item images, implement clipping, and preserve permissions and
   authoritative inventory transactions. Chat/menu focus must release gameplay
   controls while networking continues.
5. Connect survival and creative interactions: mining, placement, item use,
   combat, crafting, containers, equipment, health/hunger, respawn, flight and
   creative inventory. Add game audio through the existing audio behavior and a
   console-compatible output path. Handle dimension changes and reconnects
   without replaying previously sent actions or chat.

Use existing engine-independent owners. Extract only behavior trapped in host
adapters; do not copy gameplay rules into Poulygon. Keep templates, game assets,
credentials and saves outside Git. Voice chat, Marketplace parity and offline
BDS on the 32-bit client machine are deferred.

## Acceptance and delivery

- Compile optimized i686 artifacts through Depot and retrieve each artifact once.
  Install versioned packages with rollback; preserve existing terminal sessions
  and a recovery console.
- After account setup and consent, use a real BDS world on a reachable server,
  with persistent saves and clean shutdown.
- Start at native display resolution, two chunks and a 30 FPS target.
  The first five-chunk joins exceeded the native vertex buffer. Measure
  actual frame pacing, memory, chunk loading and input response on the VAIO P. Reduce
  decorative detail before resolution. These are starting targets, not results.
- Verify survival and creative workflows, readable chat/inventory, other players,
  persistence after reconnecting, and return to the console. Then verify an invited
  Realm and bidirectional text chat with another player.
- No unit tests, synthetic worlds, fabricated packets or mock services. Record
  missing live evidence separately from implemented source; publication of a work-in-progress
  branch is not release qualification.

The console setup build completed on the VAIO P Atom Z550 on November 17, 2026.
It downloaded and verified the official pack, prepared 282 MB of resources, and
reused them on a second launch without downloading or compiling again. This
checks resource preparation. The saved account subsequently authenticated and
joined the real practice server. Native terrain frames and control admission
were observed on the VAIO P; the first runs stopped at the checked vertex capacity.
The compact view, back-face culling and smaller font geometry were not sufficient:
the fully loaded world still exceeded the CPU frame writer's staging buffer.
Larger frames now use the driver's existing indexed GPU draw path with separate,
growing geometry storage. This compiled on Depot; live rendering is still pending.
The native host also shares the original equipment tick schedule, retains movement
under transport backpressure, and sends the existing movement-correction sync.
Sustained frames, interactive input and chat delivery remain live acceptance work.

This work is not a complete playable release. The native host exists, but the
remaining gameplay and presentation adapters listed above are still required.

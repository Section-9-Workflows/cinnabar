# Poulygon port

This fork is starting a console client for the VAIO P's SGX535. Cinnabar owns
world state and gameplay. Poulygon owns colored geometry and native Poulsback
presentation. The first adapter has no Bevy or wgpu dependency.

`poulygon-render` takes an existing `meshing::ChunkMesh` and the active asset set.
It preserves merged cube faces and derives colors from the actual material art.
Flat faces use one average color. Patterned faces use four colored regions per
merged face, without GPU textures. Corner lighting uses the supplied block,
sky-light and ambient-occlusion samples with a provisional abstract light curve.
Each patch has one flat color, as required by the current native backend.
Detail is chosen when the mesh is built. Only that geometry is retained, and
uniform colors keep a single quad. Patterns are not regenerated each frame.

The experimental `poulygon-realms play <address>` command now connects this
adapter to the real session, world queues and movement owner. It still lacks
complete survival interactions and screens. The [implementation checklist](poulygon-playable.md)
tracks those gaps. Keep the client under the ordinary user account on an active
Linux VT; grant input-device access separately.

## Current boundaries

- Cube and block-model surfaces use the installed assets. Biome tint, fluids,
  bamboo/lily-pad placement and partitioned faces are converted to flat geometry.
- Cutout and translucent materials use open geometric patches. This is a visual
  approximation, not texture or alpha-blending parity. Invisible terrain markers
  remain invisible in the normal view.
- Converted terrain is retained in shared GPU storage. Cave connectivity, whole-mesh
  bounds and cube-face direction reject hidden work before compact index lists are
  uploaded. The GPU transforms four shared vertices per quad. Geometry is replaced
  only when its publication changes or the nearby coordinate origin is rebased.
  Models and liquids contribute their actual extents to visibility bounds.
- The current native buffer has a fixed capacity. Overflow ends the session
  before GPU submission; it must not cause a partial world or a driver retry.
- The compact text HUD is provisional. Image-based inventory screens, actor
  rendering, interactions and sound still need their native adapters.
- Lighting currently approximates the light curve and does not render the full
  time-of-day, weather or atmosphere model.

## Shared runtime

`client-runtime` with `default-features = false` exposes the existing world-event
admission code without Bevy. Its default `bevy-host` feature preserves the
upstream application interfaces. Adding `features = ["ui"]` also exposes the
existing inventory event routing over `player-state::PlayerState`. Chat and UI
controllers can build with `client-ui`'s default features disabled; clipboard
operations then report that no desktop adapter is available. This does not yet
draw those controllers through Poulygon.

The Depot recipe compiles the adapter and both portable runtime configurations
for i686, and records their actual dependencies. The optional
`--target desktop-check-result` checks the upstream application library with its
desktop adapters. It does not run tests or include desktop code in the console
artifacts.

`Palette::from_assets` takes `Arc<RuntimeAssets>` so model conversion shares the
validated source tables. `TerrainScene` budgets converted quad storage; asset
storage and bookkeeping are separate. Reset the scene on session, dimension or
asset changes. Call `presented` only after successful native presentation, never
following a capacity refusal or GPU error. The host must append its background
and HUD before presenting an otherwise empty terrain frame.

The [playable-client work](poulygon-playable.md) remains in progress.
Compilation does not establish a real-world frame pass or multiplayer readiness.

## Build

Use an authenticated Depot CLI and a container-build project:

```sh
depot build --project YOUR_PROJECT --build-platform linux/amd64 \
  --platform linux/amd64 --file tools/poulygon/Dockerfile \
  --ssh poulygon="$HOME/.ssh/id_ed25519_poulygon" \
  --secret id=github_known_hosts,src="$HOME/.ssh/known_hosts" \
  --build-arg SOURCE_REVISION="$(git rev-parse HEAD)" \
  --save --save-tag "cinnabar-$(git rev-parse HEAD)" \
  --metadata-file /absolute/private/run/metadata.json .
```

The AMD64 builder cross-compiles the adapter and native engine for i686 with
Bonnell tuning. The artifact contains the compiled adapter, an engine demo
package, dependency inventory and compiler/source records. The demo package is
not a Minecraft executable. Build credentials stay in the host's existing private
store and are supplied through the process environment, never Docker build args.
The private engine repository uses BuildKit SSH forwarding with its dedicated
deploy key and verified host keys. The private key is not copied to the builder.

No unit tests, generated test worlds, fake packets or software GPU substitutes
are used for this port. Acceptance needs a real world or server and displayed
frames on the VAIO P. The original Cinnabar tests remain intact.

## Validation scope

The native adapter and engine demo have compiled for i686 with Bonnell tuning,
Rust release optimization and native GCC LTO. The portable adapter does not need
Bevy or wgpu. Native game rendering, controls and incomplete gameplay features
are tracked in the [implementation checklist](poulygon-playable.md).

This is a work-in-progress branch. A successful build or displayed frame does
not establish complete multiplayer play, visual parity or acceptable frame
pacing. Use a real server and target hardware to validate those separately.

## Next integration point

Use `WorldStream::pop_mesh_change` from `chunk-pipeline` to consume real mesh
publications. Preserve its revision, removal and acknowledgement rules; failed
or unsupported geometry must not be acknowledged as displayed. Load the installed
game assets through Cinnabar's asset loader and rebuild the palette when they
change. Choose a real world/server before the first displayed-frame pass.

That first view also needs a camera, complete supported terrain for the chosen
world, visibility/detail limits within the native vertex capacity, and an input
path that does not let the demo's keyboard polling consume gameplay commands.
Movement, block interaction, inventory and HUD follow through Cinnabar's existing
domain APIs. These are outstanding work, not features of the adapter above.

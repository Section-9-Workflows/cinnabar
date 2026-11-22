# Poulygon console launcher

This terminal launcher uses Cinnabar's Go core for Microsoft/Xbox sign-in and
Bedrock Realm discovery. Use an account invited to the Realm. No Microsoft
password goes into the terminal: sign in through Microsoft's device-code page
on a phone or another computer.

Run these as your normal user, inside or outside fbterm. They do not open a GPU
display, switch consoles or enter the Realm.

```sh
poulygon-realms setup
poulygon-realms login
poulygon-realms list
poulygon-realms select "the exact Realm name from the list"
poulygon-realms status
```

`setup` prepares the game's resources through Cinnabar's existing first-run
flow. It asks for consent in the terminal, downloads the pinned official sample
pack, checks its hash, and compiles the required assets. It needs no desktop
window. Resources stay under the sibling `poulygon/minecraft` directory in your
state folder. A later run checks for missing or stale assets before rebuilding.
The package includes the compiler and preparation kit, but no downloaded game
assets. This step does not require a Realm invitation or enter a world.

`list` reads the live Realm list. It also starts sign-in if the local account
needs it. If names overlap, select the `realm_id/ID` printed under the right
entry. Selection stores the core's typed Realm target. It does not store a
temporary server address or claim that a game connection succeeded.

Ctrl+C cancels the request and closes the helper through its native stdin
lifeline. Authentication and Realm discovery keep their upstream retry behavior.
Only one launcher may use the local account files at a time.

The private files are under `$XDG_STATE_HOME/poulygon/realms`, or
`~/.local/state/poulygon/realms` when that variable is unset. Authentication
tokens belong to the Go core. `selected-realm.json` holds the selected name and
typed target, and `core.log` holds the helper's diagnostics. The state directory
must be owned by you with mode 700. Run without sudo.

The experimental `play <server-address>` command connects the native display,
world queues and player prediction to a live session. Unlike the setup commands,
it needs an active Linux VT outside fbterm and access to the GPU and input devices.
The account/network process must still run as the normal user. A privileged
console launcher can grant device access and restore the previous console.

Controls: WASD moves, mouse or arrows look, Space jumps, Shift sneaks, Ctrl
sprints, and number keys or the wheel select a hotbar slot. T opens chat; Enter
sends it. Escape closes chat, or leaves the world when chat is closed. The
compact status view reads the actual health, hunger and selected-slot state.
The HUD uses [Press Start 2P](https://fonts.google.com/specimen/Press+Start+2P)
at twice its original pixel grid, with the installed font carrier as a fallback
for characters the HUD face does not supply.

This is not a complete playable release: mining, placement, inventory screens,
crafting, full actor presentation, audio, respawn and dimension travel remain under
development. Normal play refuses resource-pack worlds. Observer mode can join
with base visuals and server-supplied block physics, without applying pack artwork
or reporting it as applied. It skips pack downloads and records each offered UUID,
version, size and required flag in `core.log`. Pack names are unavailable without
their manifests; content keys and download URLs are never logged.
Custom objects may be missing or inaccurate. Java Realms are
unsupported. Do not use this build in a valuable survival world yet.

Terrain retention follows completed player physics through the shared world stream.
Retained GPU vertices and unchanged visible index lists survive between frames.
The frame log includes retained columns and index-upload bytes; zero upload bytes
means the previous index buffer was reused, not that the frame skipped rendering.

## Observer mode

Run `poulygon-realms observe` to enter the saved Realm, or give it a server address
or `realm_id/ID`. The client rotates between nearby players every 40 seconds,
turns toward them and follows at walking speed, keeping roughly five blocks away.
With nobody nearby, it plans routes toward less-visited terrain. Both modes use
an incremental graph search over loaded collision geometry. Searches cover the
next 16 blocks and continue in short CPU slices across frames. Completed routes
lead to another search, so that radius does not limit the total journey.
The observer remembers visited surfaces and avoids failed passages for a minute.
If movement stalls or a passage changes, it replans. A nearby player takes priority
over exploration. O toggles manual control. Chat pauses automatic movement;
Escape still leaves.
The HUD shows route progress, travel distance, and the current action.
Navigation logs report distance, visited surfaces, routes and recoveries each minute.
Player silhouettes use live server positions and body bounds. They are a provisional
presentation, without skins, equipment or animation.

Following uses ordinary player prediction and collision handling. Routes include
one-block climbs and descents, with landing clearance and jump-headroom checks.
Unknown terrain, liquids, cobwebs and powder snow are excluded. Routes cannot cross
closed doors, swim, dig, or find players outside the server's loaded actor range.
Complex passages and custom blocks may still prevent progress. The observer does
not teleport, mine, attack, place blocks or send chat.
This is still a survival character: mobs, environmental damage and server events
can affect it. There is no automatic respawn or reconnect.

## Verify Realm access

Complete `login`, then confirm that `list` includes the intended Realm. Select it and
check `status`. If the list is empty, check that the signed-in Xbox account has
accepted the Realm invitation in Minecraft Bedrock. Report the visible error
if a step fails; do not share token files or a pending sign-in code.

### Console input access

On a logind host, install `tools/poulygon/70-poulygon-console-input.rules` in
`/etc/udev/rules.d/` and reload udev. The rule gives the active local login
access to keyboard and pointer events. It does not add the account to the
input group. Reconnect the input devices or trigger their change events to
apply it to devices that are already present.

Run the account and game client as your normal user from a free Linux VT.
The rule does not grant an SSH login control of the display. A root-managed
launch service may grant its non-root game process the input group when
remote deployment is required.

## Custom player skin

Place a classic-model PNG at `~/.local/state/poulygon/minecraft/data/skins/player.png`
(or the equivalent under `XDG_STATE_HOME`). The launcher reads it at the next
join and sends it through the existing Bedrock login skin fields. The file stays
in user data across client upgrades. Supported sizes are 64x32, 64x64, 128x64 and
128x128; legacy layouts are expanded by the shared skin converter. A malformed
file stops the join with an error. Removing the file restores the starter skin.

This sets a client-provided classic skin; it does not change the Microsoft
account's cloud Dressing Room. Other players' trusted-skins settings may hide
imported skins. The native observer's simple actor silhouettes do not display
full player skins yet.

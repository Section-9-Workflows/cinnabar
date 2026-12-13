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
sprints, and number keys or the wheel select a hotbar slot. Left click attacks
the actor under the crosshair with the selected item. Hold it on a block to dig;
the HUD shows destroy progress and the selected item. A swinging hand or sword,
a gold border on the targeted block face, and material-specific hit sounds show
admitted mining. The activity line distinguishes travel from breaking; the
progress indicator is a local estimate until the server removes the block. Mining uses the shared
Bedrock timings, permission checks and negotiated block-breaking mode. Terrain
changes only after the server publishes the result.
G toggles starter-equipment gathering and automatic travel. It looks for tree
trunks near leaves, mines wood, collects drops, and uses the native recipe and
inventory paths to make planks, sticks, a crafting table and a wooden sword,
then a wooden pickaxe, a wooden door and a refuge. The pickaxe precedes stone excavation; other tools wait until shelter is usable.
Craft output is checked against settled inventory; server rejection is recorded
and the recipe is reconsidered after reopening the inventory. Unanswered requests
are not replayed.
It keeps a sword in the hotbar while using tools to gather.
Workbench placement uses the collision surface and checks its top face from the
player’s eye. If no reachable face is available, travel continues to another spot.
With equipment ready, it looks for a dry soil or stone hillside away from nearby threats
and construction, favoring less excavation. It checks the entrance with the same
collision rules as walking and requires an intact floor, roof and
back wall. The refuge is a narrow, two-block entrance chamber inside that enclosure; excavation
leaves the floor and roof in place. It enters before placing the door, confirms
the closed door from server state, and waits inside. This is a starter refuge,
not a fortress: doors and dirt remain destructible. Home expansion can add a bed;
respawn registration is recorded only after the server sends a personal spawn confirmation.
Full-auto searches for supplies and shelter instead of following nearby players.
Observer-only mode retains player following.
Once the chamber is usable and a door is available, threats or low health
prioritize entering and closing it. Returning to a closed refuge approaches the
outside landing first so navigation is not blocked by the closed door before it
is within reach to open. A ready refuge with an open door is a standing priority:
full-auto returns to it even without a visible threat, and when the walking route
is blocked it excavates toward the refuge centre rather than searching for open
ground. Immediate melee defense remains active.
If equipment is lost, gathering resumes. O suspends automatic work for manual
control; pressing O again restores the previous full-auto setting. Right-click
uses a wooden door under the crosshair. Shelter coordinates are
retained across sessions and checked against live terrain before reuse. Shelter construction remains under
live validation; the routine does not grant items or bypass server permissions.
Home construction plans a protected 5×5 room with three-block headroom, an inner
door, workbench, chest, furnace and lights. Later jobs prepare a bed, replacement
equipment, separate rooms, a walled crop plot and a second secured exit. Expansion
requires a verified natural enclosure and leaves unfamiliar construction alone.
Chest operations use only recorded owned containers, wait for inventory confirmation,
and reserve carried supplies before depositing extras. Food targets are eight
prepared portions carried and sixteen stored. Missing resources remain named
blockages; the client does not invent ingredients or successful placements.
A blocked home stage yields to food, tools and rest and is retried after a short
cooldown without discarding the recorded home state. These stages are implemented
but still require a complete live construction run.

Walking records directed passages, including independently checked return paths.
Repeated edges without approaching the destination are excluded after three cycles;
local terrain changes allow reconsideration. Routes are rechecked against loaded
collision geometry before use. Unknown terrain remains unknown.

Progress is stored under the game state directory in
`progress/<world-key>/events.jsonl` and `current.json`. The key is a hash of the
selected Realm or server target; different worlds keep separate records. The
append-only history records settled inventory samples, craft requests and replies,
deaths, shelter observations, and cleared block coordinates after mining. A
clearance records an observed world change, not proof that no other player helped.
Inventory samples run every two seconds; craft events retain intermediate outputs.
`current.json` is replaced atomically and includes retained items, lifetime craft
outputs, death sites, the required shelter cells and door state, and activity outcomes
per strategy. Seconds, gains, clearances and deaths remain separate: walking and
repeatedly recovering lost items do not establish a completed shelter.

Recent death sites penalize route choices. Persistent work orders record their
objective, required materials, destination, next action, interruption and blockage.
A stalled approach retains the selected home and commits to a different terrain
recovery route. Escape targets require loaded natural footing, solved skylight,
clear headroom and two checked walking exits. Recovery finishes at that target,
not after an arbitrary distance travelled. Unproductive destinations are avoided
while another is sought. Incidental clearance does not reset objective progress;
planned shelter excavation does. Escape success is recorded separately and does not reset material progress.
Repeated deaths temporarily prioritize refuge and safer supplies
instead of another recovery trip to the death site. Full-auto continues running;
neither a blocked job nor repeated deaths disconnects the client or disables
reconnection. Explicit Stop or a normal user exit still ends the run.
These are explicit rules, not a learned model. Respawning does not reset material progress.
The readiness score uses current capabilities: 20 points for a weapon, 10 each for a door and crafting
table, up to 10 for safe food, up to 30 for cleared shelter cells with an intact
shell, and 20 for a closed refuge. It is unavailable while inventory is unsettled
or the player is dead. It is a checklist score, not a predicted survival chance.
Lifetime craft counts cannot raise it after the resulting items are lost.
Mixed wood types are counted separately when preparing a door recipe.
The current record names the objective and its reason. A completed refuge is
reused at night, during storms, and during recovery. Daytime work stocks safe
food before extra tools. Nearby visible drops that match recently lost items
can be recovered when no hostile is observed nearby; an unreachable drop is
abandoned. This cannot prove ownership or safety outside the observed area.
Longer survival and completed shelter construction still need
live validation.

Automatic travel holds jump in water and looks for a clear route to a dry bank.
Travel follows the route while the camera turns, including turns toward an
attacker during automatic defense.
Repeated walking inside a confined area can trigger escape excavation even when
short routes remain available. Recovery finishes clearing a step before applying
the walking-stall check, and retains visited ground after leaving the area.
Gathering requires a visible block within reach. It remembers trees that make
no approach or harvest progress and chooses another. Repeated visits without
new ground trigger a committed terrain escape. Gathering stays paused until the
player moves out of the trapped area; climbing one step does not end recovery.
Threats are assessed before work selection. Retreat takes priority over terrain recovery,
except for a checked soft-block escape cut or closing an available refuge. Recent
damage and nearby exposed threats prevent stopping to excavate. Automatic defense
remains active during recovery.
Mining can aim directly overhead to clear jump headroom.
Leaf litter is allowed around escape steps and can be cleared for headroom;
the step itself must still have solid natural support.
Routes include a clear move to the cell centre before a grid jump, keeping the
launch position within the cleared headroom.
Escape attempts retain their selected destination and avoid failed steps. They
choose another destination when approach progress stops. Excavation still requires known natural terrain
and leaves supporting blocks in place. Water near a work site does not rule out
every direction; each cut must avoid opening adjacent or overhead fluid and
stay away from constructed or unknown blocks. Safe walking steps do not inherit
a digging prohibition from unrelated nearby blocks. Recovery ranks steps by distance to the selected destination and previous visits;
canopy recovery retains its checked descents.
Recovery during retreat can clear soft natural cover when there is time to do so.
Slow stone excavation waits until the threat has cleared; normal mining timing applies.
Walking gets a fresh stall timer after the passage is cleared. Floor checks
ignore tiny rounded wall contacts, matching the collision checks.
Server relocation clears old routes and targets. Defense keeps a valid nearby target and preserves the
automatic travel direction while turning to strike.
Automatic
defense selects an available sword or axe and turns toward a known hostile within reach
when the player is not moving the view. It preserves manual movement and checks
line of sight. B toggles automatic defense, which starts enabled. A nearby actor
can also become a defensive target when local damage coincides with its swing
and facing direction, or a mob's declared target identifies the local player.
This response takes aim priority even in manual mode, repeats normal melee
strikes within reach, and expires two seconds after the last matched attack.
In automatic travel, a ready sword or axe also enables approaching nearby known
hostile mobs and pausing gathering to fight. Creepers retain avoidance. Without a
weapon, retreat advances in segments within the local navigation radius. It ends after nearby threats have been out of
sight for eight seconds and no damage has arrived for twelve seconds. A minimum
travel distance no longer keeps the character fleeing behind safe cover.
It changes direction when the route points toward a threat,
not on a fixed timer. Ranged mobs use a wider threat envelope and visibility checks
at both torso and head height. Retreat checks nearby supported passages, favors
cover from ranged fire, and reconsiders its heading when movement stalls. These
are avoidance heuristics, not projectile prediction. Blocked retreat starts terrain
recovery after three seconds without movement,
or six seconds without reaching new ground. Recovery follows the retreat heading
and can clear a two-block-high level passage through dirt, leaves or vines as well as an
uphill step or a checked short descent. It finishes moving through each cut before
choosing another one. Ordinary escape goals retain their starting height instead
of biasing routes toward cliffs or moving with each elevation change. Recovery
keeps a detour while it reaches new ground. Death and respawn clear old escape
and gathering state.
Stone excavation during evasion requires a pickaxe. The supporting floor,
nearby-construction checks and fluid checks remain in place. Dropped items can be
collected along the route, but escape takes priority over stopping to gather them.
Canopy recovery favors descending instead of seeking higher ground. It can use
leaves or logs as support and clear a one- or two-block descent only with a known
landing below. The two-block limit stays below the usual
[fall-damage threshold](https://minecraft.wiki/w/Damage#Fall_damage), though server
rules can differ. Downward mining admits only the selected block; the landing stays
intact. The walking planner also checks two-block descents. Missing terrain,
nearby construction and fluids still prevent excavation. Recovery stays active
until the player reaches natural ground. During that descent the planner excludes
uphill moves, clears pending jumps, and checks the feet position before treating
a landing as reached. Standing-surface queries use the physics body's full
footprint, including narrow contact at a block edge.
Live validation reached ground and resumed gathering, but health fell near the
final descent. The damage source remains unconfirmed; damage-free descent is
not yet verified.
Route planning now prefers level or one-block descents and charges a higher cost
for two-block drops. Walking toward a descent slows down and does not sprint, so
stepping off a ledge stays deliberate. Escape excavation avoids two-block drops
while health is low, allowing level and one-block descents instead.
Water still uses the swimming controller and does not enable excavation.
Automatic gathering enters health recovery at four hearts and stays in it until
health reaches eight hearts. It eats supported safe food through the shared
held-item transaction path, using server hunger and inventory updates. When the
food bar permits natural regeneration, it rests between threats. Low food takes
priority over equipment and shelter work: nearby dropped food, ripe berries,
unnamed adult sheep/cows/pigs in open natural terrain, and oak leaves are sources.
Animals marked as owned, tamed, young or named are excluded. Visible construction
near an animal prevents hunting; this cannot establish ownership of every animal.
Raw mutton, beef and pork are allowed; unsafe foods and unknown item-use profiles
are skipped. Cooking is not implemented. Craft failures pause equipment work,
leaving health recovery and terrain escape available. Natural regeneration still
depends on the server's rules.
Terrain can still obstruct escape. With a ready weapon, automatic defense can
strike an attacker within reach during retreat while preserving the movement
direction. Unarmed retreat does not stop to trade blows.
Escape keeps its sprint request during terrain recovery. While the camera turns,
relative movement follows the checked waypoint instead of stopping at each corner.
The normal movement rules still control whether sprinting is available.
Players and pets remain protected without the correlated attack evidence.
Damage events lack an attacker ID, so attribution is approximate; ambiguous
candidates are ignored. Ranged attackers outside melee reach cannot be hit.
A selected sword has a simple first-person silhouette and shared swing animation;
material textures and other held-item models are still incomplete. T opens chat; Enter
sends it. Escape closes chat, or leaves the world when chat is closed. The
compact status view reads the actual health, hunger and selected-slot state.
Hearts and food symbols sit at the upper left. The bottom hotbar shows nine
slots, item counts and the selected item's name. Shield, compass and pickaxe
symbols at the lower left show defense (B), automatic travel (O) and gathering
(G). A short activity line replaces the full-width status panel; detailed
navigation and crafting events remain in the log. Item symbols are simplified
shapes, not the server pack's inventory artwork. Chat keeps one recent line
visible and expands when opened. Mining progress appears below the crosshair.
The HUD uses [Press Start 2P](https://fonts.google.com/specimen/Press+Start+2P)
with compact labels and the installed font carrier as a fallback
for characters the HUD face does not supply.

This is not a complete playable release: custom mining components, placement, inventory screens,
crafting, full actor presentation and dimension travel remain under development.
Packet-driven sounds, local movement, admitted melee hits and actor hurt/death
notices use the shared audio mixer. Cave and underwater ambience, dimension loops
and music use the shared scheduler. Overworld music follows the current biome
when its definition supplies a track; normal pauses between songs remain. Crossing
biomes preserves the pending countdown. Local footsteps have a 6 dB boost. Music
requires the referenced recordings in the local sound bank; the sample resource
pack alone supplies definitions without those recordings. Custom
resource-pack sounds remain incomplete. Normal play refuses resource-pack worlds. Observer mode can join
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
When no route brings it closer to a goal, it can take a checked detour toward
less-visited ground instead of repeating the same empty search.
Failed passages reset the movement-progress timer and stay excluded when the
search centers its first step. Route completion uses the same horizontal
tolerance as waypoint arrival. An escape step with no approach progress can be
abandoned before its mining deadline; active digging retains that deadline.
If movement stalls or a passage changes, it replans. A nearby player takes priority
over exploration. O toggles manual control. Chat pauses automatic movement;
Escape still leaves.
The HUD shows route progress, travel distance, and the current action.
Navigation logs report distance, visited surfaces, routes and recoveries each minute.
Players use the shared animated skin model. Skin colors are sampled into cached
polygons for the flat-color renderer, so fine detail is approximate. Unavailable
skins use a simple humanoid. Equipment, capes and animated skin layers are not yet
rendered.

Following uses ordinary player prediction and collision handling. Routes include
one-block climbs and descents, with landing clearance and jump-headroom checks.
Unknown terrain, liquids, cobwebs and powder snow are excluded. Routes cannot cross
closed doors, swim, dig, or find players outside the server's loaded actor range.
Complex passages and custom blocks may still prevent progress. The observer does
not teleport, mine, place blocks or send chat. It approaches known hostiles when armed and retreats when unarmed.
This is still a survival character: mobs, environmental damage and server events
can affect it. Death automatically requests respawn in either control mode, except
in hardcore worlds. R requests respawn immediately; the server chooses the spawn
position. Reconnection remains manual.

## Local waypoint

Place `waypoint.json` in the private state directory with `position` (an array of
X, Y and Z coordinates), `dimension` (the server dimension ID), and an optional
`label`. The HUD shows a yellow bearing arrow, distance in blocks, horizontal
distance, and signed height difference. An upward arrow means straight ahead;
a downward arrow means turn around. It points directly toward the destination,
without calculating a safe walking route. Another dimension suppresses the arrow.

Set `POULYGON_MANUAL=1` before launching `observe` to start with manual controls
while retaining that command's resource-pack compatibility. O still toggles the
observer during play.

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
(or the equivalent under `XDG_STATE_HOME`). On Windows, use
`%LOCALAPPDATA%\Poulygon\minecraft\data\skins\player.png`. The launcher reads it at the next
join and sends it through the existing Bedrock login skin fields. The file stays
in user data across client upgrades. Supported sizes are 64x32, 64x64, 128x64 and
128x128; legacy layouts are expanded by the shared skin converter. A malformed
file stops the join with an error. Removing the file restores the starter skin.

This sets a client-provided classic skin; it does not change the Microsoft
account's cloud Dressing Room. Other players' trusted-skins settings may hide
imported skins. See Microsoft's [custom skin guidance](https://learn.microsoft.com/en-us/minecraft/creator/documents/skinpack?view=minecraft-bedrock-stable)
for the receiving client's trusted-skin setting. The native client displays skin
colors on prepared player geometry; fine pixel detail is still incomplete.

### Account Dressing Room slots

`tools/poulygon/persona-profile.py` reads a saved account slot through the discovered
Persona service. Give it an owner-only copy of the signed-in core's
`auth.json.join-auth-v1` with `--session`, and a private export path with `--output`.
`--slot` selects one of the five slots. No account token is printed.

To save an appearance, pass a JSON file with `--save`. The file must contain
`version` and `personaCollection.universalApp` in the native appearance format.
The tool saves the old slot beside the export before writing, then checks the
service's readback. Use pieces available to the account; this tool does not buy
or unlock items. An expired session must be refreshed through the core.

Account storage is working. Equipping these profiles in-game still needs Persona
part assembly and join support. The current launcher continues to send its
classic skin. A saved profile hash alone does not establish peer acceptance.

The Windows view follows the Realm's named clock, daylight rule, rain and thunder
levels. Sky and terrain darken at night and during storms. Flat rain streaks or
snowflakes use the loaded biome and roof heights, and rain uses the shared audio
scheduler. Terrain lighting still combines block and sky light; independent
night-time torch brightness, textured clouds and lightning flashes are incomplete.
Mobs use the shared entity geometry and animated bone poses with simple colors.
Missing appearances retain a visible bounding silhouette. Full mob texture and
material layers are not yet rendered. Server invisibility remains respected.


## Native client source map

The native launcher shares Cinnabar's account, protocol, world and gameplay code.
Its play loop uses Poulygon for rendering rather than the ordinary desktop renderer.
The Windows build takes the engine checkout as a separate build context.

| Area | Source |
| --- | --- |
| Launcher commands and account flow | `crates/poulygon-launcher/src/main.rs` |
| Live session and frame loop | `crates/poulygon-launcher/src/play.rs` and `play/` |
| Movement and automatic travel | `play/movement/`, `play/observer.rs`, `play/observer/` |
| Gathering and crafting | `play/gear.rs`, `play/gear/crafting.rs` |
| Terrain escape and destination checks | `play/gear/escape.rs`, `play/gear/escape/destination.rs` |
| Health, strategy and retained work | `play/gear/health.rs`, `play/gear/strategy.rs`, `play/gear/memory.rs` |
| Refuge and camp construction | `play/gear/shelter.rs`, `play/gear/camp.rs`, `play/gear/camp/` |
| Outcome history and progress decisions | `play/progress.rs` |
| Actors, held items and HUD | `play/players.rs`, `play/mobs.rs`, `play/held.rs`, `play/overlay/` |
| Sound and environment | `play/audio.rs`, `play/environment.rs`, `crates/client-audio/` |
| Native rendering integration | `crates/poulygon-render/` and the Poulygon engine checkout |
| Windows packaging and supervisor | `tools/poulygon/windows/` |

Paths beginning with `play/` are relative to `crates/poulygon-launcher/src/`.
The [Windows guide](../tools/poulygon/windows/README.md) covers build prerequisites,
controls and supervision. Before changing autonomy, inspect its callers in the play
loop and progress recorder. A successful request is distinct from a server-confirmed
inventory, terrain or construction result.


### Starter-work sequencing

The persisted starter stage gathers a local material batch, crafts the missing
weapon, pickaxe and door, then closes the refuge. Confirmed carried equipment
reduces the remaining requirement. Threat interruptions preserve this stage;
losing supplies recalculates its deficit. A remembered workbench is reused only
when verified in the local work area. Otherwise the batch includes a new table.
A prepared refuge can be closed as soon as a door is available.

Foraging targets observed food drops, eligible animals and ripe berries. Without
an observed source it yields to equipment work instead of repeatedly punching
leaves. Hunger and escape success are recorded separately from material gains.
These changes require live acceptance for sustained supplies and completed shelter.

Recovery destinations must be at least six horizontal blocks away and outside the recently explored cells. Completed escape destinations remain excluded for ten minutes, so walking around the same sky-lit pit does not repeatedly qualify as a new exit. Excavation toward a higher destination preserves elevation instead of digging down. Local navigation can use a one-block detour to leave a niche. Recovery first searches connected walking terrain within the local navigation window, checking passage in both directions. It prefers outward progress without losing elevation. If no eligible walking destination exists, the loaded-terrain scan still supplies an excavation target; that fallback does not prove a complete surface route. Searches run in short slices so movement and rendering continue. Retreat scoring also penalizes drops and paths without a return passage. A committed terrain exit takes priority over returning to the previous refuge; an already sheltered player can still secure the door. Craft results are reconciled before shelter selection so a finished craft cannot leave the progress watchdog waiting indefinitely.

Recorded deaths influence route planning for fifteen minutes. Tree selection excludes an eight-block radius around those recent deaths; live hostile detection remains independent of that history. This prevents old, overlapping death locations from excluding most supplies near spawn.

Navigation treats failed movement attempts and previously oscillating edges as route costs, rather than deleting collision-checked exits. Position corrections discard the stale route without blacklisting its waypoint. Physical passage checks remain mandatory. Live validation must distinguish fewer empty plans from actual resource progress.

The starter batch now equips a sword before accumulating pickaxe and door materials. The previous combined batch kept an unarmed player gathering after it already had enough wood for a crafting table, sticks and sword. Navigation preserves the final destination when choosing remembered intermediate waypoints.

Retreat candidates account for the closest exposed hostile at each checked landing, including cover from ranged enemies. A usable local landing remains the movement goal instead of extending the heading past verified terrain. The retreat search now explores a bounded local walking neighbourhood instead of only straight lines. Spiders, cave spiders and zombie villagers are treated as hostile. Torch construction falls back to charcoal from the owned furnace when coal ore is unavailable. Live multi-attacker survival remains the validation gate.

Confirmed wood collections supply a remembered travel area when no local tree is available. The hint survives respawn, remains dimension-specific, and yields to live threats and collision checks. Arrival resumes local tree search; an unproductive trip drops the active hint. Legacy progress can seed the hint from its recorded log excavations.

Terrain recovery now exits toward that committed work goal instead of the nearest arbitrary open ground: the selected tree, or the remembered wood area right after a respawn, steers both the connected-walking search and the loaded-terrain scan, including underground exits. The tree is kept across the recovery rather than rejected when recovery commits, and gathering gets a fresh approach window when recovery arrives; a tree that still makes no approach progress is abandoned by the normal gathering timeout. A threat heading still overrides the work goal.

On a long committed trip to a far work goal (an expedition, such as crossing a ridge to remembered forest), recovery waits much longer before digging: the walking navigator gets 30 seconds without movement or 90 seconds without new ground, against 12 and 30 seconds for local work. Digging stays the resilient fallback when walking genuinely cannot progress. A pit or roof climb finishes on verified standing ground at surface elevation, without requiring two reversible walking exits on the narrow ledge where the staircase surfaces. A committed trip to a surface tree within 14 blocks of elevation is never interrupted by recovery at all: the walking navigator's chained partial routes get the time to detour around gullies and descend ridges to valley trees, and a tree that still makes no progress is abandoned by the gathering timeout instead.

The trip home is latched the same way: once a refuge return starts (darkness, storm or health recovery), it keeps priority for up to four minutes regardless of distance- or light-gate flicker, and recovery steers to the refuge centre as a fixed destination with or without a pickaxe. Entering the closed refuge clears the latch.

Under fire the bot runs for home instead of away: with a ready refuge within 48 blocks, taking damage switches the goal to the refuge even mid-retreat, and the navigator's flee path heads there rather than away from the mob. That check also outranks terrain recovery, which otherwise kept digging escape passages inside bow range for minutes. Open-ground retreats in the spawn crater kept the unarmed bot in bow range of a camping skeleton until it died; the closed door is what actually ends the chase. A stationary creeper beyond 12 blocks stalemates like any other unreachable threat after 15 seconds without damage, because creepers only endanger within fuse range; fleeing one forever wedged the bot in a crater niche.

A sword is crafted in the personal 2x2 grid as soon as two boards and a stick exist, with no workbench detour, so the bot is armed minutes earlier. A freshly placed workbench also keeps its candidacy for ten seconds while the server terrain update catches up, and a verified table within 16 blocks is rediscovered and adopted instead of crafting a replacement; one stale terrain read used to discard the table, and the bot died travelling between two tables it had placed.

Surface retreats never descend: from elevation 62 or higher, retreat candidates below the starting height are not scored at all. Fleeing downhill repeatedly herded the unarmed bot into the spawn-crater mob pit; level and climbing landings, or the same-height fallback heading, keep it on the rim where the forest and refuge are. While fleeing a ranged threat the bot serpentines with checked lateral steps, so its path is never a straight line a skeleton can lead. At high health it also shoves back: one close melee mob within 2.5 blocks gets punched for knockback separation rather than free hits on a fleeing back, and the 16-health gate makes it disengage and run the moment the trade turns bad. Long work trips sprint as well as flees, so a cross-crater run fits inside the safe daylight window instead of straddling dusk. A floor-level respawn gets an emergency dig-in: unarmed below elevation 55 under threat, the bot digs straight down three blocks and holds in the shaft until the threat passes, instead of dying in the swarm within seconds; reaching elevation 58 cancels the hide. A lone melee mob camping the only exit is handled the opposite way: after 45 seconds without retreat progress, the bot ignores it for ten seconds and sprints past, trading at most one hit for an end to the standoff.

Chapter advances prepare a realm-chat announcement through the normal player chat path, but chat stays off until the bot has actually built its monument: earlier announcements are dropped, not sent, and future lines should be generated from live context rather than canned strings. In the meantime, personality is physical: when the bot spots another player 4–14 blocks away while not fighting, swimming or mining, it stops, faces them and waves its arm three times. Each player gets at most one wave per visit, with a global cooldown between waves, so it reads as a greeting rather than spam.

A respawn starts a fresh three-minute work attempt before the material-stall watchdog can intervene. It does not count as material progress. Routine recovery requires each walking step to have a return passage, while immediate threat evasion may use a one-way retreat. Material stalls also reconsider moving recovery attempts. A loaded unfinished shelter without a door can be removed as the active target after an unproductive approach; its excavation remains recorded and intact. Completed refuges are retained. The builder may then select a local site. Emergency refuge entry requires an entrance within eight horizontal blocks and two vertical blocks. An unarmed player rebuilds equipment before attempting a distant return.

Progress snapshots and event records use buffered JSON writes. Snapshot replacement remains atomic and retains its durability flush. Frame-stage timings report every five seconds so persistence stalls can be distinguished from navigation and rendering cost.

### Sanctuary shelter, attack-first defense and food replenishment

Hillside shelter selection prefers surface-accessible sites with room to expand. Home expansion adapts across vaulted 5×5×3, 4×3×3, 3×3×3 and compact 3×3×2 chamber footprints (centered or laterally shifted) and relocates from bare legacy refuges that cannot fit an interior room. Interior fixtures (inner door, workbench, chest, furnace, torches and bed) adapt to the carved room bounds, placement steps beside the target block before clicking so the player hitbox does not block solid placement, and a timber-and-stone torch-lit entrance portal frames the doorway using confirmed air cells. Cobblestone excavated during expansion upgrades wooden swords and pickaxes to stone.

Defensive retaliation arms against players or neutral actors only after correlated local damage (melee swing/facing cues or unambiguous projectile line-of-sight), persists for 15 seconds while the attacker stays engaged, and feeds directly into survival movement so the client fights back when armed and healthy or retreats when unarmed or low on health. Non-attacking players remain protected. Melee combat ranks weapons by material tier, maintains sword spacing with verified-ground backpedaling and strafing, closes in on solitary ranged mobs when healthy, and allows close-range unarmed knockback when cornered.

Health recovery triggers at 65% health and clears at 90%. Eating runs proactively (including during retreat when injured or below 70% hunger) to keep sprint and natural regeneration active, selects food to match the hunger deficit while saving golden apples for emergencies, and allows rotten flesh or raw chicken only during acute starvation when no safe food is carried. Foraging maintains a carried food buffer of at least four safe items once armed, checks dropped food immediately, hunts unenclosed wild animals (sheep, cows, pigs, chickens and rabbits) with an equipped weapon while excluding player-built structures, and harvests wild ripe sweet berries and melons.

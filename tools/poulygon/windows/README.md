# Windows 7 native client

This build uses Poulygon's Windows OpenGL backend with the shared Cinnabar
world, movement, observer and UI code. It targets 64-bit Windows 7 SP1 and
requires a hardware OpenGL driver with vertex buffer support.

The port is experimental. The ordinary Linux release does not use these
compiler or dependency changes.

## Build

Supply a Poulygon checkout containing the Windows backend as the `engine`
build context. This client revision uses the engine's `platform/windows7` branch
at [0c8796c](https://github.com/Section-9-Workflows/poulygon/commit/0c8796c).
The Dockerfile overrides the workspace's ordinary engine pin with this context:

```sh
git clone --branch platform/windows7 https://github.com/Section-9-Workflows/poulygon.git /path/to/poulygon
git -C /path/to/poulygon checkout 0c8796c
depot build --project "$DEPOT_PROJECT_ID" \
  --platform linux/amd64 \
  --file tools/poulygon/windows/Dockerfile \
  --build-context engine=/path/to/poulygon \
  --target client-artifact --output type=local,dest=dist/windows .
```

The output contains the native client, Bedrock helper and first-run resource
compiler. Rust's `x86_64-win7-windows-gnu` target requires building its standard
library. `RUSTC_BOOTSTRAP` is limited to that build step; no unstable application
features are enabled.

Run `poulygon-realms.exe setup` to prepare the game resources, then `login`
and `list`. Use `select "Realm name"` followed by `observe` to enter a Realm.
`play <address>` connects to a server with manual controls.

The game opens fullscreen at the desktop resolution. WASD moves, the arrow keys look around,
and clicking the window captures relative mouse motion. Alt+Tab releases the
mouse. Number keys 1–9 or the wheel select a hotbar item; left click attacks
the actor under the crosshair. Hold left click on a block to dig. The HUD shows
the selected item and mining progress. Space jumps.
Automatic defense also works in manual mode, selecting a hotbar sword when
available. It targets only known hostiles within reach and clear line of sight.
Players are excluded from proactive attacks. Defensive retaliation can target an
actor after correlated damage and attack cues; that attribution is approximate.
Owned or tamed animals remain protected. Full-auto uses server-confirmed crafting
and limited shelter placement. General inventory screens and custom mining
components remain unfinished. Escape or Alt+F4 exits. Credentials and logs stay
under the current user's Local AppData directory, in `Poulygon\realms`.

Set `POULYGON_MANUAL=1` in the launcher to start `observe` with manual controls.
Set `POULYGON_SURVIVAL=1` with automatic observation to start gathering, crafting
and shelter construction after each join. Manual mode takes precedence.
`Run-Survival.ps1` launches this mode and retries failed sessions, waiting longer
after repeated short failures. It retains recent session logs and prevents idle
system sleep while allowing the display to sleep. Run `Stop-Survival.ps1` or quit
the game normally to stop the loop. It requires a signed-in desktop, an existing
account session and a selected Realm; it does not recover a hung process.
Deaths request respawn automatically, except in hardcore worlds; R also requests
respawn. The server chooses the spawn location. Game sounds use the prepared
sound bank and Windows' default audio output.

F12 writes the rendered frame to `poulygon-frame.ppm` in the working directory.
It reads the OpenGL buffer directly because desktop screenshots can be stale
in fullscreen mode. This capture path has been used to inspect live fullscreen rendering.

An optional `waypoint.json` in `Poulygon\realms` adds a direction arrow and
distance to the HUD. See [local waypoint](../../../docs/poulygon-realms.md#local-waypoint)
for its fields and navigation limits.

## Compatibility sources

`go-win7.patch` is the unchanged Go 1.26 patch from
[XTLS/go-win7 at 9dd0f3f](https://github.com/XTLS/go-win7/blob/9dd0f3fda3ebea6a7a983ce03e95281467d653f0/go-1-26.diff).
It restores the Windows 7 runtime and cryptographic random source. The BSD
license is included in `LICENSE-go-win7`.

`crash-handler-gnu.patch` adapts crash-handler 0.8.1's unhandled CRT parameter
fault to MinGW. After the crash callback, it terminates through Windows with
the invalid-parameter status. It avoids an unavailable `_invoke_watson` symbol.
The crate archive is checked against its Cargo.lock checksum before patching.
This patch has not been validated by deliberately crashing the application.

Windows Store registration is queried only when the OS provides that API.
On Windows 7 the normal account-based license checks remain available.

`windows-link-win7.patch` imports `CoTaskMemFree` through `Ole32.dll` in the
experimental 64-bit build. Windows 7 lacks `combase.dll`; Microsoft documents
[Ole32 as the API provider](https://learn.microsoft.com/windows/win32/api/combaseapi/nf-combaseapi-cotaskmemfree).
The dependency archive is checksum-verified and its licenses travel with the build.


## Development and deployment scope

Read the [native client source map](../../../docs/poulygon-realms.md#native-client-source-map)
for the frame loop, survival behavior and progress history. The Dockerfile is the
source of truth for packaged artifacts and compatibility patches.

A client-only update can replace the executable while preserving account files,
prepared resources and world progress. Changes to the Go helper, dependencies or
resources require the corresponding packaged files too. Stop the supervisor before
replacing running files, retain the previous version, verify the uploaded artifact's
hash, and restart through the interactive desktop launcher. Confirm a fresh session
in the logs. Compilation alone does not establish gameplay correctness.

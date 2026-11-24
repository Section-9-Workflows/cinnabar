# Windows 7 native client

This build uses Poulygon's Windows OpenGL backend with the shared Cinnabar
world, movement, observer and UI code. It targets 64-bit Windows 7 SP1 and
requires a hardware OpenGL driver with vertex buffer support.

The port is experimental. The ordinary Linux release does not use these
compiler or dependency changes.

## Build

Supply a Poulygon checkout containing the Windows backend as the `engine`
build context:

```sh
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

The game opens a fixed-size window. WASD moves, the arrow keys look around,
and clicking the window captures relative mouse motion. Alt+Tab releases the
mouse. Escape or the window's Close button exits. Credentials and logs stay
under the current user's Local AppData directory, in `Poulygon\realms`.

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

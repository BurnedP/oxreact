# Configuration and CLI reference

This page lists every `oxreact.config` option, the `oxreact` commands and their
flags, and the environment variables the CLI and the runtime read. For a
first build, start with [Try it](../README.md#try-it) in the README.

## `oxreact.config.ts`

`oxreact build` and `oxreact dev` look for `oxreact.config.ts`, `.mjs`, `.js` or
`.json` in the app's directory, in that order, or take the file given with
`--config`. Every option is optional; an app with no config builds with the
defaults below. Paths in the config are relative to the app's directory,
except `icon`, `window.icon` and `assets[].file`, which are relative to the
config file.

```ts
// oxreact.config.ts
import { defineConfig } from "@oxreact/cli";

export default defineConfig({
  name: "my-app",
  window: { title: "My App", width: 1280, height: 800 },
  build: { command: "npm run build", distDir: "dist" },
  network: { allow: ["api.example.com"] },
});
```

`defineConfig` checks the object when the file loads and gives you type
completion. A config file may also export a function, sync or async, that
returns the object. Node imports `.ts` files with its built-in type stripping,
so the file may use type annotations but not TypeScript-only syntax such as
`enum`.

### Top level

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `name` | string | `package.json` `name` without its scope, else the directory name | The app's name: the binary's file name (`dist/<name>`, `dist/<name>.app`, `dist\<name>.exe`) and the default window title. Characters other than letters, digits, `.`, `_` and `-` become `-` |
| `icon` | string | | App icon relative to the config file. Use a PNG (at least 512×512 recommended) for all three platforms, or a pre-authored `.icns` (macOS) or `.ico` (Windows) that passes through verbatim. SVG is not supported |
| `crashReports` | boolean | `true` | Save local crash reports for this app. Set to `false` to disable capture |
| `primaryWindowLabel` | string | `"main"` | Label of the initial native window. The Tauri config helper sets this from its `label` option |
| `window` | object | | [The window](#window) |
| `build` | object | | [How the app is built and packed](#build) |
| `distribution` | object | | [App identity and release metadata](#distribution) |
| `shell` | object | | [Desktop integration](#shell) |
| `updater` | object | | [Application updates](#updater) |
| `network` | object | | [What `fetch` and `WebSocket` may reach](#network) |
| `assets` | array | `[]` | [Extra files to pack](#assets) |
| `native` | object | | [Native modules](#native) |
| `preludes` | array | `[]` | [Scripts that run before the app's](#preludes) |

### `window`

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `title` | string | `name` | The window title. The native API's `window.setTitle()` changes it at run time ([Native modules](native-modules.md#call-it-from-the-page)) |
| `width` | number | `1280` | Initial width in CSS pixels |
| `height` | number | `800` | Initial height in CSS pixels |
| `resizable` | boolean | `true` | Whether the user can resize the window |
| `icon` | string | top-level `icon` | Optional PNG override for the runtime window and taskbar icon (packed at `/__oxreact/icon.png`), relative to the config file |

### `build`

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `command` | string | `yarn build` if `yarn.lock` exists, else `npm run build` | The shell command that builds the app for the browser |
| `env` | object | `{}` | Extra environment variables for that command, such as `VITE_*` settings |
| `distDir` | string | `dist/`, else `build/` | The build output to pack, relative to the app |
| `entryHtml` | string | `index.html` | The entry page, relative to `distDir` |
| `includeSourcemaps` | boolean | `false` | Include external `.map` files in a developer-hooks build |
| `developerHooks` | boolean | `false` | Allow test control, debugger attachment, a runtime pack argument, and the `OXREACT_OPEN_EXTERNAL_COMMAND` override in this build |
| `runtime` | string | The runtime from the `@oxreact/cli-<os>-<cpu>` package | An `oxreact-runtime` binary to pack onto instead |
| `out` | string | `dist/<name>` | Where to write the app, relative to the app's directory |

The output on each platform:

- **Linux:** a matching native build writes an AppImage under `dist/installers/` and an executable, `dist/<name>`, with the pack appended to the
  runtime. When `icon` is set, `oxreact build` also writes `dist/<name>.png`
  and `dist/<name>.desktop` (with `StartupWMClass` matching the distribution identifier)
  beside the binary so Wayland and X11 launchers show the icon; the runtime
  also sets the X11 `_NET_WM_ICON` window icon from `/__oxreact/icon.png`.
- **macOS** writes `dist/<name>.app` and, on a matching Mac, a compressed disk
  image under `dist/installers/`. The app contains the runtime in `Contents/MacOS`
  and the pack in `Contents/Resources/app.oxpak`. The installer includes an
  app icon and an Applications link. See the [distribution guide](distribution.md#macos-disk-images).
- **Windows:** a [per-user NSIS installer](distribution.md#windows-per-user-installer) and the runnable, `dist\<name>.exe`, with `RT_ICON` and
  `RT_GROUP_ICON` embedded in its PE resource section when `icon` is set,
  plus the runtime window and taskbar icon from `/__oxreact/icon.png`.

Window icons are configured at build time (`icon` and `window.icon`); changing
the icon dynamically at run time is not supported.

### `distribution`

Set a stable identifier before distributing an app. Build and dev packs carry
the identifier and full version in `/__oxreact/manifest.json` under
`distribution`. The identifier is the macOS bundle ID, the Wayland app ID
and the X11 window class. The window title can change independently.

| Option | Default | Meaning |
| --- | --- | --- |
| `identifier` | `app.oxreact.<normalized-name>` | Dotted app ID of at most 128 ASCII characters. Each label uses letters, digits or hyphens and begins and ends with a letter or digit |
| `version` | `package.json` version, then `1.0.0` | Full SemVer, including any prerelease and build metadata |
| `displayName` | Window title | Name shown in the macOS bundle and Linux desktop entry |
| `publisher` | Name from the package author, when present | Publisher's display name |
| `licenseFile` | None | UTF-8 licence file relative to the config file |
| `categories` | `["Utility"]` | List of desktop category tokens |
| `macOS.buildNumber` | Numeric major, minor and patch of `version` | One to three numeric components for `CFBundleVersion`. The short version always uses the numeric SemVer core |
| `signing.macOS.identity` | Ad-hoc app signature | Developer ID Application identity in the macOS Keychain. Override with `OXREACT_MAC_SIGN_IDENTITY` |
| `signing.macOS.notaryProfile` | Omitted | Keychain profile for `notarytool`. Requires a Developer ID identity. Override with `OXREACT_MAC_NOTARY_PROFILE` |
| `signing.windows.thumbprint` | Unsigned | 40 hexadecimal digits selecting a Windows code-signing certificate. Override with `OXREACT_WINDOWS_SIGN_THUMBPRINT` |
| `signing.windows.timestampUrl` | None | HTTPS RFC 3161 service required when signing. Override with `OXREACT_WINDOWS_TIMESTAMP_URL` |

### `shell`

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `windowState` | boolean | `false` | Persist the normal size, monitor-relative position, maximized and fullscreen state of the primary window and of top-level windows opened with an explicit label. Auto-named `window-N` windows and auxiliary windows are not persisted |

Snapshots are versioned JSON files under the app's data directory, keyed by
the distribution identifier. A window restores onto a visible monitor; if the
saved monitor is gone, the nearest one is used and the window is clamped so it
stays visible. Wayland restores size and state only, never position. Normal
geometry is written after 500 ms without changes and flushed when a window
closes or the app quits. Apps can also call `native.windowState.save()` and
`native.windowState.restore()`; both are absent unless `windowState` is `true`.

### `updater`

Turns on [application updates](updater.md). Without it the app has no
updater.

| Option | Meaning |
| --- | --- |
| `endpoint` | The `https://` URL of the update manifest, without embedded credentials |
| `publicKeys` | One to four public keys, `ml-dsa-65:<base64>`, from `oxreact update keygen`. A release signed by any one is accepted. Keep a backup key offline and list both from the first release |
| `publicKey` | A single key, as a shorthand for a list of one. Give `publicKey` or `publicKeys`, not both |

The endpoint and keys are checked when the config loads and baked into the
pack with the app's identifier and version. An empty list, a repeated key,
more than four keys, or a malformed key is an error. The private key is never
accepted here. See [rotating keys](updater.md#rotating-keys).

### `network`

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `allow` | string[] | `[]` | The hosts and origins `fetch` and `WebSocket` may reach |

Nothing outside the app's own pack is reachable unless it is listed here. An
entry is either:

- a **host**, such as `"api.example.com"` or `"api.example.com:8443"`, which
  allows any scheme the runtime supports (`http`, `https`, `ws`, `wss`) on
  that exact host, and on that port only if one is given; or
- an **origin**, such as `"wss://events.example.com"`, which allows that
  scheme, host and port only.

Matching is exact: `"example.com"` does not allow `sub.example.com`, and there
are no wildcards. In `oxreact dev`, the Vite dev server is always allowed.

### `assets`

Files the app requests at fixed paths that its build doesn't emit, such as a
font a library loads by URL:

```ts
assets: [{ path: "/assets/Inter-Bold.woff2", file: "./fonts/Inter-Bold.woff2" }],
```

| Field | What it is |
| --- | --- |
| `path` | The absolute path the app requests; must start with `/` |
| `file` | The file to read, relative to the config file |

### `native`

Links the app's own Rust into its runtime. See
[Native modules](native-modules.md) for the whole guide.

| Option | Type | Default | What it does |
| --- | --- | --- | --- |
| `crate` | string | | The native module crate's directory, relative to the app's directory. Its library's `modules()` returns `Vec<oxreact_native::Module>` |
| `modules` | string[] | `[]` | The modules the page may call; calls to any other fail |
| `oxreactSource` | string | Verified release source | Override the runtime source with a local checkout, relative to the app or absolute. Takes precedence over `OXREACT_SOURCE_DIR` |
| `features` | string[] | `[]` | Cargo features of the crate to enable |
| `defaultFeatures` | boolean | `true` | Whether the crate's default features stay on |

### `preludes`

Classic scripts that run, in order, before the app's own scripts. Optional
packages such as `@oxreact/tauri` use them to provide globals an app
expects.

| Field | What it is |
| --- | --- |
| `file` | A path relative to the project (`./`, `../`, or absolute), or a path inside an installed package (`@scope/pkg/dist/file.js`) |
| `globals` | Values assigned before the script runs, as `globalThis[name] = value` |

## The `oxreact` CLI

Run it through your project (`npx oxreact ...`) so it finds the installed
runtime. Every command prints its full options with `--help`.

### `oxreact build [dir]`

Runs the app's build, then packs its output into a native app.

| Flag | What it does |
| --- | --- |
| `--config <file>` | Use this config file |
| `--out <path>` | Where to write the app (overrides `build.out`) |
| `--oxpak-out <path>` | Also write the pack as a standalone `.oxpak` |
| `--runtime <path>` | Pack onto this `oxreact-runtime` (or set `OXREACT_RUNTIME_BIN`) |
| `--dist <dir>` | Pack this directory (overrides `build.distDir`) |
| `--no-installer` | Write the runnable only, including for cross-packed Linux executables and macOS bundles |
| `--artifacts-json <file>` | Write the final installer records as JSON, for [`oxreact update sign --from-artifacts`](updater.md#3-build-sign-and-publish-a-release) |
| `--dry-run` | Print the planned installer path, kind, target architectures and macOS signing commands as JSON without running the app build or writing output |
| `--skip-app-build` | Don't run the app's build command; pack what is there |
| `--include-sourcemaps` | Include external `.map` files in a developer-hooks build |
| `--developer-hooks` | Enable developer hooks for this build, such as a harness that drives the executable via `--test-control` |

### `oxreact types [dir]`

Generate `oxreact-native.d.ts` in the app directory for the configured native
crate and enabled modules. Use `--config <file>` to select a config and
`--out <file>` to select an output path relative to the current directory.
`--check` returns a nonzero status if the declarations are missing or stale.
See [Typed commands and events](native-modules.md#typed-commands-and-events).

### `oxreact dev [dir]`

Starts the Vite dev server with `@oxreact/vite-plugin` and opens the app
in a native window, with live reload and React Fast Refresh. Console output
goes to the terminal.

| Flag | What it does |
| --- | --- |
| `--port <n>` | Vite's port; `0` picks a free one (default `5173`) |
| `--host <addr>` | Vite's bind address (default `127.0.0.1`) |
| `--config <file>` | Use this config file |
| `--runtime <path>` | Run this `oxreact-runtime` |
| `--width <n>`, `--height <n>` | Window size in CSS pixels (default: `window.width` and `window.height`) |
| `--work-dir <dir>` | Where to write the dev pack and its files |
| `--prepare-only` | Write the dev pack and stop without opening the window |
| `--test-control <socket>`, `--headless` | Drive the app from a test (see `tests/compat/src/oxreact-driver.mjs`) |

#### Addressing windows in test control

A windowed runtime exposes one test-control endpoint for the app.
`window.list` returns each live window’s `windowId`, label, focus state
and first-presentation flag (`ready`). IDs are decimal strings scoped to
the running process. Pass the ID on the request envelope to address DOM,
input, frames, fullscreen, menus, or close handling. Omitting the ID
addresses the original window, including when another window has focus.
After the original closes, select a surviving ID from `window.list`.

```js
const { windowId } = await driver.request("window.open", { url: "/editor" });
const target = { windowId };
const { value } = await driver.request("dom.eval", { script: "location.pathname" }, target);
await driver.request("frame.screenshot", { path: "editor.png" }, target);
const { closed } = await driver.request("window.requestClose", {}, target);
```

`window.open` returns after first presentation. `window.requestClose`
returns `closed: false` if a close handler vetoes it. To activate a menu
item, use `menu.activate` with its command ID or `menu.select` with a
zero-based index path such as `[0, 1]`. Clipboard calls, the file-dialog
queue, `window.open`, `window.list` and `app.quit` are app-wide. Send
these without a window ID. Headless runs expose only the primary window.

### `oxreact pack <web-dir>`

Packs a built directory without running a build.

| Flag | What it does |
| --- | --- |
| `--out <file>` | Write an `.oxpak` archive |
| `--binary <file>` | Write a standalone app on `--runtime`: the pack appended to it, `<file>.exe` on Windows, or a signed `<file>.app` bundle for a macOS runtime |
| `--runtime <path>` | The runtime for `--binary` |
| `--html <file>` | The entry page (default `<web-dir>/index.html`) |
| `--name <name>` | The app name in the pack's manifest |
| `--native-module <name>` | Enable a native module the runtime provides (repeatable) |
| `--include-sourcemaps` | Include external `.map` files in a developer-hooks build |

### `oxreact update`

Signs and publishes [application updates](updater.md).

| Command | What it does |
| --- | --- |
| `keygen --out <file> [--pub-out <file>] [--force]` | Make an ML-DSA-65 signing key. The private seed is written with mode `0600`, and not inside a project or git work tree without `--force` |
| `archive <app.app> --out <file>` | Make the deterministic `.app.tar.gz` a macOS update ships as, and check that it unpacks |
| `sign --from-artifacts <file> [--key <file>]` | Sign every installer an `oxreact build --artifacts-json` run recorded, making the macOS archive first |
| `sign <file> --app <id> --version <semver> --target <target> [--key <file>] [--out <file>]` | Sign one file by hand. Repeat `--target` for a universal macOS archive |
| `manifest --version <semver> --entry <https-url>=<sig.json> --out <file>` | Merge signed fragments into the manifest. Also `--notes`, `--notes-file` and `--pub-date` |

`sign` reads the private key from `--key` or from `OXREACT_UPDATER_PRIVATE_KEY`,
never from a command-line value.

### `oxreact screenshot <input> --out <png>`

Renders an HTML file, a directory, an `.oxpak` or a packed app headlessly to a
PNG. `--width`, `--height` (default 800×600) and `--dpr` (default 1) set the
viewport, `--timeout` the time limit in seconds (default 30), and
`--gpu-adapter auto|software|hardware` the adapter. `--runtime` (or
`OXREACT_RUNTIME_BIN`) picks the runtime that renders.

### `oxreact inspect --dump-pack <file>`

Lists and validates what is in an `.oxpak`, a packed app or a `document.bin`.
`--json` prints JSON.

## Environment variables

| Variable | Read by | What it does |
| --- | --- | --- |
| `OXREACT_UPDATER_PRIVATE_KEY` | `oxreact update sign` | The ML-DSA-65 private seed (`ml-dsa-65-seed:<base64>`), for CI, instead of `--key` |
| `OXREACT_BIN` | the `@oxreact/cli` package | An `oxreact` binary to run instead of the installed one |
| `OXREACT_RUNTIME_BIN` | `oxreact` | An `oxreact-runtime` to pack onto or run, like `--runtime` |
| `OXREACT_SOURCE_DIR` | `oxreact` | Use a source checkout when `native.oxreactSource` is unset |
| `OXREACT_SOURCE_ARCHIVE` | `oxreact` | Local release tarball to verify against the installed CLI pin and extract into the source cache |
| `OXREACT_RUNTIME_SOURCE_MANIFEST` | `oxreact` | Select the trusted runtime-source descriptor for a standalone CLI. The packaged CLI reads `runtime-source.json` beside its executable |
| `CARGO_NET_OFFLINE=true` | `oxreact`, Cargo | Use a verified cached source or local source input and resolve Cargo dependencies offline. See [offline builds](native-modules.md#source-cache-and-offline-builds) |
| `OXREACT_VITE_PLUGIN` | `oxreact dev` | An `@oxreact/vite-plugin` directory (or its `dev-main.js`) to use instead of the one in `node_modules` |
| `OXREACT_CONSOLE=1` | the runtime | Print `console` output to stderr in a built app (it is always on in `oxreact dev`) |
| `OXREACT_CANVAS_GPU_BUDGET_MB` | the runtime | GPU memory for canvas bitmaps across all windows, in MiB (default 1024 on a discrete GPU, 512 on an integrated one, 256 otherwise). Above it, canvases no recent frame used move to host memory and come back on next use |
| `OXREACT_GPU_MEMBLOCK_MB` | the runtime | Size, 4 to 256 MiB, of the device memory blocks wgpu sub-allocates from (default 4), or `auto` for wgpu's own blocks of 8 growing to 64 MiB. A block stays reserved while anything in it lives, so small blocks hold less memory when a page churns many small canvases |
| `OXREACT_RENDER_TIMING` | the runtime | With `OXREACT_FRAME_TIMELINE`, add a `split` to each timeline frame: render-thread stage times in microseconds (canvas replay, Vello, uploads, window scene, present), canvas work counts, and one entry per replayed canvas. `1` times with CPU clocks. `sync` also waits for the GPU after each canvas raster, window submit and present blit, so `velloGpu`, `windowGpu` and `presentGpu` hold GPU run times; that wait slows every frame, so read only those stages from a `sync` run |
| `OXREACT_PRESENT_MODE` | the runtime | Surface present mode: `fifo` (default), `mailbox` or `immediate`, when the surface offers it |
| `OXREACT_GPU_ADAPTER` | the runtime | Adapter preference: `auto` (default), `hardware`, or `software`. Overridden by `--gpu-adapter` |
| `OXREACT_GPU_BACKEND` | the runtime | Force a graphics backend (`auto`, `vulkan`, `dx12`, `metal`, `gles`, or `none`). Takes precedence over `WGPU_BACKEND` |
| `WGPU_BACKEND` | the runtime | Fallback backend override (`vulkan`, `dx12`, `metal`, `gles`, `gl`) when `OXREACT_GPU_BACKEND` is unset |
| `OXREACT_GPU_LOG=1` | the runtime | Log the selected graphics backend and adapter to stderr even on the primary hardware path (fallback selection is always logged) |

## Graphics backends and fallback

At startup, the runtime tries graphics backends in platform order until one
passes capability checks, creates a device and pipelines, configures the
surface, and presents the first frame cleanly:

- **Windows:** Direct3D 12 (hardware) → Vulkan (hardware) → Direct3D 12 software (WARP)
- **Linux:** Vulkan (hardware) → OpenGL / GLES (hardware, compute-capable) → Vulkan software (lavapipe)
- **macOS:** Metal

Any failure before the first frame presents (adapter enumeration, missing
compute capabilities, device creation, pipeline validation, surface
configuration, or first-frame render/present) falls through to the next
candidate while the window stays hidden. Once a window presents, the active
backend is locked in for the rest of the process.

If no backend can start, the runtime writes a full diagnostic report to stderr
and, in interactive windowed runs, shows a native error dialog with platform
advice, the failed backends, and a button to copy the diagnostic details:

- **macOS and Windows:** native OS alert dialog.
- **Linux:** `zenity`, then `kdialog`, then a CPU-rendered fallback window using system fonts.

Automated runs (`--screenshot`, `--test-control`, `--exit-after-first-frame`)
and Linux sessions without `WAYLAND_DISPLAY` or `DISPLAY` skip the dialog and
exit non-zero immediately. Set `OXREACT_GPU_BACKEND=none` to test the failure
and error-dialog path on a working machine.

## Built apps

- `--third-party-notices` prints the licences of the third-party software in
  the runtime. Ship its output with your app (see
  [Distributing your app](../README.md#distributing-your-app)).
- `localStorage` persists in an `oxreact` folder in the platform's
  per-user data directory, one folder per app name: under
  `~/.local/share` (or `$XDG_DATA_HOME`) on Linux,
  `~/Library/Application Support` on macOS and `%APPDATA%` on Windows.

## Scrollbars

Native documents and Chromium comparisons show scrollbars by default. Classic
bars on Linux and Windows reserve space in the scrollport. macOS follows the
system scrollbar setting, including overlay bars that appear during scrolling
and fade afterward. CSS can set `scrollbar-width`, `scrollbar-color`, and
`scrollbar-gutter: stable` or `stable both-edges`. Overlay bars consume no
gutter. Authored WebKit scrollbar, track, thumb, button and corner rules can
set part dimensions and colors. The track-piece pseudo-element is unsupported.

Set `OXREACT_VISIBLE_SCROLLBARS=0` to reproduce hidden-bar reference captures.
Use the same setting for the runtime and the Chromium comparison process.

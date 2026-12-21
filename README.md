# OSM Sound Demo (Slint)

A native rebuild of [osm-sound-demo](https://github.com/smellman/osm-sound-demo) — the
"dancing buildings" OpenStreetMap visualiser — on Rust, with
[mln-rs](https://github.com/maplibre/mln-rs), MapLibre's renderer in Rust, for the map,
[Slint](https://slint.dev/) for the UI and [rodio](https://github.com/RustAudio/rodio)
for audio. No browser, no Web Audio, no DOM.

Pick a release from the [Otherman Records](https://www.otherman-records.com/) catalogue,
press play, and the buildings around you rise and fall with the music.

## How to run

```bash
cargo run --release
```

No feature has to be named. The map renders through wgpu, which picks Metal, Vulkan or
OpenGL itself; see [Rendering backend](#rendering-backend). The `metal`, `vulkan` and
`opengl` features are still accepted, and do nothing, so the build scripts that pass them
keep working.

Debug builds work but render the map at a few frames per second, so use `--release` for
anything you actually want to look at. The toolchain is pinned by `rust-toolchain.toml`
and rustup will fetch it on first build; mln-rs needs Rust 1.98 or later.

To read the map's tiles from disk rather than from tile.openstreetmap.jp, fetch the
archives first:

```bash
./download-pmtiles.sh                    # planet, takeshima and hoppo into pmtiles/
./download-pmtiles.sh takeshima hoppo    # just these
```

`planet.pmtiles` is about 85 GB. An interrupted download resumes, and an archive that
matches the server's size and date is skipped, so running it again is how to pick up a
newer planet. Without the archives the map reads them from the server, as before.

### Prebuilt binaries

Pushing a `v*` tag builds the app for Linux (x86_64), macOS (Apple silicon) and Windows
(x86_64) and publishes a release with the archives attached; see
`.github/workflows/release.yml`. The binaries are not signed, so macOS refuses a downloaded
one until its quarantine mark is taken off:

```bash
xattr -d com.apple.quarantine osm-sound-demo-slint
```

### Prerequisites

mln-rs is Rust, compiled from source with the rest of the app, so there is no native
artifact to download and no C++ toolchain to set up. A clean release build takes a few
minutes. What is still needed is the system libraries the Rust crates link against. On
Debian and Raspberry Pi OS:

```bash
sudo apt install libfontconfig-dev libasound2-dev libudev-dev libssl-dev
```

| Package | Wanted by |
| --- | --- |
| `libfontconfig-dev` | Slint, to find the fonts it draws the UI text with |
| `libasound2-dev` | ALSA, which `rodio` plays through |
| `libudev-dev` | `gilrs`, to enumerate gamepads |
| `libssl-dev` | OpenSSL, pulled in through `ureq`'s `native-tls` |

That is the list a Raspberry Pi OS image needed in practice with the earlier
maplibre-native-ffi build. It has not been checked again since the move to mln-rs.

### iOS

The app builds for iOS following Slint's
[iOS guide](https://docs.slint.dev/latest/docs/slint/guide/platforms/mobile/ios/). The
simulator needs nothing beyond the target:

```bash
cargo build --release --target=aarch64-apple-ios-sim
```

The device builds the same way, with `--target=aarch64-apple-ios`; mln-rs is compiled for
whichever triple is being built.

The window is drawn with Skia over wgpu's Metal backend, so the map's frames are shared
with it rather than read back — see [Shared frames](#shared-frames). Playing a
track, the window showed:

| Device | fps |
| --- | --- |
| iPad Pro (12.9-inch, 6th generation) | 280.2 (269–287), averaged over 20 s |
| iPad mini (6th generation) | about 200, read off the status line |

The displays run at 120 Hz and 60 Hz, so these count frames the window drew rather than
ones that reached the screen. Before the app set its own tile LOD (see
[Tile prefetching](#tile-prefetching)), the iPad Pro showed about 124 fps.

The deployment target, iOS 15.0, comes from `.cargo/config.toml` and has to match
`deploymentTarget` in `project.yml`: Xcode 27 refuses anything below 15.0 for the app.

Built with the iOS 27 SDK, an app has to adopt the scene life cycle or UIKit stops it at
launch. `project.yml` declares a single scene with no delegate, which is all it takes:
winit 0.30 has no scene support, but its window still shows.

`project.yml` and `build_for_ios_with_cargo.bash` drive the app bundle, following the same
guide. `xcodegen generate` writes the Xcode project and the `Info.plist`; the script picks
the triple from what Xcode is building.

To put it on a device, with the device connected and `DEVELOPMENT_TEAM` in `project.yml`
set to yours:

```bash
xcodegen generate
xcrun devicectl list devices            # take the identifier of the one you want
xcodebuild -project "OpenStreetMap Sound Demo.xcodeproj" -scheme OSMSoundDemo \
  -configuration Release -destination 'id=<device>' \
  -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
  -derivedDataPath build/ios build
xcrun devicectl device install app --device <device> \
  build/ios/Build/Products/Release-iphoneos/OSMSoundDemo.app
xcrun devicectl device process launch --device <device> org.smellman.OSMSoundDemo
```

Both provisioning flags matter: the first lets Xcode create the profile, and without the
second a device that is not already in the developer account is refused rather than
registered. On a free personal team the installed app stops launching after seven days,
and building again is what renews it.

Touch drives the map, and the keyboard bindings need a hardware keyboard. Links open in
Safari through `UIApplication` rather than `open`, and VJ mode works because
`NSMicrophoneUsageDescription` is in the generated `Info.plist` — without it iOS kills the
app the moment it starts listening.

Gamepads work through the fork `Cargo.toml` points at. Released gilrs has no iOS backend —
it falls through to a stub, so `Gilrs::new` reports `NotImplemented` and no pad is ever
seen — and its macOS backend cannot cover iOS because that one reads IOKit HID, which iOS
does not expose. The fork adds a backend on GameController.framework instead, pending
[the merge request](https://gitlab.com/smellman/gilrs/-/merge_requests).

### Android

One script does the whole thing:

```bash
./build_for_android.sh                 # arm64-v8a, what a phone runs
ABI=x86_64 ./build_for_android.sh      # what an emulator on an Intel host wants
adb install -r target/release/apk/OSMSoundDemo.apk
```

It needs the Android SDK and NDK, plus `cargo-apk`; it checks for each and says what is
missing rather than failing deep inside a build. Set `ANDROID_HOME` if the SDK is not at
`~/Library/Android/sdk` — note that is the directory holding `platform-tools` and `ndk`,
one below the `~/Library/Android` Android Studio shows.

The map renders through wgpu, which picks the graphics API on the device. Slint does not
draw the window with wgpu here, so each frame is read back. On a Pixel 7, playing a track,
the status line read about 24 fps (23–28 over seven readings), where maplibre-native-ffi on
Vulkan showed 23. Reading frames back is what holds it there: on Linux the same read-back
path came to 45 fps against 125 shared — see [Shared frames](#shared-frames).

`min_sdk_version` is 26 because cpal plays through AAudio and `libaaudio.so` first appears
in that sysroot. The APK is signed with a development key the script generates into
`build/`; it is not a release signature and `build/` is ignored by git.

The app is a `cdylib` here rather than a binary — an android-activity app has no `main`, the
platform loads a shared library and calls `android_main` — which is why `src/lib.rs` holds
everything and `src/main.rs` is a thin desktop wrapper.

Two things differ from the other platforms at runtime. **mln-rs makes its requests through
Java's `HttpURLConnection`**, so it does nothing until `android_main` has handed it the JVM
and the activity with `storage::android::init`; without that the style never loads and the
map stays black. **The system bar insets are measured here too**, from the activity's
content rect, because Slint reads them through a Java helper that `cargo-apk`, which
compiles no Java, cannot put in the APK.

Gamepads do not work: `gilrs` has no Android backend, as it had none for iOS.

### Environment

| Variable | Effect |
| --- | --- |
| `MAPLIBRE_STYLE_URL` | Load this style URL instead of the bundled `style/style.json` |
| `MAPLIBRE_FLY_MS` | Fly-to duration in ms (default: 1.5–6 s, scaled by distance) |
| `OSM_SOUND_DEMO_WINDOWED` | Set to open in a window rather than full screen |
| `OSM_SOUND_DEMO_HOME` | `lon,lat` for Locate Me, answering without the network. Longitude first, as MapLibre and GeoJSON order a position |
| `OSM_SOUND_DEMO_INPUT` | VJ mode's input device, matched on a substring of its name |
| `OSM_SOUND_DEMO_MUSIC` | The directory Local Music reads, instead of `~/Music`. On macOS Local Music is off unless this is set |
| `OSM_SOUND_DEMO_TILE_LOD` | The map's `lod_zoom_tolerance`, in place of the app's 0; `default` draws every tile at the camera's zoom. To A/B what the LOD buys — see [Frame rate](#frame-rate) |
| `OSM_SOUND_DEMO_PREFETCH` | Override the map's `prefetch_zoom_delta`; `0` turns prefetching off. Unset by default — see [Tile prefetching](#tile-prefetching) |
| `OSM_SOUND_DEMO_FPS` | Print `shown` and `rendered` frame rates to stderr every second. A gap between them means frames are being dropped at the channel; no gap means the render thread is the limit |
| `OSM_SOUND_DEMO_RENDERER_TESTS` | Run the opt-in renderer tests, which need a GPU and the network |
| `OSM_SOUND_DEMO_RENDER_SIZE` | Size the renderer probes measure at, `<width>x<height>` (default 960x640) |
| `OSM_SOUND_DEMO_READBACK` | macOS, iOS and Linux: read frames back instead of sharing them with the window, to compare — see [Shared frames](#shared-frames) |
| `OSM_SOUND_DEMO_RENDER_SCALE` | Render the map at this fraction of its on-screen size and let Slint scale it up (default 1.0, floor 0.25). The single biggest thing you can trade for frame rate — see [Frame rate](#frame-rate) |

## Controls

The window opens **full screen**: this is something to stand in front of and drive from a
gamepad, not a window to keep alongside other work. A full-screen window has no title bar,
so **Escape** leaves full screen, **F** toggles it, and **Q** quits.

The four face-button effects are on the keyboard as well, as a diamond under the right
hand that matches the one on the pad rather than the buttons' letters:

```
      I          Y — switch the colouring
    J   L        X — switch how finely the skyline is cut  /  B — the orbit
      K          A — the drop
```

The shape is what carries over, so a hand that knows the pad knows these. Both routes go
through one mapping — `the_keyboard_and_the_pad_agree_on_the_face_buttons` checks the keys
against the pad's own bindings rather than against a second copy of the answer.

Q, Cmd+Q and the close button all shut down the same way: playback stops, any download
still in flight is abandoned, and the render thread is waited for so the map closes its
tile cache properly rather than being cut off mid-write.

### Mouse

| | |
| --- | --- |
| Drag | Pan |
| Scroll | Zoom |
| Double-click | Zoom in |
| Escape / F | Leave full screen / toggle it |
| Q | Quit |
| I / J / K / L | The pad's Y / X / A / B, laid out as they sit on the pad |
| Fly To | Fly to one of twelve cities |
| Locate Me | Fly to where this machine appears to be |
| VJ Mode | Follow an input device instead of a track |
| ◀◀ / ▶ / ▶▶ | Previous track, play & stop, next track |
| Vol | Output volume |
| Wave | Wave mode on or off — see [the effects](#the-effects) |
| Release dropdown | Load a release; the first one loads on startup |
| Go To Release | Open the release page in your browser |

### Gamepad

Plug in a controller and it is picked up automatically — its name appears in the status
line. Anything the pad does, the mouse can still do.

| | |
| --- | --- |
| Start | Play |
| Select | Stop |
| A | The drop — see [the effects](#the-effects) |
| B | The orbit |
| Y | Switch how the skyline is coloured — see [the effects](#the-effects) |
| X | Switch how finely the skyline is cut, 16 slices or 64 |
| R3 (right stick pressed in) | Wave mode on or off |
| L1 / R1 | Fly to the previous / next city (the dropdown follows) |
| L2 / R2 | Volume down / up (the slider follows) |
| Left stick | Pan |
| Right stick, left/right | Turn |
| Right stick, up/down | Zoom |
| D-pad left / right | Previous / next track |
| D-pad up / down | Previous / next release |

> **The layout above is an Xbox controller's.** gilrs maps whatever is plugged in onto that
> layout through the SDL_GameControllerDB mappings, so the *positions* are what is fixed,
> not the printed letters. On a Nintendo-style pad, A and B are physically swapped, so the
> drop sits under the button marked B. Pads without an entry in the mapping database may
> land buttons somewhere else entirely.

Panning, turning and zooming all cancel a fly-to in progress, so the pad always wins over
the animation. Reaching for the volume does not.

## How it works

```
Otherman Records API ──► release list & tracklist          (ureq, background threads)
MP3 from archive.org ──► StreamingRead ──► rodio Decoder ──► device
                         (still arriving)          └──► Tap ──► FFT ──► 16 band levels
                                                                        │
                            camera bearing + band heights/hues ◄────────┘
                                              │
                            render thread ──► mln-rs (continuous) ──► wgpu texture ──► Slint Image
```

- `src/audio.rs` — playback plus the spectrum analysis. A `Tap` source sits between the
  decoder and the device, copying every frame into a ring buffer; the UI thread runs a
  2048-point FFT over it and folds the result into 16 logarithmic bands, dB-scaled over
  −90..−10 dB like the web demo's `AnalyserNode`. See [The bands](#the-bands) for why they
  are logarithmic and why the window is that size.
- `src/map/renderer.rs` — the map, and the file that drives mln-rs. Sixty-four
  `fill-extrusion` layers split buildings into height slices; how many are shown is what X
  switches, and each shown layer drives its own extrusion height and colour.
- `src/otherman.rs` — the release API client. The native build talks to
  otherman-records.com and archive.org directly; the web demo needed a CORS proxy.
- `src/stream.rs` — tracks are streamed, not downloaded first. rodio's decoder needs
  `Read + Seek`, so `StreamingRead` keeps what has arrived in memory and blocks a read
  that runs past the write head. Playback opens on a 256 KB prebuffer: measured against a
  6.8 MB track, that is 2.5 s to first sound instead of waiting for the lot.
- `src/gamepad.rs` — controller input. [gilrs](https://gitlab.com/gilrs-project/gilrs)
  carries the SDL_GameControllerDB mappings, so `Button::Start` really is Start on
  whatever pad is plugged in. Reading raw HID instead would give button *indices* that
  only line up on XInput-style controllers.
- `ui/app.slint` — the window. `ui/map-view.slint` holds `MapView` and `MapAdapter`: the
  frame the renderer draws into and the pointer input that drives it. They started as the
  reusable components from
  [maplibre-native-slint](https://github.com/maplibre/maplibre-native-slint) and were
  trimmed to what this app uses when the map moved to the FFI binding, and then to
  mln-rs — that project's contract is meant to be filled by its own C++ backend, so there
  was nothing left to track.

### Window renderer

On macOS and Linux the window is drawn with Slint's `femtovg-wgpu` renderer: FemtoVG
drawing through wgpu — Metal on macOS, Vulkan on Linux — rather than through OpenGL, as it
does by default. That lets the map's frames be shared with the window; see
[Shared frames](#shared-frames). On macOS OpenGL also holds a 120 Hz display to 60: on an
M2 Pro's built-in display, full screen and playing, FemtoVG on OpenGL showed 61–65 fps
while the render thread finished 74–75. `SLINT_BACKEND=winit-femtovg` puts OpenGL back to
compare.

Both used Slint's Skia renderer before. On macOS the two are as fast as each other: full
screen on the built-in display of a MacBook Pro, playing a track from Otherman, two runs of
20 s each averaged 172.8 and 199.4 fps with Skia and 189.5 and 173.6 with `femtovg-wgpu`.

iOS stays on Skia, through wgpu's Metal backend: Slint builds Skia in there whatever is
asked for. Android is drawn with Skia too, the only renderer Slint has for it. Windows
keeps Slint's default, FemtoVG on OpenGL.

### Shared frames

On macOS, iOS and Linux the map's frames are not read back at all. Slint draws the window
through wgpu, mln-rs renders through wgpu as well, and so the map is handed the window's
own device: it renders into a ring of five `wgpu::Texture`s made on that device, and each
frame goes to Slint as a `slint::Image` as it is. There is nothing to export, import or
copy, and no second device. The code is in `src/map/shared.rs` and `src/map/renderer.rs`.

Until Slint has set the window's device up, and wherever the window is not drawn with wgpu
(Android, Windows, or `OSM_SOUND_DEMO_READBACK=1`), the map renders on a wgpu device of
its own and each frame is read back instead.

On the built-in display of a MacBook Pro (1512x949 points at 2x, 120 Hz), full screen,
playing a track from Otherman, the frame rate the window showed, averaged over 20 s:

| Build | fps |
| --- | --- |
| maplibre-native-ffi on Metal, frames shared (`main` before the move) | 100.7 (93–108) |
| mln-rs, waiting for the GPU after each frame | 60.7 (53–65) |
| mln-rs, frames ordered on the queue, mln-rs's default tile LOD | 100.8 (89–109) |
| mln-rs, as above with the app's tile LOD (now) | 202.2 (174–214), 193.0 (151–212) |

The display runs at 120 Hz, so above that these count frames the window drew rather than
ones that reached the screen. The last row is the `lod_zoom_tolerance` of 0 described in
[Tile prefetching](#tile-prefetching).

Some details that cost time to find:

- **Slint's device has to be asked for more.** Slint asks wgpu for WebGL2's limits by
  default, which allow no storage buffers in a vertex shader, and the map's shaders use
  them: the first frame failed wgpu's validation. `map_device_settings` in `src/app.rs`
  asks for WebGPU's own default limits instead, which is what mln-rs asks for when it makes
  a device of its own.
- **No waiting for the GPU.** Slint submits to the very queue the map does, so a frame is
  drawn before the window samples it without the map waiting for the GPU after each frame.
  Waiting cost the difference between the two mln-rs rows above.
- **A shown frame stays acquired.** The map never draws into a texture whose frame is
  acquired, so the UI holds each frame until the GPU has finished every draw that sampled
  it, through `Queue::on_submitted_work_done` registered after each draw. That callback
  only runs when the device is polled, which the UI does when it draws — and with every
  texture of the ring held, it may be waiting on the map to draw. So the render thread
  polls the device as well while it waits for a texture to come back.
- **The map stays off the device while the window resizes.** wgpu waits for the device to
  go idle before it reconfigures a surface, and fails if another thread submits work
  meanwhile — which, sharing the device, the map does all the time. Slint then panics. On
  winit's `Resized` and `ScaleFactorChanged` the map is paused, waiting out a frame it has
  under way, and resumes once Slint has drawn the window at its new size.
- **A resize gets a new ring.** A ring's textures have a fixed size, and the map takes new
  ones only when none of the old is acquired. The UI's are given up rather than waited
  for: the map never draws into a replaced texture again, and the window keeps its own
  reference to the one on screen.

On Linux the window's device is Vulkan. On an AMD Barcelo integrated GPU (RADV) under
Hyprland, full screen at 1920x1200 on AC power, playing a track from Otherman, the frame
rate the window showed, averaged over 20 s, when Skia still drew the window:

| Build | fps |
| --- | --- |
| maplibre-native-ffi on Vulkan, frames shared (`main` before the move) | 57.5 (55–61), 58.1 (56–61) |
| mln-rs, frames shared | 125.4 (109–140) |
| mln-rs, frames read back (`OSM_SOUND_DEMO_READBACK=1`) | 44.6 (39–49) |

Counted from a few seconds after pressing ▶. The display runs at 60 Hz, and the FFI build
stops there; mln-rs's frames are counted as the window draws them, above what reaches the
screen. With mln-rs's default tile LOD the shared frames came to about 40 fps and the
read-back ones to 22; see [Tile prefetching](#tile-prefetching) for the setting.

### Rendering backend

The map is [mln-rs](https://github.com/maplibre/mln-rs), the Rust port of MapLibre Native,
built with only its `webgpu` backend. wgpu picks the graphics API — Metal on Apple
platforms, Vulkan or OpenGL elsewhere — so the app names none, and the map can render on
the device the window is drawn with. mln-rs also has native Metal, Vulkan, OpenGL and
D3D12 backends; they are left out because a frame from them would have to cross to the
window's wgpu device, which is what the code before this did.

The app used [maplibre-native-ffi](https://github.com/maplibre/maplibre-native-ffi)'s Rust
binding before. That project now builds its C library from mln-rs itself and has dropped
the Rust binding, so the map moved to mln-rs directly. The FFI build named its backend with
a feature, created the graphics device itself, and drove the map through render sessions
and futures; mln-rs drives a map with plain calls on the thread that owns it.

The map runs in continuous mode on a thread of its own (see
[Differences from the web demo](#differences-from-the-web-demo)). The render thread sleeps
on an inbox that the UI's commands, the map's wakes and frames coming back all arrive in.
Each pass it lets the map take in what has happened — the style loading, which is when the
band layers can be added, or a flight landing — and calls `Map::render`, which draws when
the map has changed or a command asked for a frame.

### Frame rate

What costs this demo its frame rate is measurable with `report_playing_frame_rate` (see
the environment table above for how to run it). Numbers are release builds on an AMD
RENOIR integrated GPU.

The numbers in this section were measured with the maplibre-native-ffi build, before the
move to mln-rs; the reasoning behind each choice still holds, but the numbers have not been
taken again.

Almost all of a frame is the map drawing on the GPU. Sending the camera and the
band updates costs microseconds, and the readback and copy for Slint about 6 ms at
960x640 — what a background-only style costs end to end.

**The tile LOD.** MapLibre Native's default was to draw every visible tile at the camera's
zoom. At a pitch of 70° that fills the ground with z16 tiles right up to the horizon,
where they are too small to read and show as noise; on OpenGL at 960x640 a frame took
31 ms at 70° against 10 ms at 45°. Drawing coarser tiles further away fixes that, and the
foreground is identical either way — only the horizon changes, and reads better for it. The
FFI build asked for it with `TileLodMode::Distance`; on mln-rs it is `lod_zoom_tolerance`,
which the app sets to 0 (see below). `OSM_SOUND_DEMO_TILE_LOD=default` raises the tolerance
so far that every tile stays at the camera's zoom, for comparison. Camera + 16 bands, with
the FFI:

| Render size | `opengl` default | `opengl` distance | `vulkan` default | `vulkan` distance |
| --- | --- | --- | --- | --- |
| 1920x1200 | 15.5 fps | **30.3 fps** | 14.9 fps | **23.0 fps** |
| 1440x900 | 21.9 fps | **42.4 fps** | 12.9 fps | **29.1 fps** |
| 1280x800 | 23.9 fps | **56.4 fps** | 13.9 fps | **30.2 fps** |
| 960x600 | 20.0 fps | **48.6 fps** | 15.8 fps | **40.4 fps** |

One run each, and runs vary — 960x600 coming out below 1280x800 on OpenGL is that noise,
and a Vulkan run at 1920x1200 once gave 32 fps where two repeats gave 23 — so read the
columns against each other rather than the cells exactly. The machine's power state was
not recorded for these runs either, and on that machine Vulkan on battery once ran at a
third of its speed on AC, so the Vulkan columns in particular describe one state of the
machine, not Vulkan in general.

**The pixels.** Everything the map does scales with the area it covers, so after the LOD
the render size is the next thing to trade. `OSM_SOUND_DEMO_RENDER_SCALE` buys frame rate
at the cost of a soft, upscaled map.

**The buildings.** With no band layers at all a frame at 960x640 on OpenGL took 17 ms
(default LOD); the first fill-extrusion layer adds about 10 ms and each further visible one
about 0.3 ms. Drawing them at opacity 1.0 rather than 0.6 saved another 7 ms, since a
translucent extrusion is drawn in two passes, but the see-through look is the web demo's
and is kept.

`OSM_SOUND_DEMO_RENDER_SCALE` is 1.0 by default: a Mac on Metal does not need it, and
nobody should have the map go blurry without asking.

**The band layers — under the old bindings.** Rewriting one made MapLibre Native re-run
tile layout for the building source, and what mattered was whether a pass touched the
layer set at all, not how many layers it touched: rewriting one band per pass and
rewriting all sixteen measured the same, 8.3 fps against 8.1. Holding the bands to one
batch per 150 ms took 1920x1200 from 7.0 fps to 9.8, and 1280x800 to 20.4.

None of that applies now. `set_style_layer_property` does not touch the layer set, so the bands
update every frame and the interval knob is gone. The numbers are kept here because they
are why the app moved to the FFI binding.

Things that turned out not to be the problem with the FFI build: turning
MapLibre Native's run loop more times per pass (worse — 21 fps at one turn, 6 at eight,
3 at thirty-two), and dropping frames at the render-thread channel (never happened;
`OSM_SOUND_DEMO_FPS` shows `shown` and `rendered` matching).


### Tile prefetching

`prefetch_zoom_delta` is how many zoom levels below the current one the map also loads
tiles for, so there is something coarse to draw over ground whose own tile has not
arrived. It only fires while the map is moving.

The app does not set it. That is a measured decision rather than an oversight: with the
FFI build, MapLibre Native's default of 4 beat both alternatives. `report_prefetch_effect`
jumps between six cities with a cleared cache and reads how much of the frame is not flat
background after 1.2 s at each, which is what prefetching is supposed to improve:

| `OSM_SOUND_DEMO_PREFETCH` | filled | fps |
| --- | --- | --- |
| 0 (off) | 42.8%, 34.9%, 50.4% | 320, 374, 282 |
| unset (MapLibre Native's 4) | 51.2%, 52.6%, 52.6% | 283, 239, 248 |
| 8 | 21.5% | 1199 |

Three runs each at 1280x800 on Metal. The default is not only better but steady, where
turning prefetching off swings between 35% and 50% depending on which tiles happen to
arrive first. The higher frame rate at `0` and `8` is not a win — it is the map drawing
less, and at `8` drawing almost nothing: asking for zoom-8 tiles under a zoom-16 camera
floods the connection and starves the tiles actually being looked at. mln-rs's default has
not been measured against these.

`set_tile_options` also carries the LOD controls, `lod_zoom_tolerance` and
`lod_zoom_shift`. The tolerance is how many zoom levels a tile may be from the one its size
on screen calls for before the map loads it at another. mln-rs's default, 2.5, keeps tiles
at the camera's zoom far towards the horizon, which at this app's pitch puts buildings up to
the horizon and costs most of the frame rate; the app sets 0, so tiles get coarser with
distance as they did with the FFI's distance LOD, and the buildings stop short of the
horizon. On an AMD Barcelo integrated GPU, full screen at 1920x1200 and playing, the window
showed, averaged over 20 s:

| `lod_zoom_tolerance` | fps |
| --- | --- |
| 2.5 (mln-rs's default) | 39.5 |
| 1 | 99.7 |
| 0.5 | 116.7 |
| 0 (the app's) | 124.1, 123.4 |

The display runs at 60 Hz, so above 60 these count frames the window drew rather than ones
that reached the screen. On a MacBook Pro's built-in display the same change took the
window from about 100 fps to about 200; see [Shared frames](#shared-frames).
`lod_zoom_shift` is left at mln-rs's default.


### Tile cache

mln-rs caches what it fetches in a SQLite database in the system's temporary directory,
`osm-sound-demo-slint-tiles.sqlite`. An archive read over the network is cached as byte
ranges of its URL. tile.openstreetmap.jp replaces its archives every week under the same
URLs, and every offset in the new one means something else. The server sends no lifetime,
so a stale range is still used while it is revalidated, and a cache filled before the
update ends up holding parts of both archives. On an iPad mini, the header of
`planet.pmtiles` came from one week's archive and its directories from the next, and the
map drew nothing.

So before the map opens the cache, the app asks the server for each remote archive's ETag
and clears the cache when one has changed since it was filled. The ETags are kept beside
the cache, in `osm-sound-demo-slint-tiles.versions.json`, and a cache without that file is
cleared as well. Offline, the check gives up after 3 seconds and the cache stays. The
check is skipped for a style from `MAPLIBRE_STYLE_URL`. **Clear Map Cache** in the About
panel clears it by hand and reloads the map. Clearing deletes only the cache's own files;
the archives under `pmtiles/` are read in place, never cached, and never deleted. The code
is in `src/map/cache.rs`.

### Differences from the web demo

Some of these are deliberate, some are limits of the current Rust bindings.

- **Rendering runs on its own thread.** mln-rs lays out tiles and draws on the thread that
  calls it, which is milliseconds a frame that do not belong in a Slint callback. The UI
  thread only posts camera and band updates and picks up finished frames.
- **Fly-to is the map's own.** `Fly To` hands the camera over with a
  `CameraUpdateMode::Fly` camera update and follows along until the map reports that the
  command has ended; the map picks
  the duration from the distance, as the web demo's `flyTo` did, unless `MAPLIBRE_FLY_MS`
  says otherwise. Anything that moves the camera — a drag, the sticks, an effect — cancels
  the flight. As in the web demo, the building animation pauses during a fly.
- **No "hash"**: the web demo kept the camera in the URL, which a native binary has no use
  for.
- **Pitch opens at 70°**, as the web demo did, and goes to 85°. The map clamps at
  60° unless `BoundOptions::max_pitch` is raised first — asking for more without that
  silently gives 60 back.
- **Vector tiles come from `planet.pmtiles`**, as in the web demo. The style is
  tile.openstreetmap.jp's toner-ja, bundled as `style/style.json` with its three sources —
  `openmaptiles`, `takeshima` and `hoppo` — pointed at `pmtiles://asset://pmtiles/*.pmtiles`.
  mln-rs reads PMTiles itself, so there is no protocol to register as the web
  demo had to. `asset://` is the way to write a relative path here: the style is handed over
  as JSON, so nothing resolves a URL against its location, and `file://` takes what follows
  it as a path from the working directory. `asset://` resolves against the context's asset
  path, which the desktop build sets to this project. An archive that is not there — not
  downloaded yet, or on Android and iOS, where the asset path is not this project — is read
  from `https://tile.openstreetmap.jp/static/` instead; the check runs on every style load.
- **Glyphs and the sprite are compiled in.** `style/fonts` (`migu1c-regular` and
  `migu2m-regular`) and `style/sprites` are copied from
  [osmfj/tileserver-gl-site](https://github.com/osmfj/tileserver-gl-site), which is what
  tile.openstreetmap.jp serves them from. The style still names that server, and
  `src/map/bundled.rs` answers those URLs from the copies before they reach the network, so
  anything not bundled — or a style from `MAPLIBRE_STYLE_URL` — is fetched as before. The
  city and primary-road labels asked for Nunito and Noto Sans; the repository has no Nunito
  (the server substitutes another font) and Noto Sans is about 35 MB a weight, so both use
  `migu1c-regular` here. Migu is under the IPA Font License Agreement v1.0; the license
  texts are in `style/fonts/licenses`, described in `style/fonts/LICENSE.md`, and have to go
  with any build that is handed out.
- **Locate Me asks a service, not the OS.** The web demo asked the browser, which asks the
  OS; CoreLocation on macOS would mean shipping an app bundle with a usage description. So
  the button looks the machine up by its public address instead — **pressing it sends that
  address to `ipinfo.io`**, and the answer is accurate to about a city. Setting
  `OSM_SOUND_DEMO_HOME=lon,lat` answers from that instead and never touches the network,
  which is what to use at a venue or offline. Longitude first, as MapLibre and GeoJSON
  order a position — `139.7672,35.6807` is Tokyo, not the other way round. A pair is
  refused when its second number cannot be a latitude, which catches the Google Maps order
  for most of the world but not all of it: `-1.2798,36.8166` is Nairobi written backwards
  and every number in it is in range, so it is accepted and lands in open water off Spain.
  Check the status line after pressing the button.
- **No QR code.** It pointed at the web version; About links to the source instead.

### VJ mode

The map can follow what an input device hears rather than a track, so it reacts to a live
mix. The web demo did this with `getUserMedia`; here a thread pulls
[rodio's](https://github.com/RustAudio/rodio) `Microphone` and pushes it through the same
tap the tracks go through, into the same analyser — so bands, light and effects are
unchanged. Nothing is played back: the sound is already coming out of whatever is being
mixed.

Route the sound into an input first, then pick it with `OSM_SOUND_DEMO_INPUT`:

- **macOS**: [Loopback.app](https://rogueamoeba.com/loopback/), or BlackHole
- **Linux**: Helvum with PipeWire

A plain microphone works too, and reacts to the room. Turning VJ mode on stops any track,
since both would be feeding the same analyser.

On macOS the input is behind the microphone permission, and a binary started from a
terminal inherits that terminal's grant. Without it the device opens and delivers silence
rather than failing, so a flat skyline with a device named in the status line means the
permission, not the routing.

### Local Music

The **Local Music** button switches from Otherman's catalogue to the albums under
`~/Music` (or `OSM_SOUND_DEMO_MUSIC`): the release dropdown lists albums, the dropdown
beside it the album's tracks, and Go To Release becomes Open Folder. Picking a track plays
it; the transport, auto-advance and the D-pad work as they do for releases. Switching back
stops what is playing, and each side keeps the release or album it had.

The directory is scanned in the background at startup, and the button only appears once it
has found something to play. `src/library.rs` reads FLAC, MP3 and AAC tags with
[lofty](https://github.com/Serial-ATA/lofty-rs) — headers only, which put 1215 FLAC files
into 98 albums in about 30 ms here — and groups tracks by album artist (or artist) and
album, falling back to the directory for untagged files. Tracks sort by disc, track number
and file name.

Playback is the same rodio player and tap as a streamed track, reading the file directly,
so the skyline follows a local track exactly as it follows a stream. That is also why this
does not go through mpd, which was the other option: mpd plays to its own output, past the
analyser, and getting its samples back means configuring a FIFO output (or running VJ mode
off a monitor input) on top of setting up mpd and its database.

It is for Linux. The phones have no music directory to list, and macOS's `~/Music` is
Music.app's library — its own database and layout — so there it stays off unless
`OSM_SOUND_DEMO_MUSIC` names a plain directory of FLAC, MP3 or AAC files. AAC is read from
`.m4a` or `.aac` files, as AAC-LC: Bandcamp's AAC downloads are MP4 files under either
name. ALAC is not decoded.

### The effects

**A — the drop.** Two seconds built out of one decaying envelope (`(1 - t)³`, so it lands
hard and settles) driving four things at once: the camera pulls back two and a half zoom
levels, the pitch flattens by 30°, the bearing whips 220° out and back, and the skyline
shoots up 40% taller with its hue racing ten times faster.

**B — the orbit.** Three seconds of a full 360° turn on a smoothstep, with a gentle push in
at the midpoint and the hue running two and a half times faster. Deliberately the opposite
of the drop: a sweep rather than an impact.

Both are transient offsets (`CameraBoost`) kept separate from the camera the user controls,
so an effect can never strand the map somewhere once it decays. Both fire whether or not a
track is playing, and they simply add if you hit them together.

**Y — the colouring.** Not an effect but a switch between two of them.

*Lit*, the default, is the web demo's: one light over the whole scene, its colour and
intensity following the mean band level, over flat grey buildings.

*By height* gives each of the sixteen bands a colour of its own, so the skyline reads as a
gradient from the low buildings up to the towers. The hues are spread evenly around the
wheel from a starting point that differs every time — evenly rather than sixteen
independent draws, because independent draws clump and two neighbouring bands landing on
the same colour is exactly what this is meant to tell apart.

It also swaps the music's light for a steady white one at intensity 0.5, and that is not
cosmetic. With no light at all a scene is lit flatly from every direction: two buildings
side by side in one height band come out as a single solid block and the skyline loses its
shape. A light puts a different value on each face, which is what a boundary is. White,
because the light's colour multiplies into the buildings' — measured over the palette at
480x360:

| light | distinct shades | frame still coloured |
| --- | --- | --- |
| none | 281 | 84% |
| white, intensity 0.3 | 560 | 84% |
| white, intensity 0.5 | 682 | 84% |
| white, intensity 0.7 | 742 | 81% |
| white, intensity 1.0 | 631 | 41% |

0.5 is where the shading has arrived and the colour has not started to wash out.

Switching costs sixteen `fill-extrusion-color` sets and no layer churn, and it is done by
hand rather than animated, so it does not touch the per-frame path. The hue goes on
accumulating while painted, so going back to lit resumes the light's animation instead of
jumping to a new phase.

**X — how finely the skyline is cut.** Sixteen height slices or sixty-four. The style
carries all sixty-four layers from the moment it loads and the coarse setting hides all but
every fourth, widening those to cover the gap. Hiding rather than removing is the point:
changing the layer set is what makes the map re-run tile layout for the building source,
which is what once left the map blank while a track played.

The sixteen frequency bands are spread over however many slices are shown by
interpolation, not by repeating each band four times — repeating gives four identical
slices in a row and the skyline comes out as steps, which is what a finer cut is supposed
to remove.

Sixty-four costs about 11% of the frame rate, not the two thirds a first guess suggested:
the slices do not overlap, so the same buildings are drawn either way and what is paid is
per-layer overhead rather than drawing anything twice.

| | 16 slices | 64 slices |
| --- | --- | --- |
| 1280x800 | 89.8, 89.6 fps | 79.7, 80.8 fps |
| 1920x1200 | 71.0, 73.2 fps | 61.6, 66.5 fps |

`a_palette_colours_the_buildings` holds both ends of that: the style underneath is toner
and the resting buildings are grey, so the map is monochrome until something colours it.
Coloured subpixels go from 0.0% to 84.0% when the palette goes on and back down when it
comes off, and the frame carries 682 distinct shades rather than one per band.

**R3 — wave mode.** The web demo's wave mode: instead of by height, the buildings are cut
into 24 rings 80 m wide around the centre of the map, the outermost taking everything
beyond, and the beat — the mean of the four lowest bands — travels outwards through them
at 50 ms a ring, with a ripple running across the rings on top. The web demo added a
second set of layers for the rings; here the first 24 of the sixty-four slice layers are
refiltered instead, for the same reason the slices are hidden rather than removed. Each
ring is a `distance` filter from the centre, which mln-rs evaluates against building
polygons as well as points and lines; `wave_rings_cut_the_buildings_by_distance`
holds that.

Moving the map moves the centre, once the camera has drifted more than 20 m from it and
stayed put for 0.3 s — refiltering re-runs tile layout, so it waits for the map to settle,
as the web demo waited for `moveend`. The slice setting is kept, and comes back when wave
mode goes off.

### Streaming, not downloading

The decoder is pulled from the audio device's callback thread, which is why `StreamingRead`
does two things that a plain buffer would not:

- It reports the stream as **not seekable**, even though it can seek. With `is_seekable`
  set, symphonia seeks to the end to measure the stream — on a partially arrived download
  that means blocking until the whole track is in, exactly what streaming avoids. The
  `Content-Length` is still passed through, so duration is known without a seek.
- A read waits at most ten seconds. Blocking the audio callback is what a dropout sounds
  like, so a stalled download ends the track — and the app moves to the next — rather than
  wedging playback. The buffer normally runs far ahead of the playhead, since the body is
  fetched as fast as the network allows rather than in real time.

Dropping the reader stops the download, so skipping tracks does not leave fetches running.

### The bands

The sixteen bands are spread by equal *ratios* — 30 Hz up to Nyquist, each band about
1.5× the one below — and not by equal widths, which is what this did at first and what the
web demo did before it.

Equal widths put every frequency a listener would call bass into a single band and gave
the top three quarters of the skyline to 5 kHz and above, where music has little to say.
Measured over four Otherman tracks, ten seconds each, taking the standard deviation of
every band's level over time — movement, not loudness, because a band with a high mean and
no spread is a tall building standing still:

| track | equal widths | equal ratios | |
| --- | --- | --- | --- |
| Ca5 — cyberSP | 0.216 | 0.280 | +30% |
| NTDSK — あの娘の誕生日 | 0.125 | 0.199 | +59% |
| miii — live@20080406 | 0.048 | 0.116 | +140% |
| iserobin — live@netlabelwarfare | 0.045 | 0.099 | +118% |

The quiet, live recordings gain most: equal widths left them barely moving at all. Under
the old split a 100 Hz, a 440 Hz and a 1 kHz tone all landed in band 0; now they land in
bands 3, 6 and 8, which `the_bands_are_logarithmic` holds in place.

The window went from 1024 points to 2048 to pay for it. At 44.1 kHz that is a bin every
21.5 Hz rather than every 43, and 43 was too coarse to keep the lowest bands apart — two
of them fell on the same bin and read the same level for ever. Even at 2048 the bottom two
bands are one bin wide each, so a pure bass tone spreads over its neighbours; that is the
resolution talking, and `a_low_tone_stays_in_the_low_bands` pins down what it does. The
FFT costs 8.6 µs a frame, against a 16.7 ms budget at 60 fps.

The edges are in hertz, so they are worked out for the rate of what is playing: a bin is
`rate / 2048` Hz. They used to assume 44.1 kHz for everything, which is what Otherman's
MP3s are, but Local Music's FLACs are as often 48 kHz — every band about 9% high — and
occasionally 96 kHz, an octave high. The range stays 30 Hz to 22.05 kHz at any rate. A file
at 88.2 kHz or above is also averaged down by a whole factor before the analyser sees it,
2 for 96 kHz and 4 for 192, because at 96 kHz a 2048-point window would be 47 Hz a bin and
the bottom bands would run together; only the analyser's copy is averaged, not what plays.
`a_tone_lands_in_the_same_band_whatever_the_rate` checks a tone from 50 Hz to 12 kHz lands
in the same band at 44.1, 48, 88.2, 96 and 192 kHz.


### The band animation

Each of the sixteen band layers is created once, and the animation then sets
`fill-extrusion-height` and `fill-extrusion-color` on it with `set_style_layer_property`.

That is the reason this app moved to the FFI binding. The older `maplibre_native` crate had
no paint-property setter, so a band update meant removing and re-adding the layer — and
every change to the layer set makes MapLibre Native re-run tile layout for the building
source. Sixteen of those a frame starved tile loading outright: flying somewhere new while
a track played left the map blank until the music was stopped. Working around it cost a
rate cap on the animation and a hold after every fly-to. A property set has none of that
behind it, so the cap is gone and the bands update every frame.

The hold is gone with it. What remains is the freeze during a fly-to itself, which is not
a workaround but what the web demo does: its `draw` returns early while a `flyTo` is in
flight and resumes on `moveend`.


### Frame cost

Measured on a MacBook Pro's built-in display in release, full screen with a track playing
and the band animation running every frame: **about 200 fps**, with frames shared, above
the display's 120 Hz — see [Shared frames](#shared-frames).


## Tests

```bash
cargo test
```

Two suites are opt-in because they need the network (and, for the renderer, a graphics
device):

```bash
OSM_SOUND_DEMO_NETWORK_TESTS=1 cargo test          # download and decode a real track
OSM_SOUND_DEMO_RENDERER_TESTS=1 cargo test --release -- --nocapture
```

## Licence

MIT, as with the original demo.

All music in this demo is from [Otherman Records](https://www.otherman-records.com/) and is
licensed CC BY-NC 2.1 JP. Map data © OpenStreetMap contributors; tiles by
tile.openstreetmap.jp (© OpenMapTiles). The dancing-buildings idea comes from
[Mapbox's example](https://docs.mapbox.com/mapbox-gl-js/example/dancing-buildings/).

//! Headless MapLibre rendering with mln-rs, driven from a dedicated thread.
//!
//! Adapted from the Rust reference implementation in
//! <https://github.com/maplibre/maplibre-native-slint>, extended with the
//! sound-reactive 3D building layers of the original web demo.
//!
//! The map runs in *continuous* mode, which keeps the map alive between
//! frames, so changing a layer's paint costs a property set rather than a
//! fresh layout of every building tile.
//!
//! mln-rs drives a map on the thread that owns it — style loading, tile
//! layout and drawing are all calls made from that thread — while its network
//! and tile work runs on threads of its own. So the map lives on its own
//! thread: the UI thread only posts commands and picks up finished frames.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::wave::{self, Wave};
use mln_rs::mln_engine::camera::{
    AnimationOptions, BoundOptions, Camera, CameraCommandId, CameraOptions, CameraUpdate,
    CameraUpdateMode,
};
use mln_rs::mln_engine::map::MapEvent;
use mln_rs::mln_style::geo::LatLng;
use mln_rs::mln_style::size::Size as MapSize;
#[cfg(shared_frames)]
use mln_rs::{AcquiredFrame, BorrowedRing, ConsumerSync, Device, GpuSync, SyncKind, SyncKinds};
use mln_rs::{
    Context, ContextOptions, DemandMode, FrameDisposition, FrameResult, LogicalExtent, Map,
    MapOptions, MapTarget, TileOptions,
};
#[cfg(shared_frames)]
use slint::wgpu_30::wgpu;

use crate::Size;
use crate::audio::BINS;

/// The style the map opens with: tile.openstreetmap.jp's toner-ja, its three
/// sources read from PMTiles archives under `pmtiles/` rather than through
/// their TileJSON. Compiled in, so the style itself needs no network.
const BUNDLED_STYLE: &str = include_str!("../../style/style.json");

/// How the bundled style names a local archive: `asset://` resolves against
/// the runtime's asset path, which [`asset_root`] sets to this project.
const LOCAL_PMTILES: &str = "pmtiles://asset://";

/// Where an archive is read from when there is no local copy.
const REMOTE_PMTILES: &str = "pmtiles://https://tile.openstreetmap.jp/static/";

/// The directory `asset://` URLs resolve against, or `None` where the archives
/// are never local. On the desktop that is this project, so `pmtiles/` is the
/// directory `download-pmtiles.sh` fills. Android's asset path is the APK, and
/// an 85 GB planet does not go in one; on iOS the build machine's path does
/// not exist on the device, so the check below falls back there too.
fn asset_root() -> Option<&'static str> {
    if cfg!(target_os = "android") {
        None
    } else {
        Some(env!("CARGO_MANIFEST_DIR"))
    }
}

/// Whether the bundled style's archive at `path`, below `pmtiles://asset://`,
/// has been downloaded.
fn archive_is_local(path: &str) -> bool {
    asset_root().is_some_and(|root| Path::new(root).join(path).is_file())
}

/// The bundled style's archives as `(path below asset://, name)`.
fn bundled_archives(style: &serde_json::Value) -> Vec<(String, String)> {
    let Some(sources) = style["sources"].as_object() else {
        return Vec::new();
    };
    sources
        .values()
        .filter_map(|source| source["url"].as_str()?.strip_prefix(LOCAL_PMTILES))
        .map(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            (path.to_owned(), name.to_owned())
        })
        .collect()
}

/// The URLs of the archives the bundled style reads over the network: those
/// that have not been downloaded.
fn remote_archives() -> Vec<String> {
    let style: serde_json::Value =
        serde_json::from_str(BUNDLED_STYLE).expect("the bundled style is valid JSON");
    let http = REMOTE_PMTILES
        .strip_prefix("pmtiles://")
        .expect("the remote archives' URL is a pmtiles one");
    bundled_archives(&style)
        .into_iter()
        .filter(|(path, _)| !archive_is_local(path))
        .map(|(_, name)| format!("{http}{name}"))
        .collect()
}

/// The bundled style, each local archive that has not been downloaded pointed
/// back at the server. Checked on every load, so archives that arrive while
/// the app runs are used from the next style load on.
fn bundled_style() -> String {
    let mut style: serde_json::Value =
        serde_json::from_str(BUNDLED_STYLE).expect("the bundled style is valid JSON");
    if let Some(sources) = style["sources"].as_object_mut() {
        for source in sources.values_mut() {
            let Some(path) = source["url"]
                .as_str()
                .and_then(|url| url.strip_prefix(LOCAL_PMTILES))
            else {
                continue;
            };
            if !archive_is_local(path) {
                let name = path.rsplit('/').next().unwrap_or(path);
                source["url"] = format!("{REMOTE_PMTILES}{name}").into();
            }
        }
    }
    style.to_string()
}

/// The style URL `MAPLIBRE_STYLE_URL` asks for, or `None` for the bundled one.
fn default_style_url() -> Option<String> {
    std::env::var("MAPLIBRE_STYLE_URL")
        .ok()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
}

/// Starts loading a style: the one at `url`, or the bundled one when there is
/// none. A style that fails to load reports it through the map's events.
fn set_style(map: &mut Map, url: Option<&str>) {
    match url {
        Some(url) => map.load_style_url(url),
        None => map.load_style_json(&bundled_style()),
    }
}

/// How many frames to keep looking for an attribution before accepting that
/// the style has none. A source reports one once its TileJSON has arrived.
const ATTRIBUTION_ATTEMPTS: u32 = 600;

/// The buildings' colour when no palette is set. Flat, as the web demo's was:
/// there the style's light is what tints the scene with the music.
const BUILDING_COLOR: &str = "#aaa";

/// How saturated and how light a palette's colours are. Well clear of both ends
/// so all sixteen read as colours rather than as near-white or near-black.
const PALETTE_SATURATION: f64 = 72.0;
const PALETTE_LIGHTNESS: f64 = 55.0;

/// How many zoom levels below the current one the map also loads tiles for,
/// so it has a coarse map to show over ground whose own tiles have not arrived.
///
/// `OSM_SOUND_DEMO_PREFETCH` overrides it; `0` turns prefetching off, which is
/// how to A/B what it costs. `None` leaves the map's own default alone.
fn prefetch_zoom_delta() -> Option<u8> {
    static DELTA: OnceLock<Option<u8>> = OnceLock::new();
    *DELTA.get_or_init(|| {
        std::env::var("OSM_SOUND_DEMO_PREFETCH")
            .ok()
            .and_then(|value| value.trim().parse().ok())
    })
}

/// How far a tile's zoom may be from the one its size on screen calls for.
///
/// At 0 every tile loads at the zoom its size on screen calls for, so tiles
/// get coarser the further they are from the camera. mln-rs's own default,
/// 2.5, keeps tiles at the camera's zoom much further out: at the pitch this
/// app sits at that fills the ground up to the horizon with buildings too far
/// away to read, and on an AMD Barcelo at 1920x1200 the window showed about
/// 40 fps playing against about 120 at 0. The buildings stop short of the
/// horizon at 0, as they did with maplibre-native-ffi's distance LOD.
///
/// `OSM_SOUND_DEMO_TILE_LOD` overrides it with a number, or with `default`,
/// which keeps every tile at the camera's zoom; that is how to A/B it.
fn lod_zoom_tolerance() -> f64 {
    static TOLERANCE: OnceLock<f64> = OnceLock::new();
    *TOLERANCE.get_or_init(|| {
        match std::env::var("OSM_SOUND_DEMO_TILE_LOD")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("default") => f64::from(u8::MAX),
            Some(value) => value.parse().unwrap_or(LOD_ZOOM_TOLERANCE),
            None => LOD_ZOOM_TOLERANCE,
        }
    })
}

/// See [`lod_zoom_tolerance`].
const LOD_ZOOM_TOLERANCE: f64 = 0.0;

/// The pitch the map opens at, matching the web demo.
const DEFAULT_PITCH: f64 = 70.0;

/// Vector source and source-layer holding building footprints in the
/// OpenMapTiles schema used by tile.openstreetmap.jp.
const BUILDING_SOURCE: &str = "openmaptiles";
const BUILDING_SOURCE_LAYER: &str = "building";

/// Buildings are split into `SLICES` layers by their true height.
const MAX_BUILDING_HEIGHT: f64 = 200.0;

/// How many height slices the skyline is cut into, and so how many extrusion
/// layers the style carries. Every one of them is created once and then kept:
/// changing the layer set is what makes the map re-run tile layout for
/// the building source, and the coarser modes below hide layers rather than
/// remove them.
///
/// Deliberately more than [`BINS`]. The frequency bands and the height slices
/// used to be one constant doing both jobs, which tied how finely the skyline
/// could be cut to how finely the spectrum was read. They are separate things:
/// `slice_levels` interpolates the one onto the other.
pub const SLICES: usize = 64;

/// The slice counts the skyline can be shown at, coarsest first.
///
/// A coarser mode shows every `SLICES / n`th layer, widened to cover the slices
/// between, and hides the rest.
///
/// Cutting the same range into more layers is cheaper than it sounds, because
/// the slices do not overlap: the same buildings are drawn either way, just
/// spread over more layers, so what is paid is per-layer overhead rather than
/// drawing anything twice. Measured on Metal, camera and bands both running:
///
/// | | 16 slices | 64 slices |
/// | --- | --- | --- |
/// | 1280x800 | 89.8, 89.6 | 79.7, 80.8 |
/// | 1920x1200 | 71.0, 73.2 | 61.6, 66.5 |
///
/// About 11% either way.
pub const SLICE_MODES: [usize; 2] = [16, 64];

/// A band counts as unchanged until its target moves by more than this many
/// metres, or this many degrees of hue, which keeps the animation from setting
/// properties that would not be visible.
const HEIGHT_EPSILON: f64 = 2.0;
const HUE_EPSILON: f64 = 4.0;

/// How long the timing probes let the map catch up between frames.
#[cfg(test)]
const PUMP_BUDGET: Duration = Duration::from_millis(2);

/// Where `Engine::render` spends a frame, summed in nanoseconds for
/// `report_frame_phases`: drawing, reading the texture back, and copying it
/// into the buffer handed to Slint.
#[cfg(test)]
static PHASE_NANOS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const PHASE_WAIT: usize = 0;
const PHASE_READ: usize = 1;
const PHASE_COPY: usize = 2;

/// Adds the time since `started` to a phase and restarts the clock. Outside
/// tests it only restarts the clock, which costs a clock read per phase.
fn phase(index: usize, started: &mut Instant) {
    let now = Instant::now();
    #[cfg(test)]
    PHASE_NANOS[index].fetch_add((now - *started).as_nanos() as u64, Ordering::Relaxed);
    #[cfg(not(test))]
    let _ = index;
    *started = now;
}

const MIN_ZOOM: f64 = 0.0;
const MAX_ZOOM: f64 = 22.0;
const MIN_PITCH: f64 = 0.0;
/// The web demo allowed up to 85°. The map clamps at 60 unless the bound is
/// raised first, which `Engine::ensure_map` does — asking for more without that
/// silently gives 60 back.
const MAX_PITCH: f64 = 85.0;
const MAX_ABS_LAT: f64 = 85.0;
const WHEEL_STEP: f64 = 0.5;
const DOUBLE_CLICK_STEP: f64 = 1.0;

/// Fly-to duration. The map picks one from the distance when none is given, which is what the web demo's `flyTo` did; `MAPLIBRE_FLY_MS` overrides
/// it, as the Raspberry Pi port's knob of the same name does for slow GPUs.
fn fly_duration_ms() -> Option<f64> {
    std::env::var("MAPLIBRE_FLY_MS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapCamera {
    pub lon: f64,
    pub lat: f64,
    pub zoom: f64,
    pub bearing: f64,
    pub pitch: f64,
}

impl Default for MapCamera {
    fn default() -> Self {
        Self {
            lon: 139.767165,
            lat: 35.680655,
            zoom: 16.0,
            bearing: 0.0,
            pitch: DEFAULT_PITCH,
        }
    }
}

/// One frequency band's contribution to the skyline. Only the height: the
/// colour comes from the style's light, which follows the music too.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Band {
    /// Extrusion height in metres.
    pub height: f64,
}

impl Band {
    fn close_to(self, other: Self) -> bool {
        (self.height - other.height).abs() < HEIGHT_EPSILON
    }
}

/// A rendered map image, handed from the render thread to the UI thread.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// The frame as a texture the window's device can sample, in place of
    /// `rgba`, when frames are shared rather than read back.
    #[cfg(shared_frames)]
    pub shared: Option<super::shared::SharedFrame>,
    /// The style's attribution, once its sources have reported one. Sent on
    /// the frame it changes and `None` on every other.
    pub attribution: Option<String>,
    /// The map's own camera, reported while it is flying so the UI can follow.
    pub camera: Option<MapCamera>,
    /// Whether a fly-to is still in the air.
    pub flying: bool,
    /// The most recent fly-to the render thread has taken on, whether or not it
    /// is still in the air. A frame drawn before the command arrived carries
    /// the one before it, which is how the UI tells the two apart.
    pub flight: Option<u64>,
}

enum Command {
    Resize(u32, u32),
    Style(String),
    Camera(MapCamera),
    /// Hand the camera to the map and let it fly there itself.
    FlyTo {
        camera: MapCamera,
        duration_ms: Option<f64>,
        /// Matched against the transition-finished event, so a stale one from
        /// a cancelled flight is ignored.
        id: u64,
    },
    Bands(Box<[Band; SLICES]>),
    Light(Light),
    /// A hue per slice, or `None` for the flat colour the light tints.
    Palette(Option<Box<[f64; SLICES]>>),
    /// How many of the slices to show; one of [`SLICE_MODES`].
    Slices(usize),
    /// Cut the buildings into rings around this centre, longitude first,
    /// instead of into height slices; `None` goes back to the slices.
    Wave(Option<(f64, f64)>),
    /// Delete the tile cache and start the map over without it.
    ClearCache,
    /// The window's device, which the map renders on from now on.
    #[cfg(shared_frames)]
    Gpu(super::shared::Gpu),
    /// The UI is done with a frame of a ring.
    #[cfg(shared_frames)]
    Release {
        ring: u64,
        slot: usize,
    },
}

/// The style's light, which the web demo animated with `map.setLight`.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Light {
    /// Hue in degrees.
    pub hue: f64,
    /// Saturation in percent.
    pub saturation: f64,
    /// Lightness in percent. The web demo's light was always 50; a white light
    /// shades the extrusion faces without draining their colour.
    pub lightness: f64,
    /// 0.0..=1.0.
    pub intensity: f64,
}

impl Light {
    /// Whether a change is worth sending to the style.
    fn close_to(self, other: Self) -> bool {
        (self.hue - other.hue).abs() < HUE_EPSILON
            && (self.saturation - other.saturation).abs() < 2.0
            && (self.lightness - other.lightness).abs() < 2.0
            && (self.intensity - other.intensity).abs() < 0.02
    }
}

#[derive(Debug)]
struct DragState {
    x: f32,
    y: f32,
}

/// Transient camera offsets, currently driven by the drop effect. Kept apart
/// from the user's camera so an effect can never leave the map somewhere
/// unexpected once it decays.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct CameraBoost {
    pub zoom: f64,
    pub pitch: f64,
    pub bearing: f64,
}

/// Camera state and the pointer interactions that change it. Kept free of any
/// rendering so it can be exercised in tests.
#[derive(Debug, Default)]
struct CameraController {
    camera: MapCamera,
    boost: CameraBoost,
    drag_state: Option<DragState>,
}

impl CameraController {
    /// The camera as it appears on screen: the base camera plus any boost.
    fn effective(&self) -> MapCamera {
        MapCamera {
            lat: self.camera.lat,
            lon: self.camera.lon,
            zoom: clamp_zoom(self.camera.zoom + self.boost.zoom),
            bearing: normalize_bearing(self.camera.bearing + self.boost.bearing),
            pitch: clamp_pitch(self.camera.pitch + self.boost.pitch),
        }
    }

    #[cfg(test)]
    fn jump_for_test(&mut self, lon: f64, lat: f64, zoom: f64) {
        self.camera.lat = clamp_lat(lat);
        self.camera.lon = normalize_lon(lon);
        self.camera.zoom = clamp_zoom(zoom);
    }

    fn mouse_moved(&mut self, x: f32, y: f32) -> bool {
        let Some(last) = self.drag_state.as_mut() else {
            return false;
        };
        let dx = f64::from(x - last.x);
        let dy = f64::from(y - last.y);
        last.x = x;
        last.y = y;

        // Screen-space drag has to be un-rotated by the bearing on screen,
        // otherwise the map runs off sideways while the demo spins the camera.
        let view = self.effective();
        let bearing = view.bearing.to_radians();
        let east = dx * bearing.cos() - dy * bearing.sin();
        let north = -dx * bearing.sin() - dy * bearing.cos();

        let (lon_per_px, lat_per_px) = degrees_per_pixel(view.zoom, view.lat);
        self.camera.lon = normalize_lon(self.camera.lon - east * lon_per_px);
        self.camera.lat = clamp_lat(self.camera.lat - north * lat_per_px);
        true
    }

    /// Pans by a screen-space delta in pixels, as a drag would.
    fn pan_by(&mut self, dx: f64, dy: f64) {
        let view = self.effective();
        let bearing = view.bearing.to_radians();
        let east = dx * bearing.cos() - dy * bearing.sin();
        let north = -dx * bearing.sin() - dy * bearing.cos();

        let (lon_per_px, lat_per_px) = degrees_per_pixel(view.zoom, view.lat);
        self.camera.lon = normalize_lon(self.camera.lon - east * lon_per_px);
        self.camera.lat = clamp_lat(self.camera.lat - north * lat_per_px);
    }

    fn wheel_zoomed(&mut self, delta: f32) -> bool {
        if delta == 0.0 {
            return false;
        }
        let direction = if delta > 0.0 { -1.0 } else { 1.0 };
        self.camera.zoom = clamp_zoom(self.camera.zoom + direction * WHEEL_STEP);
        true
    }

    fn double_clicked(&mut self, shift: bool) {
        let step = if shift {
            -DOUBLE_CLICK_STEP
        } else {
            DOUBLE_CLICK_STEP
        };
        self.camera.zoom = clamp_zoom(self.camera.zoom + step);
    }
}

/// UI-thread handle to the map. Every mutation is forwarded to the render
/// thread; finished frames are picked up with [`MapLibre::take_frame`].
pub struct MapLibre {
    /// Where commands go; closing it is what tells the render thread to
    /// return.
    inbox: Arc<Inbox>,
    render_thread: Option<JoinHandle<()>>,
    frames: Receiver<Frame>,
    /// Frames the render thread has finished, whether or not the UI picked them
    /// up. Compared against the UI's own count, this says which side of the
    /// channel a low frame rate is coming from.
    rendered: Arc<AtomicU64>,
    controller: CameraController,
    size: (u32, u32),
    /// Whether a fly-to is in the air, as last reported by the render thread.
    flying: bool,
    /// Identifies each fly-to so a finished one can be matched to its start.
    flight_id: u64,
    /// How many height slices the skyline is shown at; one of [`SLICE_MODES`].
    slices: usize,
    /// Wave mode, while it is on.
    wave: Option<Wave>,
    /// The zoom a pinch started from, while one is in progress.
    pinch_from: Option<f64>,
    /// Puts shared frames on screen and hands them back once drawn.
    #[cfg(shared_frames)]
    bridge: Rc<RefCell<super::shared::Bridge>>,
}

impl MapLibre {
    fn new(size: (u32, u32), share: bool, on_frame: impl Fn() + Send + 'static) -> Self {
        let inbox = Arc::new(Inbox::default());
        // A single slot: if the UI falls behind there is no point queueing stale
        // frames, the newest one is always the one worth showing.
        let (frame_tx, frames) = sync_channel(1);
        let rendered = Arc::new(AtomicU64::new(0));
        let handle = std::thread::Builder::new()
            .name("maplibre-render".to_owned())
            .spawn({
                let rendered = Arc::clone(&rendered);
                let inbox = Arc::clone(&inbox);
                move || render_thread(size, share, inbox, frame_tx, &rendered, &on_frame)
            })
            .expect("spawning the map render thread");

        Self {
            inbox,
            render_thread: Some(handle),
            frames,
            rendered,
            controller: CameraController::default(),
            size,
            flying: false,
            flight_id: 0,
            slices: SLICE_MODES[0],
            wave: None,
            pinch_from: None,
            #[cfg(shared_frames)]
            bridge: Rc::default(),
        }
    }

    /// Lets shared frames reach `window`: hands the map the window's device
    /// once Slint has set it up, and learns when each draw is submitted, which
    /// has to happen before the frames it showed can be handed back.
    pub fn attach_window(&self, window: &slint::Window) {
        #[cfg(shared_frames)]
        {
            let inbox = Arc::clone(&self.inbox);
            let drawn = Arc::clone(&self.inbox);
            super::shared::Bridge::attach(
                &self.bridge,
                window,
                move |gpu| inbox.send(Command::Gpu(gpu)),
                // By now Slint has reconfigured the surface for the new size.
                move || drawn.resume(),
            );
        }
        #[cfg(not(shared_frames))]
        let _ = window;
    }

    /// What the window's winit event filter calls on `Resized` and
    /// `ScaleFactorChanged`: it keeps the map off the shared device until Slint
    /// has drawn the window at its new size. Slint keeps a single filter a
    /// window, so the app owns it; see `filter_window_events` in `app.rs`.
    #[cfg(shared_frames)]
    pub fn pause_for_resize(&self) -> impl Fn() + 'static {
        let inbox = Arc::clone(&self.inbox);
        move || inbox.pause()
    }

    /// The image to show for a shared frame, or `None` if it cannot be shown,
    /// in which case the frame is handed straight back.
    #[cfg(shared_frames)]
    pub fn show_shared(&mut self, frame: super::shared::SharedFrame) -> Option<slint::Image> {
        self.bridge.borrow_mut().show(frame)
    }

    fn send(&self, command: Command) {
        self.inbox.send(command);
    }

    fn push_camera(&mut self) {
        // An absolute camera cancels a flight, on both sides of the channel.
        self.flying = false;
        self.send(Command::Camera(self.controller.effective()));
    }

    /// The camera as it appears on screen, boost included.
    pub fn camera(&self) -> MapCamera {
        self.controller.effective()
    }

    /// Applies transient camera offsets. Passing [`CameraBoost::default`]
    /// returns the camera to the user's own position.
    pub fn set_boost(&mut self, boost: CameraBoost) {
        if self.controller.boost == boost {
            return;
        }
        self.controller.boost = boost;
        self.push_camera();
    }

    /// Frames finished by the render thread since startup. The UI counts the
    /// ones it actually showed, and the gap between the two is the number of
    /// frames dropped for want of a taker.
    pub fn rendered_count(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    /// Takes the newest finished frame, if the render thread produced one since
    /// the last call.
    pub fn take_frame(&mut self) -> Option<Frame> {
        let mut newest = None;
        while let Ok(frame) = self.frames.try_recv() {
            newest = Some(frame);
        }
        if let Some(frame) = &newest {
            // While the map is flying it owns the camera; follow it so the
            // status line and the next drag start from where it actually is.
            if let Some(camera) = frame.camera {
                self.controller.camera = camera;
            }
            if frame_ends_flight(frame.flight, frame.flying, self.flight_id) {
                self.flying = false;
            }
        }
        newest
    }

    pub fn load_style(&mut self, style_url: &str) {
        self.send(Command::Style(style_url.to_owned()));
    }

    /// Deletes the tile cache and reloads the map without it.
    pub fn clear_cache(&mut self) {
        self.send(Command::ClearCache);
    }

    pub fn resize(&mut self, size: Size) {
        let new_size = safe_size(size);
        if self.size == new_size {
            return;
        }
        self.size = new_size;
        self.send(Command::Resize(new_size.0, new_size.1));
    }

    /// Hands the camera to the map and lets it fly there.
    ///
    /// The map owns the camera until it lands: each frame reports where it got
    /// to, and [`MapLibre::take_frame`] follows along. Anything that moves the
    /// camera from here — a drag, the sticks, an effect — cancels the flight,
    /// because it sends an absolute camera the map has to obey.
    pub fn fly_to(&mut self, lon: f64, lat: f64, zoom: f64) {
        self.controller.drag_state = None;
        self.flight_id += 1;
        self.flying = true;
        self.send(Command::FlyTo {
            camera: MapCamera {
                lat: clamp_lat(lat),
                lon: normalize_lon(lon),
                zoom: clamp_zoom(zoom),
                ..self.controller.camera
            },
            duration_ms: fly_duration_ms(),
            id: self.flight_id,
        });
    }

    pub fn flying(&self) -> bool {
        self.flying
    }

    pub fn set_pitch(&mut self, pitch: f64) {
        self.controller.camera.pitch = clamp_pitch(pitch);
        self.push_camera();
    }

    pub fn set_bearing(&mut self, bearing: f64) {
        self.controller.camera.bearing = normalize_bearing(bearing);
        self.push_camera();
    }

    /// Pans by a screen-space delta in pixels. Used by the gamepad's left
    /// stick, which drives the map the same way a drag does.
    pub fn pan_by(&mut self, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        self.controller.pan_by(dx, dy);
        self.push_camera();
    }

    /// Adds to the zoom level. Used by the gamepad's D-pad.
    /// Starts a pinch, remembering the zoom it began from.
    ///
    /// The gesture reports a scale cumulative from its own start rather than a
    /// step, so the zoom it means is only knowable against that starting point.
    /// Nudging by the difference each time would drift, because the zoom is
    /// clamped and a nudge that was clipped is never given back.
    pub fn pinch_started(&mut self) {
        self.pinch_from = Some(self.controller.camera.zoom);
    }

    /// Zooms to where a pinch has reached. `scale` is the gesture's cumulative
    /// factor, 1.0 at the start.
    ///
    /// Doubling the distance between the fingers is one zoom level, which is
    /// what a map is expected to do: zoom is already a log scale, so the two
    /// line up exactly.
    pub fn pinch_zoomed(&mut self, scale: f32) {
        let Some(from) = self.pinch_from else { return };
        if let Some(zoom) = pinched_zoom(from, scale) {
            self.set_zoom(zoom);
        }
    }

    pub fn pinch_ended(&mut self) {
        self.pinch_from = None;
    }

    /// Zooms to an absolute level, as a pinch does.
    pub fn set_zoom(&mut self, zoom: f64) {
        let zoom = clamp_zoom(zoom);
        if self.controller.camera.zoom == zoom {
            return;
        }
        self.flying = false;
        self.controller.camera.zoom = zoom;
        self.push_camera();
    }

    pub fn nudge_zoom(&mut self, delta: f64) {
        if delta == 0.0 {
            return;
        }
        self.flying = false;
        self.controller.camera.zoom = clamp_zoom(self.controller.camera.zoom + delta);
        self.push_camera();
    }

    /// Adds to the bearing. Both the demo's own spin and the gamepad's right
    /// stick go through here, so they compose instead of overwriting each other.
    pub fn nudge_bearing(&mut self, delta: f64) {
        if delta == 0.0 {
            return;
        }
        self.controller.camera.bearing = normalize_bearing(self.controller.camera.bearing + delta);
        self.push_camera();
    }

    pub fn mouse_pressed(&mut self, x: f32, y: f32) {
        self.controller.drag_state = Some(DragState { x, y });
    }

    pub fn mouse_released(&mut self) {
        self.controller.drag_state = None;
    }

    pub fn mouse_moved(&mut self, x: f32, y: f32) {
        if self.controller.mouse_moved(x, y) {
            self.push_camera();
        }
    }

    pub fn wheel_zoomed(&mut self, delta: f32) {
        if self.controller.wheel_zoomed(delta) {
            self.push_camera();
        }
    }

    pub fn double_clicked(&mut self, shift: bool) {
        self.controller.double_clicked(shift);
        self.push_camera();
    }

    /// Applies one frame of the sound animation: every band gets its own
    /// extrusion height and hue.
    ///
    /// `height_gain` scales the whole skyline, which the drop effect uses to
    /// make it jump.
    pub fn apply_levels(&mut self, levels: &[f32; BINS], height_gain: f64) {
        if let Some(wave) = &mut self.wave {
            let camera = self.controller.effective();
            let recentred = wave.follow((camera.lon, camera.lat));
            let heights = wave.heights(levels);
            if recentred.is_some() {
                self.send(Command::Wave(recentred));
            }
            let mut bands = [Band::default(); SLICES];
            for (band, height) in bands.iter_mut().zip(heights) {
                band.height = height * height_gain;
            }
            self.send(Command::Bands(Box::new(bands)));
            return;
        }
        let shown = self.slices;
        let sampled = slice_levels(levels, shown);
        let mut bands = [Band::default(); SLICES];
        // Only the shown slices are visible, and they are every `step`th layer.
        let step = SLICES / shown;
        for slot in 0..shown {
            let level = f64::from(sampled[slot]);
            // Spread the resting height over however many slices are shown, so
            // the skyline keeps the same overall rake at either setting.
            let base = 10.0 + 4.0 * (slot * BINS) as f64 / shown as f64;
            bands[slot * step].height = (base + level * 255.0) * height_gain;
        }
        self.send(Command::Bands(Box::new(bands)));
    }

    /// How many slices the skyline is shown at; one of [`SLICE_MODES`].
    pub fn slices(&self) -> usize {
        self.slices
    }

    /// Shows the skyline at `slices`, which has to be one of [`SLICE_MODES`].
    pub fn set_slices(&mut self, slices: usize) {
        if !SLICE_MODES.contains(&slices) {
            return;
        }
        self.slices = slices;
        self.send(Command::Slices(slices));
    }

    /// Whether wave mode is on.
    pub fn wave(&self) -> bool {
        self.wave.is_some()
    }

    /// Turns wave mode on, centred where the camera is, or off.
    pub fn set_wave(&mut self, on: bool) {
        if on == self.wave.is_some() {
            return;
        }
        self.wave = on.then(|| {
            let camera = self.controller.effective();
            Wave::new((camera.lon, camera.lat))
        });
        let centre = self.wave.as_ref().map(Wave::centre);
        self.send(Command::Wave(centre));
    }

    /// Sets the style's light, as the web demo's `map.setLight` did.
    pub fn set_light(&mut self, light: Light) {
        self.send(Command::Light(light));
    }

    /// Colours the skyline by height, a hue per band, or `None` to go back to
    /// the flat colour the light tints.
    pub fn set_palette(&mut self, palette: Option<[f64; SLICES]>) {
        self.send(Command::Palette(palette.map(Box::new)));
    }

    /// Resets every band back to the flat, unlit state used when nothing plays.
    pub fn reset_levels(&mut self) {
        if let Some(wave) = &mut self.wave {
            wave.reset();
        }
        self.send(Command::Bands(Box::new([Band::default(); SLICES])));
        self.send(Command::Light(Light::default()));
    }
}

impl Drop for MapLibre {
    fn drop(&mut self) {
        // Closing the inbox is what ends the render thread's loop; waiting for
        // it means the map tears down its renderer and closes the tile cache
        // properly instead of being cut off mid-write.
        self.inbox.close();
        // The frames on screen go back too, or their textures would outlive
        // the map that drew them.
        #[cfg(shared_frames)]
        self.bridge.borrow_mut().let_go_of_all();
        if let Some(handle) = self.render_thread.take() {
            while !handle.is_finished() {
                while self.frames.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = handle.join();
        }
    }
}

/// `on_frame` is called on the render thread each time a frame is ready to be
/// taken, so the UI can pick it up straight away instead of on its next timer.
///
/// `share` hands frames over as textures for the window's device instead of
/// reading them back; see `shared`. It is ignored where that is not built.
pub fn create_map(
    size: Size,
    share: bool,
    on_frame: impl Fn() + Send + 'static,
) -> Rc<RefCell<MapLibre>> {
    Rc::new(RefCell::new(MapLibre::new(
        safe_size(size),
        share,
        on_frame,
    )))
}

/// How long the render thread sleeps with nothing to do before looking again.
/// Only a safety net: the map wakes the inbox whenever it has something new,
/// and a scheduled repaint sets its own deadline.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// How often the render thread polls the window's device for frames coming
/// back while every texture of the ring is held.
const STALL_POLL: Duration = Duration::from_millis(1);

/// What reaches the render thread: the UI's commands, and wakes from the map
/// for work it has finished on its own threads — a tile, a glyph, a style.
///
/// It also keeps the map off the window's device while the window resizes.
/// wgpu waits for a device to go idle before it reconfigures a surface, and
/// fails — panicking in Slint — if another thread submits work meanwhile; with
/// frames shared, the map submits to the window's device all the time.
#[derive(Default)]
struct Inbox {
    state: Mutex<InboxState>,
    changed: Condvar,
    /// The window is resizing: the map draws nothing until Slint has drawn
    /// the window at its new size.
    paused: AtomicBool,
    /// Held while the map draws, so a pause can wait for a frame under way.
    drawing: Mutex<()>,
}

#[derive(Default)]
struct InboxState {
    commands: Vec<Command>,
    /// Something arrived since the render thread last waited.
    woken: bool,
    /// The UI has let go of the map: the app is shutting down.
    closed: bool,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(&self, command: Command) {
        let mut state = self.lock();
        state.commands.push(command);
        state.woken = true;
        self.changed.notify_all();
    }

    fn wake(&self) {
        self.lock().woken = true;
        self.changed.notify_all();
    }

    fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Blocks until something arrives or `deadline` passes.
    fn wait(&self, deadline: Instant) {
        let mut state = self.lock();
        while !state.woken && !state.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        state.woken = false;
    }

    /// Keeps the map off the device from now on, waiting out a frame it has
    /// under way.
    #[cfg(shared_frames)]
    fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        drop(
            self.drawing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    }

    /// Lets the map draw again after a pause.
    #[cfg(shared_frames)]
    fn resume(&self) {
        if self.paused.swap(false, Ordering::SeqCst) {
            self.wake();
        }
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Leave to draw, held until the frame is done, or `None` while paused.
    fn draw(&self) -> Option<MutexGuard<'_, ()>> {
        let guard = self
            .drawing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!self.paused()).then_some(guard)
    }

    /// The commands that have arrived, and whether the inbox has closed.
    fn take(&self) -> (Vec<Command>, bool) {
        let mut state = self.lock();
        (std::mem::take(&mut state.commands), state.closed)
    }
}

/// The map, with what the engine has done to its style.
struct Live {
    map: Map,
    /// The band layers exist and can be updated in place.
    layers: bool,
    /// The style has finished loading, so its sources exist and layers
    /// referring to them can be added.
    style_loaded: bool,
    /// The style's own light, which the music's colour and intensity are laid
    /// over, read once the style has loaded.
    style_light: serde_json::Map<String, serde_json::Value>,
    /// The camera command flying the map, while one is.
    flight: Option<CameraCommandId>,
}

/// The ring of textures the map renders into on the window's device.
#[cfg(shared_frames)]
struct Ring {
    /// Tells a frame handed back from this ring from one of a ring replaced
    /// since.
    id: u64,
    textures: Vec<wgpu::Texture>,
    /// The frames the UI holds, by slot.
    held: Vec<Option<AcquiredFrame>>,
}

/// Owns the map for the lifetime of the render thread. mln-rs drives a map
/// on the thread that owns it, so everything the map does — loading the
/// style, laying out tiles, drawing — is called from here, while its network
/// and tile work runs on threads of its own.
struct Engine {
    context: Option<Context>,
    map: Option<Live>,
    size: (u32, u32),
    /// `None` is the bundled style.
    style_url: Option<String>,
    camera: MapCamera,
    bands: [Band; SLICES],
    applied: [Option<Band>; SLICES],
    light: Light,
    applied_light: Option<Light>,
    /// A hue per band, so the skyline is coloured by height instead of lit.
    palette: Option<Box<[f64; SLICES]>>,
    applied_palette: Option<Option<Box<[f64; SLICES]>>>,
    /// How many slices are shown, and where the rings are centred in wave
    /// mode; together, the layout. `applied_layout` is what the style has been
    /// told.
    slices: usize,
    wave: Option<(f64, f64)>,
    applied_layout: Option<Layout>,
    /// The flight the map is running, if any.
    flight_id: Option<u64>,
    /// The last fly-to taken on, kept after `flight_id` is cleared so a frame
    /// can still say which flight it belongs to.
    last_flight: Option<u64>,
    /// A fly-to that arrived before the map existed, or before this pass.
    pending_fly: Option<(MapCamera, Option<f64>, u64)>,
    /// Report the camera with the next frame even though nothing is flying,
    /// so the UI picks up where a flight ended.
    report_camera: bool,
    /// What the style's sources say has to be credited. A source carries this
    /// in its TileJSON, which arrives after the style itself, so it is looked
    /// for until it turns up.
    attribution: Option<String>,
    attribution_attempts: u32,
    /// Something the UI asked for has not been drawn yet.
    dirty: bool,
    /// The last frame said the map changes without new commands: a transition
    /// runs, or symbols are fading in.
    animating: bool,
    /// Every texture of the ring is held by the UI, so there is nowhere to
    /// draw until one comes back.
    stalled: bool,
    inbox: Arc<Inbox>,
    /// Reused between frames; the read-back is the same size every time.
    pixels: Vec<u8>,
    /// Render into a ring on the window's device once it is known, rather
    /// than reading frames back.
    #[cfg_attr(not(shared_frames), allow(dead_code))]
    share: bool,
    #[cfg(shared_frames)]
    gpu: Option<super::shared::Gpu>,
    #[cfg(shared_frames)]
    ring: Option<Ring>,
}

impl Engine {
    #[cfg(test)]
    fn new(size: (u32, u32)) -> Self {
        Self::with_inbox(size, Arc::default())
    }

    fn with_inbox(size: (u32, u32), inbox: Arc<Inbox>) -> Self {
        Self {
            context: None,
            map: None,
            size,
            style_url: default_style_url(),
            camera: MapCamera::default(),
            bands: [Band::default(); SLICES],
            applied: [None; SLICES],
            light: Light::default(),
            applied_light: None,
            palette: None,
            applied_palette: None,
            slices: SLICE_MODES[0],
            wave: None,
            applied_layout: None,
            flight_id: None,
            last_flight: None,
            pending_fly: None,
            report_camera: false,
            attribution: None,
            attribution_attempts: 0,
            dirty: true,
            animating: false,
            stalled: false,
            inbox,
            pixels: Vec::new(),
            share: false,
            #[cfg(shared_frames)]
            gpu: None,
            #[cfg(shared_frames)]
            ring: None,
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            #[cfg(shared_frames)]
            Command::Gpu(gpu) => {
                if self.share {
                    self.gpu = Some(gpu);
                    if let Err(error) = self.attach_ring() {
                        eprintln!(
                            "rendering on the window's device failed: {error}; reading frames back"
                        );
                        self.gpu = None;
                    }
                    self.mark_dirty();
                }
            }
            #[cfg(shared_frames)]
            Command::Release { ring, slot } => self.release(ring, slot),
            Command::Resize(width, height) => {
                if self.size != (width, height) {
                    self.size = (width, height);
                    // Resize the target rather than rebuilding the map: that
                    // keeps the renderer, the tiles and the loaded style.
                    if let Err(error) = self.resize_target() {
                        eprintln!("resizing the render target failed: {error}");
                        self.map = None;
                        self.applied = [None; SLICES];
                        self.applied_light = None;
                    }
                    self.mark_dirty();
                }
            }
            Command::ClearCache => {
                // The map and its context go first: they hold the database
                // open, and the archives' headers and directories in memory.
                self.map = None;
                self.context = None;
                super::cache::clear(&super::cache::path());
                self.applied = [None; SLICES];
                self.applied_light = None;
                self.applied_palette = None;
                self.applied_layout = None;
                self.attribution = None;
                self.attribution_attempts = 0;
                // A flight dies with the map; the next frame tells the UI.
                self.flight_id = None;
                self.pending_fly = None;
                self.request_camera_report();
            }
            Command::Style(url) => {
                if self.style_url.as_deref() != Some(url.as_str()) {
                    self.style_url = Some(url);
                    if let Some(live) = &mut self.map {
                        set_style(&mut live.map, self.style_url.as_deref());
                        live.layers = false;
                        live.style_loaded = false;
                        self.applied_light = None;
                        self.applied_palette = None;
                        self.applied_layout = None;
                        self.attribution = None;
                        self.attribution_attempts = 0;
                    }
                    self.applied = [None; SLICES];
                    self.mark_dirty();
                }
            }
            Command::Camera(camera) => {
                // An absolute camera is the UI taking the wheel back, so a
                // flight in the air gives way rather than fighting it.
                if self.flight_id.take().is_some()
                    && let Some(live) = &mut self.map
                {
                    live.map.cancel_transitions();
                    live.flight = None;
                }
                if self.camera != camera {
                    self.camera = camera;
                    self.mark_dirty();
                }
            }
            Command::FlyTo {
                camera,
                duration_ms,
                id,
            } => {
                self.camera = camera;
                self.flight_id = Some(id);
                self.last_flight = Some(id);
                self.pending_fly = Some((camera, duration_ms, id));
                self.mark_dirty();
            }
            Command::Bands(bands) => {
                if self.bands != *bands {
                    self.bands = *bands;
                    self.mark_dirty();
                }
            }
            Command::Palette(palette) => {
                self.palette = palette;
                self.mark_dirty();
            }
            Command::Slices(slices) => {
                self.slices = slices;
                self.mark_dirty();
            }
            Command::Wave(centre) => {
                self.wave = centre;
                self.mark_dirty();
            }
            Command::Light(light) => {
                if self.light != light {
                    self.light = light;
                    self.mark_dirty();
                }
            }
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Asks for the map's camera to ride along with the next frame, for when
    /// the frame that was carrying it never reached the UI.
    fn request_camera_report(&mut self) {
        self.report_camera = true;
        self.dirty = true;
    }

    /// Whether another frame is worth rendering.
    fn wants_frame(&self) -> bool {
        if self.stalled || self.inbox.paused() {
            return false;
        }
        self.dirty
            || self.animating
            || self.map.as_ref().is_some_and(|live| {
                live.map.has_pending_update()
                    || live.map.repaint_at().is_some_and(|at| at <= Instant::now())
            })
    }

    /// When the render thread has to look again with nothing arriving: the
    /// map's next scheduled repaint, or the idle tick.
    fn next_deadline(&self) -> Instant {
        // A pause ends with a wake, but the poll a stall needs does not.
        if self.stalled {
            return Instant::now() + STALL_POLL;
        }
        let idle = Instant::now() + IDLE_TICK;
        self.map
            .as_ref()
            .and_then(|live| live.map.repaint_at())
            .map_or(idle, |at| at.min(idle))
    }

    /// Takes in what the map has done on its own since the last pass — the
    /// style loading, a flight landing — waiting up to `timeout` for the map
    /// to have something to draw if it has nothing yet.
    fn pump(&mut self, timeout: Option<Duration>) {
        if self.map.is_none() {
            return;
        }
        #[cfg(shared_frames)]
        if self.stalled
            && let Some(gpu) = &self.gpu
        {
            // The UI hands a frame back from a callback that runs when the
            // device is polled, and it polls only when it draws — which,
            // with every texture of the ring held, it may be waiting on the
            // map to do. Polling here as well runs the callbacks either way.
            let _ = gpu.device.poll(wgpu::PollType::Poll);
        }
        if let Some(timeout) = timeout
            && !self.wants_frame()
        {
            self.inbox.wait(Instant::now() + timeout);
        }
        let Some(live) = &mut self.map else { return };
        live.map.process_events();
        let style_loaded = live
            .map
            .drain_events()
            .iter()
            .any(|event| matches!(event, MapEvent::StyleLoaded));
        // Every camera command ends with one, the jumps included, and the
        // drain takes them all whether or not the flight's is among them.
        let flight = live.flight;
        let landed = live
            .map
            .drain_command_ends()
            .any(|end| Some(end.command) == flight);
        if landed {
            live.flight = None;
            self.flight_id = None;
            // Take the camera the flight ended on before the next jump:
            // otherwise the next frame pins the map back to the last position
            // drawn mid-flight.
            self.camera = MapCamera::reported(&live.map.camera());
            self.report_camera = true;
            // One more frame, so the UI sees `flying: false` and stops waiting.
            self.dirty = true;
        }
        if style_loaded {
            live.style_loaded = true;
            live.style_light = style_light(&live.map);
            // The style's sources exist now, so the band layers can go on.
            self.dirty = true;
        }
        self.collect_attribution();
    }

    /// Renders one frame, first bringing the band layers up to date.
    fn render(&mut self) -> Option<Frame> {
        let inbox = Arc::clone(&self.inbox);
        let _drawing = inbox.draw()?;
        self.ensure_map()?;
        // Only on a change: every one of these is a map update, which is drawn,
        // so sending them unconditionally would keep the map drawing forever.
        let forced = self.dirty;
        if forced {
            self.sync_bands();
            self.sync_light();
            self.sync_camera();
        }
        // Carried on every frame rather than announced once: a frame is allowed
        // to be dropped, and a one-shot riding on one that was would be lost
        // for good.
        let attribution = self.attribution.clone();

        let mut clock = Instant::now();
        let mode = if forced {
            DemandMode::Force
        } else {
            DemandMode::IfChanged
        };
        let live = self.map.as_mut()?;
        let result = live.map.render(mode);
        self.dirty = false;
        phase(PHASE_WAIT, &mut clock);
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                eprintln!("rendering a frame failed: {error}");
                self.animating = false;
                return None;
            }
        };
        match result.disposition {
            FrameDisposition::Rendered => {}
            // Every texture of the ring is on screen or waiting for the GPU:
            // try again once the UI hands one back.
            FrameDisposition::TargetNotReady => {
                self.stalled = cfg!(shared_frames) && self.ring_attached();
                self.dirty = forced;
                return None;
            }
            FrameDisposition::Failed => {
                eprintln!("the render target failed");
                self.animating = false;
                return None;
            }
            FrameDisposition::NoUpdate | FrameDisposition::Superseded => {
                self.animating = false;
                return None;
            }
        }
        self.animating = result.needs_repaint;

        #[cfg(shared_frames)]
        if self.ring_attached() {
            let shared = self.acquire_shared()?;
            let mut frame = self.finish_frame(&result, attribution, Vec::new());
            frame.shared = Some(shared);
            return Some(frame);
        }

        let live = self.map.as_mut()?;
        let image = match live.map.read_pixels() {
            Ok(image) => image,
            Err(error) => {
                eprintln!("reading the frame back failed: {error}");
                return None;
            }
        };
        phase(PHASE_READ, &mut clock);

        // Slint builds the pixel buffer from the reported dimensions, so a
        // mismatch would panic the UI thread rather than show a bad frame.
        let (width, height) = self.size;
        let size = image.size;
        if (size.width, size.height) != (width, height)
            || image.data.len() < (width * height * 4) as usize
        {
            eprintln!(
                "skipping a frame: read back {}x{}, expected {width}x{height}",
                size.width, size.height
            );
            return None;
        }
        self.pixels.clear();
        self.pixels
            .extend_from_slice(&image.data[..(width * height * 4) as usize]);
        phase(PHASE_COPY, &mut clock);

        Some(self.finish_frame(&result, attribution, self.pixels.clone()))
    }

    /// Wraps a drawn frame for the UI, with the camera and flight state it
    /// was drawn with.
    fn finish_frame(
        &mut self,
        result: &FrameResult,
        attribution: Option<String>,
        rgba: Vec<u8>,
    ) -> Frame {
        // While the map owns the camera, hand it back with the frame so the UI
        // can follow. `flying` also tells the UI when it has landed.
        //
        // The landing frame needs `report_camera` to carry it: `flight_id` is
        // cleared when the flight's end is picked up in the pump before this
        // render, so `flying` is already false here. Without it the UI's last
        // sample stays the mid-flight one — short of the destination, and
        // visibly so in the zoom.
        //
        // The camera is the one this frame drew, so it matches the picture.
        let flying = self.flight_id.is_some();
        let report = flying || std::mem::take(&mut self.report_camera);
        let camera = result
            .view
            .as_ref()
            .filter(|_| report)
            .map(|view| MapCamera::reported(&view.camera));
        if let Some(camera) = camera {
            self.camera = camera;
        }

        let (width, height) = self.size;
        Frame {
            width,
            height,
            rgba,
            #[cfg(shared_frames)]
            shared: None,
            attribution,
            camera,
            flying,
            flight: self.last_flight,
        }
    }

    /// Whether the map renders into a ring on the window's device.
    fn ring_attached(&self) -> bool {
        #[cfg(shared_frames)]
        return self.ring.is_some();
        #[cfg(not(shared_frames))]
        false
    }

    /// Takes the frame just drawn into the ring and holds it for the UI,
    /// which hands it back by dropping it.
    #[cfg(shared_frames)]
    fn acquire_shared(&mut self) -> Option<super::shared::SharedFrame> {
        let live = self.map.as_mut()?;
        let ring = self.ring.as_mut()?;
        let frame = match live.map.acquire_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(error) => {
                eprintln!("acquiring a frame failed: {error}");
                return None;
            }
        };
        let slot = frame.slot();
        let texture = ring.textures.get(slot)?.clone();
        ring.held[slot] = Some(frame);
        let (inbox, id) = (Arc::clone(&self.inbox), ring.id);
        Some(super::shared::SharedFrame::new(texture, move || {
            inbox.send(Command::Release { ring: id, slot });
        }))
    }

    /// Hands a slot the UI has finished with back to the map. The UI only
    /// lets go once the GPU has finished sampling it, so the map can draw into
    /// it straight away.
    #[cfg(shared_frames)]
    fn release(&mut self, ring: u64, slot: usize) {
        let (Some(live), Some(current)) = (&mut self.map, &mut self.ring) else {
            return;
        };
        // A frame of a replaced ring: the map was done with it already.
        if current.id != ring {
            return;
        }
        let Some(frame) = current.held.get_mut(slot).and_then(Option::take) else {
            return;
        };
        let sync = ConsumerSync::of(GpuSync::of(SyncKind::CpuComplete));
        if let Err(error) = live.map.release_frame(frame, sync) {
            eprintln!("handing a frame back failed: {}", error.error);
        }
        if std::mem::take(&mut self.stalled) {
            self.dirty = true;
        }
    }

    /// Starts rendering into a ring of textures on the window's device.
    #[cfg(shared_frames)]
    fn attach_ring(&mut self) -> Result<(), String> {
        let (Some(live), Some(gpu)) = (&mut self.map, &self.gpu) else {
            // `ensure_map` attaches it when it makes the map.
            return Ok(());
        };
        let (textures, borrowed) = ring_textures(gpu, self.size);
        let device = Device::webgpu(
            gpu.instance.clone(),
            gpu.device.clone(),
            gpu.queue.clone(),
            RING_FORMAT,
        );
        live.map
            .set_target(MapTarget::Borrowed {
                size: MapSize::new(self.size.0, self.size.1),
                ring: borrowed,
                device,
                // Slint draws on the very queue the map submits to, so a frame
                // is drawn before the window samples it without the map
                // waiting for the GPU: waiting held a frame at the window's
                // full size to 60 fps where the FFI's Metal made 100.
                producer_sync_kinds: SyncKinds::of(&[SyncKind::QueueOrder]),
            })
            .map_err(|error| error.to_string())?;
        self.ring = Some(new_ring(textures));
        self.stalled = false;
        Ok(())
    }

    /// Brings the render target to the current size.
    fn resize_target(&mut self) -> Result<(), String> {
        let Some(live) = &mut self.map else {
            return Ok(());
        };
        let size = MapSize::new(self.size.0, self.size.1);
        #[cfg(shared_frames)]
        if let (Some(ring), Some(gpu)) = (&mut self.ring, &self.gpu) {
            // A ring's textures have a fixed size, and the map takes new ones
            // only once none of the old is acquired. The UI's are given up:
            // the map never draws into a replaced texture again, and the
            // window keeps its own reference to the one on screen.
            for frame in ring.held.iter_mut().filter_map(Option::take) {
                if let Err(error) = live.map.discard_frame(frame) {
                    eprintln!("giving up a frame failed: {}", error.error);
                }
            }
            let (textures, borrowed) = ring_textures(gpu, self.size);
            live.map
                .set_ring(LogicalExtent::new(size, 1.0), borrowed)
                .map_err(|error| error.to_string())?;
            *ring = new_ring(textures);
            self.stalled = false;
            return Ok(());
        }
        live.map
            .resize(LogicalExtent::new(size, 1.0))
            .map_err(|error| error.to_string())
    }

    /// Starts a fly-to that is waiting, or otherwise puts the camera where the
    /// UI has it. The map drives its own camera while a flight is in the air.
    fn sync_camera(&mut self) {
        let Some(live) = &mut self.map else { return };
        if let Some((camera, duration_ms, _)) = self.pending_fly.take() {
            let update = CameraUpdate {
                mode: CameraUpdateMode::Fly,
                camera: camera_options(camera),
                animation: AnimationOptions {
                    duration: duration_ms.map(|ms| Duration::from_secs_f64(ms / 1000.0)),
                    ..Default::default()
                },
                ..Default::default()
            };
            live.flight = Some(live.map.update_camera(&update));
        } else if self.flight_id.is_none() {
            let update = CameraUpdate {
                mode: CameraUpdateMode::Jump,
                camera: camera_options(self.camera),
                ..Default::default()
            };
            live.map.update_camera(&update);
        }
    }

    /// Brings up the context and the map, loads the style and attaches the
    /// render target.
    fn ensure_map(&mut self) -> Option<()> {
        if self.context.is_none() {
            // A style of one's own may read anything; only the bundled one's
            // archives are known.
            if self.style_url.is_none() {
                super::cache::check(&super::cache::path(), &remote_archives());
            }
            let options = ContextOptions {
                // `None` is the platform's default: the APK's assets on Android.
                asset_path: asset_root().map(PathBuf::from),
                cache_path: Some(super::cache::path()),
                ..Default::default()
            };
            match mln_rs::context(&options) {
                Ok(context) => {
                    // Before any request goes out, which the style load starts.
                    super::bundled::install(&context);
                    self.context = Some(context);
                }
                Err(error) => {
                    eprintln!("creating the map context failed: {error}");
                    return None;
                }
            }
        }
        if self.map.is_some() {
            return Some(());
        }

        let context = self.context.as_ref()?;
        let (width, height) = self.size;
        let options = MapOptions {
            size: MapSize::new(width, height),
            pixel_ratio: 1.0,
            ..Default::default()
        };
        let mut map = match context.create_map(options) {
            Ok(map) => map,
            Err(error) => {
                eprintln!("creating the map failed: {error}");
                return None;
            }
        };
        let inbox = Arc::clone(&self.inbox);
        map.set_waker(Some(Arc::new(move || inbox.wake())));

        // Raise the pitch bound before any camera goes in: the map clamps at
        // 60 by default and would silently hold anything steeper.
        let bounds = BoundOptions {
            max_pitch: Some(MAX_PITCH),
            ..Default::default()
        };
        if let Err(error) = map.set_bounds(&bounds) {
            eprintln!("raising the pitch bound failed: {error}");
        }
        map.set_tile_options(&TileOptions {
            prefetch_zoom_delta: prefetch_zoom_delta(),
            lod_zoom_tolerance: Some(lod_zoom_tolerance()),
            ..Default::default()
        });
        set_style(&mut map, self.style_url.as_deref());

        let offscreen = MapTarget::Offscreen {
            size: MapSize::new(width, height),
            device: None,
        };
        if let Err(error) = map.set_target(offscreen) {
            eprintln!("attaching the render target failed: {error}");
            return None;
        }
        self.map = Some(Live {
            map,
            layers: false,
            style_loaded: false,
            style_light: serde_json::Map::new(),
            flight: None,
        });
        #[cfg(shared_frames)]
        if self.gpu.is_some()
            && let Err(error) = self.attach_ring()
        {
            eprintln!("rendering on the window's device failed: {error}; reading frames back");
            self.gpu = None;
        }
        Some(())
    }

    /// Brings the band layers up to date.
    ///
    /// The layers are created once and then their paint properties are set in
    /// place: every change to the layer set makes the map lay the building
    /// source's tiles out again, which sixteen times a frame starved tile
    /// loading outright. None of that applies to a property set.
    fn sync_bands(&mut self) {
        let Some(live) = &mut self.map else { return };
        // A layer naming a source the style has not loaded yet is rejected, and
        // `set_style` only starts the load.
        if !live.style_loaded {
            return;
        }
        if !live.layers {
            for slice in 0..SLICES {
                let json = building_layer_json(slice, 1, &building_layer_id(slice));
                if let Err(error) = live.map.add_style_layer_json(&json.to_string(), None) {
                    eprintln!("adding building layer {slice} failed: {error}");
                    return;
                }
            }
            live.layers = true;
            self.applied = [None; SLICES];
            self.applied_layout = None;
        }

        self.sync_slices();

        let layout = self.layout();
        let Some(live) = &mut self.map else { return };
        for slice in (0..SLICES).filter(|&slice| layout.shows(slice)) {
            let target = self.bands[slice];
            if self.applied[slice].is_some_and(|applied| applied.close_to(target)) {
                continue;
            }
            let id = building_layer_id(slice);
            let height = serde_json::json!(target.height).to_string();
            match live
                .map
                .set_style_layer_property(&id, "fill-extrusion-height", &height)
            {
                Ok(()) => self.applied[slice] = Some(target),
                Err(error) => eprintln!("updating building layer {slice} failed: {error}"),
            }
        }

        self.sync_palette();
    }

    /// Shows the skyline at the slice count that was asked for, or as rings
    /// in wave mode.
    ///
    /// The layer set never changes; what changes is which layers are visible
    /// and what each one's filter takes. A shown slice is widened to span the
    /// slices hidden behind it, so the skyline stays whole either way; in wave
    /// mode the first [`wave::RINGS`] layers take a ring each instead.
    fn sync_slices(&mut self) {
        let layout = self.layout();
        if self.applied_layout == Some(layout) {
            return;
        }
        let Some(live) = &mut self.map else { return };

        for slice in 0..SLICES {
            let id = building_layer_id(slice);
            let shown = layout.shows(slice);
            // Style-spec JSON, so the strings keep their quotes.
            let visibility = if shown { r#""visible""# } else { r#""none""# };
            if let Err(error) = live
                .map
                .set_style_layer_property(&id, "visibility", visibility)
            {
                eprintln!("showing building layer {slice} failed: {error}");
                return;
            }
            if !shown {
                continue;
            }
            let filter = layout.filter(slice);
            if let Err(error) =
                live.map
                    .set_style_layer_property(&id, "filter", &filter.to_string())
            {
                eprintln!("refiltering building layer {slice} failed: {error}");
                return;
            }
        }
        // A layer that was hidden kept whatever height it had, and a shown one
        // now covers a different span, so nothing that was applied still holds.
        self.applied = [None; SLICES];
        self.applied_layout = Some(layout);
    }

    fn layout(&self) -> Layout {
        match self.wave {
            Some(centre) => Layout::Rings(centre),
            None => Layout::Slices(self.slices),
        }
    }

    /// Recolours the band layers when the palette has changed.
    ///
    /// Sixteen property sets, and only on a change — the palette is switched by
    /// hand rather than animated, so this does nothing on almost every frame.
    fn sync_palette(&mut self) {
        let layout = self.layout();
        if self.applied_layout == Some(layout)
            && self
                .applied_palette
                .as_ref()
                .is_some_and(|applied| *applied == self.palette)
        {
            return;
        }
        let Some(live) = &mut self.map else { return };

        for slice in (0..SLICES).filter(|&slice| layout.shows(slice)) {
            let color = match &self.palette {
                Some(hues) => hsl_to_hex(hues[slice], PALETTE_SATURATION, PALETTE_LIGHTNESS),
                None => BUILDING_COLOR.to_owned(),
            };
            let color = serde_json::json!(color).to_string();
            if let Err(error) = live.map.set_style_layer_property(
                &building_layer_id(slice),
                "fill-extrusion-color",
                &color,
            ) {
                eprintln!("recolouring building layer {slice} failed: {error}");
                return;
            }
        }
        self.applied_palette = Some(self.palette.clone());
    }

    /// Sets the style's light when it has moved on.
    ///
    /// This is the web demo's `map.setLight({ color, intensity })`: the light
    /// is a root property of the style, set whole, so the music's colour and
    /// intensity are laid over whatever else the style's own light says.
    fn sync_light(&mut self) {
        let Some(live) = &mut self.map else { return };
        if !live.style_loaded {
            return;
        }
        if self
            .applied_light
            .is_some_and(|applied| applied.close_to(self.light))
        {
            return;
        }

        let mut light = live.style_light.clone();
        light.insert(
            "color".to_owned(),
            hsl_to_hex(self.light.hue, self.light.saturation, self.light.lightness).into(),
        );
        light.insert("intensity".to_owned(), self.light.intensity.into());
        let json = serde_json::Value::Object(light).to_string();
        if let Err(error) = live.map.set_style_root_property("light", &json) {
            eprintln!("setting the style light failed: {error}");
        }
        // Set even on a failure, to stop retrying every frame.
        self.applied_light = Some(self.light);
    }

    /// Collects what the style's sources say has to be credited.
    ///
    /// A source's attribution comes from its TileJSON, which is fetched after
    /// the style, so this keeps looking for a while rather than asking once.
    /// It runs from `pump` rather than `render` because a settled map stops
    /// drawing, and the attribution usually arrives after that — finding one
    /// asks for a frame to carry it.
    fn collect_attribution(&mut self) {
        if self.attribution.is_some() || self.attribution_attempts >= ATTRIBUTION_ATTEMPTS {
            return;
        }
        let Some(live) = &self.map else { return };
        if !live.style_loaded {
            return;
        }
        self.attribution_attempts += 1;

        let style = live.map.style();
        let mut credits: Vec<String> = Vec::new();
        for source in style.sources().iter() {
            let Some(html) = live.map.registry().source_attribution(source) else {
                continue;
            };
            let text = attribution_text(&html);
            if !text.is_empty() && !credits.contains(&text) {
                credits.push(text);
            }
        }
        if credits.is_empty() {
            return;
        }
        self.attribution = Some(credits.join(" · "));
        // Nothing else may be pending, and a frame is what carries it.
        self.mark_dirty();
    }
}

/// Render thread body: take whatever has arrived, let the map catch up, then
/// render at most one frame per pass.
fn render_thread(
    size: (u32, u32),
    share: bool,
    inbox: Arc<Inbox>,
    frames: SyncSender<Frame>,
    rendered: &AtomicU64,
    on_frame: &dyn Fn(),
) {
    let mut engine = Engine::with_inbox(size, Arc::clone(&inbox));
    engine.share = share;
    loop {
        // Only park when there is nothing to draw.
        if !engine.wants_frame() {
            inbox.wait(engine.next_deadline());
        }
        let (commands, closed) = inbox.take();
        if closed {
            break;
        }
        for command in commands {
            engine.apply(command);
        }

        engine.pump(None);
        if !engine.wants_frame() {
            continue;
        }
        if let Some(frame) = engine.render() {
            rendered.fetch_add(1, Ordering::Relaxed);
            // Drop the frame rather than stall if the UI has not consumed the
            // previous one yet.
            let carried_camera = frame.camera.is_some();
            match frames.try_send(frame) {
                Ok(()) => on_frame(),
                // A dropped frame is no loss on its own, but the camera it was
                // carrying is: nothing else will tell the UI where the map
                // stopped.
                Err(_) if carried_camera => engine.request_camera_report(),
                Err(_) => {}
            }
        }
    }
    // The map goes before the context, which flushes the tile cache once its
    // last map has gone.
    engine.map = None;
    engine.context = None;
}

/// The pixel format of the ring's textures, which `slint::Image` takes.
#[cfg(shared_frames)]
const RING_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A ring's worth of textures of `size` on the window's device, and the same
/// textures as the map borrows them.
#[cfg(shared_frames)]
fn ring_textures(gpu: &super::shared::Gpu, size: (u32, u32)) -> (Vec<wgpu::Texture>, BorrowedRing) {
    let descriptor = wgpu::TextureDescriptor {
        label: Some("map frame"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: RING_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    };
    let textures: Vec<_> = (0..super::shared::RING_DEPTH)
        .map(|_| gpu.device.create_texture(&descriptor))
        .collect();
    let borrowed = BorrowedRing::webgpu(mln_rs::mln_webgpu::BorrowedTextures {
        textures: textures.clone(),
        size: mln_rs::mln_gfx::Size::new(size.0, size.1),
        depth_textures: Vec::new(),
    });
    (textures, borrowed)
}

#[cfg(shared_frames)]
fn new_ring(textures: Vec<wgpu::Texture>) -> Ring {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    Ring {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        held: (0..textures.len()).map(|_| None).collect(),
        textures,
    }
}

/// The style's own light, as an object to lay the music's over.
fn style_light(map: &Map) -> serde_json::Map<String, serde_json::Value> {
    map.style_root_property("light")
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .and_then(|value: serde_json::Value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Where a pinch has zoomed to, from the zoom it started at and the gesture's
/// cumulative scale.
///
/// Doubling the distance between the fingers is one zoom level. Zoom is already
/// a log scale — each level halves the ground a pixel covers — so a factor maps
/// onto it by its logarithm and the two line up exactly, which is what makes
/// the map feel like it is being pulled by the fingers rather than driven.
///
/// A scale of zero or less is not a gesture that happened; the fingers cannot
/// meet, and a zero would take the logarithm to negative infinity.
fn pinched_zoom(from: f64, scale: f32) -> Option<f64> {
    (scale > 0.0).then(|| from + f64::from(scale).log2())
}

/// Spreads `BINS` frequency levels across `shown` height slices.
///
/// Linear interpolation rather than repeating each band `shown / BINS` times:
/// repeating gives four identical slices in a row and the skyline comes out as
/// steps, which is the thing a finer cut was supposed to remove. The ends are
/// pinned to the first and last band so the full range is used.
fn slice_levels(levels: &[f32; BINS], shown: usize) -> Vec<f32> {
    if shown <= 1 {
        return vec![levels[0]; shown];
    }
    (0..shown)
        .map(|slot| {
            let position = slot as f32 * (BINS - 1) as f32 / (shown - 1) as f32;
            let low = position.floor() as usize;
            let high = (low + 1).min(BINS - 1);
            let fraction = position - low as f32;
            levels[low] * (1.0 - fraction) + levels[high] * fraction
        })
        .collect()
}

/// What the building layers are cut by: height, into a number of slices, or
/// distance, into rings around a centre.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    Slices(usize),
    Rings((f64, f64)),
}

impl Layout {
    /// Whether layer `slice` is drawn.
    fn shows(self, slice: usize) -> bool {
        match self {
            Layout::Slices(slices) => slice.is_multiple_of(SLICES / slices),
            Layout::Rings(_) => slice < wave::RINGS,
        }
    }

    /// The filter layer `slice` draws with, when it is shown.
    fn filter(self, slice: usize) -> serde_json::Value {
        match self {
            Layout::Slices(slices) => building_layer_filter(slice, SLICES / slices),
            Layout::Rings(centre) => wave::ring_filter(slice, centre),
        }
    }
}

fn building_layer_id(slice: usize) -> String {
    format!("3d-buildings-{slice}")
}

/// Builds the style-spec JSON for one band's extrusion layer. Each band filters
/// buildings by their true height so the skyline is split into `BINS` slices,
/// exactly as the web demo did.
///
/// The paint values here are only the resting state; the animation sets them in
/// place with `set_layer_property`.
fn building_layer_json(slice: usize, span: usize, id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "type": "fill-extrusion",
        "source": BUILDING_SOURCE,
        "source-layer": BUILDING_SOURCE_LAYER,
        "filter": building_layer_filter(slice, span),
        "paint": {
            "fill-extrusion-color": BUILDING_COLOR,
            "fill-extrusion-height": Band::default().height,
            "fill-extrusion-opacity": 0.6,
        },
    })
}

/// The height range one layer draws: `span` slices starting at `slice`.
fn building_layer_filter(slice: usize, span: usize) -> serde_json::Value {
    let width = MAX_BUILDING_HEIGHT / SLICES as f64;
    let low = slice as f64 * width;
    let high = ((slice + span).min(SLICES)) as f64 * width;
    serde_json::json!([
        "all",
        [">", "render_height", low],
        ["<=", "render_height", high]
    ])
}

// A band's colour is set in place by `sync_palette` rather than baked into the
// layer above, so switching palettes costs sixteen property sets and no layer
// churn.

/// `h` in degrees, `s` and `l` in percent.
fn hsl_to_hex(h: f64, s: f64, l: f64) -> String {
    let s = (s / 100.0).clamp(0.0, 1.0);
    let l = (l / 100.0).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to_byte = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    format!("#{:02x}{:02x}{:02x}", to_byte(r), to_byte(g), to_byte(b))
}

fn safe_size(size: Size) -> (u32, u32) {
    let scale = render_scale();
    (
        ((size.width as f64 * scale) as u32).max(1),
        ((size.height as f64 * scale) as u32).max(1),
    )
}

/// What fraction of the map's on-screen size to render at, before Slint scales
/// the frame back up to fill it.
///
/// Everything the map costs scales with the pixels it covers, and on a large
/// display that dominates. At 1920x1200 the map ran at 9.8 fps under the band
/// animation; at 0.67 (1280x800) the same work ran at 20.4, and the tile layout
/// a rewrite triggers got cheaper too, since it follows the viewport. The frame
/// is upscaled, so the map goes soft — which is why this is off by default and
/// left to whoever knows what their display and GPU are worth.
///
/// `OSM_SOUND_DEMO_RENDER_SCALE`, clamped to something sane.
fn render_scale() -> f64 {
    static SCALE: OnceLock<f64> = OnceLock::new();
    *SCALE.get_or_init(|| {
        std::env::var("OSM_SOUND_DEMO_RENDER_SCALE")
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .unwrap_or(1.0)
            .clamp(0.25, 1.0)
    })
}

impl MapCamera {
    /// The camera the map reported.
    fn reported(camera: &Camera) -> Self {
        Self {
            lat: camera.center.latitude(),
            lon: camera.center.longitude(),
            zoom: camera.zoom,
            bearing: camera.bearing,
            pitch: camera.pitch,
        }
    }
}

/// Whether a frame is allowed to end the flight the UI believes is in the air.
///
/// Only a frame the render thread drew *after* taking the fly-to on can say it
/// is over. Frames are produced continuously, so one drawn between `fly_to`
/// sending its command and the render thread applying it still reports
/// `flying: false` — and believing it un-suppresses the bearing animation,
/// which then pushes an absolute camera and cancels the flight a tick after it
/// started. That leaves the map at the old zoom, which is what the bug looked
/// like from the outside, and only while a track played, because that is when
/// the animation is running.
fn frame_ends_flight(frame_flight: Option<u64>, frame_flying: bool, waiting_for: u64) -> bool {
    !frame_flying && frame_flight == Some(waiting_for)
}

/// Plain text from an attribution, which the style spec allows to be HTML.
///
/// Slint has no rich text to hand here, and a link is no use on a backdrop
/// nobody clicks, so the markup is dropped and the words kept.
fn attribution_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut entity: Option<String> = None;
    for character in html.chars() {
        match (in_tag, &mut entity, character) {
            (false, _, '<') => in_tag = true,
            (true, _, '>') => in_tag = false,
            (true, _, _) => {}
            (false, slot @ None, '&') => *slot = Some(String::new()),
            (false, Some(name), ';') => {
                text.push_str(&decode_entity(name));
                entity = None;
            }
            // An unterminated entity is just text after all.
            (false, Some(name), _) if name.len() > 8 => {
                text.push('&');
                text.push_str(name);
                text.push(character);
                entity = None;
            }
            (false, Some(name), _) => name.push(character),
            (false, None, _) => text.push(character),
        }
    }
    if let Some(name) = entity {
        text.push('&');
        text.push_str(&name);
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entity(name: &str) -> String {
    match name {
        "copy" => "©".to_owned(),
        "amp" => "&".to_owned(),
        "lt" => "<".to_owned(),
        "gt" => ">".to_owned(),
        "quot" => "\"".to_owned(),
        "apos" | "#39" => "'".to_owned(),
        "nbsp" => " ".to_owned(),
        other => format!("&{other};"),
    }
}

/// The camera as the map takes it.
fn camera_options(camera: MapCamera) -> CameraOptions {
    CameraOptions {
        center: LatLng::new(camera.lat, camera.lon).ok(),
        zoom: Some(camera.zoom),
        bearing: Some(camera.bearing),
        pitch: Some(camera.pitch),
        ..Default::default()
    }
}

fn clamp_zoom(zoom: f64) -> f64 {
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

fn clamp_pitch(pitch: f64) -> f64 {
    pitch.clamp(MIN_PITCH, MAX_PITCH)
}

fn clamp_lat(lat: f64) -> f64 {
    lat.clamp(-MAX_ABS_LAT, MAX_ABS_LAT)
}

fn normalize_lon(lon: f64) -> f64 {
    let wrapped = (lon + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 { 180.0 } else { wrapped }
}

fn normalize_bearing(bearing: f64) -> f64 {
    bearing.rem_euclid(360.0)
}

fn degrees_per_pixel(zoom: f64, lat: f64) -> (f64, f64) {
    let scale = 256.0 * 2.0_f64.powf(zoom);
    let lon_per_px = 360.0 / scale;
    let lat_per_px = lon_per_px * lat.to_radians().cos().abs().max(0.1);
    (lon_per_px, lat_per_px)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// How long each settle pass gives the runtime. Generous next to the app's
    /// `PUMP_BUDGET`, because a test starts with a cold cache and the style and
    /// its first tiles have to come over the network.
    const SETTLE_PUMP: Duration = Duration::from_millis(50);

    /// How long a settle runs. Wall clock, not a frame count: what it is
    /// waiting for is the network, and a frame count measures the GPU. Ninety
    /// frames is four seconds against a cold cache and eight hundredths of a
    /// second against a warm one, so counting frames made these tests pass or
    /// fail on whether the last run had left the buildings lying around.
    const SETTLE_DEADLINE: Duration = Duration::from_secs(10);

    /// Size the timing probes render at, `OSM_SOUND_DEMO_RENDER_SIZE` as
    /// `<width>x<height>`.
    fn probe_size() -> (u32, u32) {
        let Some(value) = std::env::var_os("OSM_SOUND_DEMO_RENDER_SIZE") else {
            return (960, 640);
        };
        let value = value.to_string_lossy().into_owned();
        let (width, height) = value.split_once('x').expect("<width>x<height>");
        (
            width.trim().parse().expect("width"),
            height.trim().parse().expect("height"),
        )
    }

    fn controller_at(lon: f64, lat: f64, zoom: f64) -> CameraController {
        let mut controller = CameraController::default();
        controller.jump_for_test(lon, lat, zoom);
        controller
    }

    #[test]
    fn bundled_sources_are_local_only_when_downloaded() {
        let style: serde_json::Value = serde_json::from_str(&bundled_style()).unwrap();
        let sources = style["sources"].as_object().unwrap();
        assert_eq!(sources.len(), 3);
        for (id, source) in sources {
            let url = source["url"].as_str().unwrap();
            if let Some(path) = url.strip_prefix(LOCAL_PMTILES) {
                let root = asset_root().expect("local only where there is an asset root");
                assert!(Path::new(root).join(path).is_file(), "{id}: {url}");
            } else {
                let name = url.strip_prefix(REMOTE_PMTILES).expect(url);
                let local = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("pmtiles")
                    .join(name);
                assert!(
                    asset_root().is_none() || !local.is_file(),
                    "{id} went to the server with {} on disk",
                    local.display()
                );
            }
        }
    }

    #[test]
    fn attribution_html_becomes_plain_text() {
        // What tile.openstreetmap.jp's TileJSON actually carries.
        let html = "<a href=\"https://www.openmaptiles.org/\" target=\"_blank\">\
                    &copy; OpenMapTiles</a> \
                    <a href=\"https://www.openstreetmap.org/copyright\" target=\"_blank\">\
                    &copy; OpenStreetMap contributors</a>";
        assert_eq!(
            attribution_text(html),
            "© OpenMapTiles © OpenStreetMap contributors"
        );
    }

    #[test]
    fn attribution_text_survives_awkward_markup() {
        // Plain text passes through, and whitespace is collapsed.
        assert_eq!(attribution_text("  © Someone   Else  "), "© Someone Else");
        // The entities the spec's examples use.
        assert_eq!(
            attribution_text("&copy; A &amp; B &lt;tag&gt; &quot;q&quot;"),
            "© A & B <tag> \"q\""
        );
        // An unknown entity is left alone rather than swallowed.
        assert_eq!(attribution_text("&reg; Thing"), "&reg; Thing");
        // A stray ampersand is text, not the start of anything.
        assert_eq!(attribution_text("Rock & Roll Maps"), "Rock & Roll Maps");
        // An unterminated entity at the end is text too.
        assert_eq!(attribution_text("Maps &copy"), "Maps &copy");
        assert_eq!(attribution_text(""), "");
        assert_eq!(attribution_text("<a href=\"#\"></a>"), "");
    }

    #[test]
    fn normalize_longitude_wraps_to_expected_range() {
        assert_eq!(normalize_lon(190.0), -170.0);
        assert_eq!(normalize_lon(-190.0), 170.0);
    }

    #[test]
    fn normalize_bearing_wraps_positively() {
        assert_eq!(normalize_bearing(450.0), 90.0);
        assert_eq!(normalize_bearing(-90.0), 270.0);
    }

    #[test]
    fn drag_with_zero_bearing_matches_screen_direction() {
        let mut controller = controller_at(0.0, 0.0, 1.0);
        controller.drag_state = Some(DragState { x: 100.0, y: 100.0 });
        assert!(controller.mouse_moved(110.0, 90.0));
        assert!(controller.camera.lon < 0.0);
        assert!(controller.camera.lat < 0.0);
    }

    #[test]
    fn drag_is_rotated_by_bearing() {
        let mut controller = controller_at(0.0, 0.0, 1.0);
        controller.camera.bearing = 90.0;
        controller.drag_state = Some(DragState { x: 100.0, y: 100.0 });
        assert!(controller.mouse_moved(110.0, 100.0));
        // Dragging right with the map rotated a quarter turn moves the centre
        // along the north/south axis instead of east/west.
        assert!(controller.camera.lat > 0.0);
        assert!(controller.camera.lon.abs() < 1e-9);
    }

    #[test]
    fn drag_without_a_press_is_ignored() {
        let mut controller = controller_at(0.0, 0.0, 1.0);
        assert!(!controller.mouse_moved(110.0, 90.0));
        assert_eq!(controller.camera, controller_at(0.0, 0.0, 1.0).camera);
    }

    #[test]
    fn stick_pan_matches_a_drag_of_the_same_delta() {
        let mut dragged = controller_at(139.0, 35.0, 12.0);
        dragged.drag_state = Some(DragState { x: 0.0, y: 0.0 });
        dragged.mouse_moved(12.0, -7.0);

        let mut panned = controller_at(139.0, 35.0, 12.0);
        panned.pan_by(12.0, -7.0);

        assert_eq!(dragged.camera, panned.camera);
    }

    #[test]
    fn stick_pan_follows_the_bearing_on_screen() {
        let mut controller = controller_at(0.0, 0.0, 4.0);
        controller.boost = CameraBoost {
            bearing: 90.0,
            ..CameraBoost::default()
        };
        controller.pan_by(10.0, 0.0);
        // A quarter turn on screen sends a sideways pan north/south instead.
        assert!(controller.camera.lat > 0.0, "{:?}", controller.camera);
        assert!(
            controller.camera.lon.abs() < 1e-9,
            "{:?}",
            controller.camera
        );
    }

    #[test]
    fn a_boost_shifts_the_camera_on_screen_without_moving_the_base() {
        let mut controller = controller_at(139.0, 35.0, 16.0);
        controller.camera.bearing = 10.0;
        controller.boost = CameraBoost {
            zoom: -2.0,
            pitch: -30.0,
            bearing: 100.0,
        };
        let view = controller.effective();
        assert_eq!(view.zoom, 14.0);
        assert_eq!(view.pitch, DEFAULT_PITCH - 30.0);
        assert_eq!(view.bearing, 110.0);
        // The user's own camera is untouched, so the effect decays cleanly.
        assert_eq!(controller.camera.zoom, 16.0);
        assert_eq!(controller.camera.bearing, 10.0);

        // Boosts are clamped to what the map can actually show.
        controller.boost = CameraBoost {
            zoom: 50.0,
            pitch: 90.0,
            bearing: 0.0,
        };
        let view = controller.effective();
        assert_eq!(view.zoom, MAX_ZOOM);
        assert_eq!(view.pitch, MAX_PITCH);
    }

    #[test]
    fn wheel_zoom_is_clamped() {
        let mut controller = controller_at(0.0, 0.0, MAX_ZOOM);
        controller.wheel_zoomed(-120.0);
        assert_eq!(controller.camera.zoom, MAX_ZOOM);

        let mut controller = controller_at(0.0, 0.0, MIN_ZOOM);
        controller.wheel_zoomed(120.0);
        assert_eq!(controller.camera.zoom, MIN_ZOOM);
    }

    #[test]
    fn hsl_conversion_matches_known_colors() {
        assert_eq!(hsl_to_hex(0.0, 100.0, 50.0), "#ff0000");
        assert_eq!(hsl_to_hex(120.0, 100.0, 50.0), "#00ff00");
        assert_eq!(hsl_to_hex(240.0, 100.0, 50.0), "#0000ff");
        assert_eq!(hsl_to_hex(0.0, 0.0, 100.0), "#ffffff");
    }

    #[test]
    fn the_buildings_are_flat_grey() {
        // The style's light colours the scene, as it did in the web demo, so
        // the buildings themselves must not be tinted per band.
        let json = building_layer_json(3, 1, "a");
        assert_eq!(
            json["paint"]["fill-extrusion-color"],
            serde_json::json!(BUILDING_COLOR)
        );
    }

    #[test]
    fn a_pinch_maps_a_doubling_onto_one_zoom_level() {
        // The gesture starts at 1.0 and the map must not move for it.
        assert_eq!(pinched_zoom(12.0, 1.0), Some(12.0));
        // Fingers twice as far apart, one level in; half as far, one level out.
        assert_eq!(pinched_zoom(12.0, 2.0), Some(13.0));
        assert_eq!(pinched_zoom(12.0, 0.5), Some(11.0));
        assert_eq!(pinched_zoom(12.0, 4.0), Some(14.0));
    }

    #[test]
    fn a_pinch_that_could_not_have_happened_moves_nothing() {
        // Zero would take the logarithm to negative infinity and the clamp
        // would land the map at the minimum zoom, which is not what a pinch
        // that never happened should do.
        assert_eq!(pinched_zoom(12.0, 0.0), None);
        assert_eq!(pinched_zoom(12.0, -1.0), None);
    }

    #[test]
    fn the_levels_land_unchanged_when_a_slice_is_a_band() {
        let levels: [f32; BINS] = std::array::from_fn(|band| band as f32 / BINS as f32);
        let spread = slice_levels(&levels, BINS);
        assert_eq!(spread, levels.to_vec());
    }

    #[test]
    fn a_finer_cut_interpolates_between_the_bands() {
        let levels: [f32; BINS] = std::array::from_fn(|band| band as f32);
        let spread = slice_levels(&levels, SLICES);
        assert_eq!(spread.len(), SLICES);

        // Pinned at both ends, so the full range of the spectrum is used.
        assert_eq!(spread[0], levels[0]);
        assert_eq!(spread[SLICES - 1], levels[BINS - 1]);

        // Between them it rises smoothly rather than in steps of four, which is
        // the whole point of interpolating instead of repeating each band.
        assert!(
            spread.windows(2).all(|pair| pair[1] > pair[0]),
            "not strictly rising: {spread:?}"
        );
        let step = spread[1] - spread[0];
        assert!(
            spread
                .windows(2)
                .all(|pair| (pair[1] - pair[0] - step).abs() < 1e-5),
            "a ramp should rise evenly: {spread:?}"
        );
    }

    #[test]
    fn building_layer_slices_cover_the_height_range() {
        let first = building_layer_json(0, 1, "a");
        let last = building_layer_json(SLICES - 1, 1, "b");
        assert_eq!(first["filter"][1][2], serde_json::json!(0.0));
        assert_eq!(last["filter"][2][2], serde_json::json!(MAX_BUILDING_HEIGHT));
    }

    #[test]
    fn a_coarse_mode_covers_the_same_range_with_fewer_layers() {
        // Every shown layer widens to span the ones hidden behind it, so the
        // skyline has no gaps at either setting.
        for mode in SLICE_MODES {
            let step = SLICES / mode;
            let mut edge = 0.0;
            for slice in (0..SLICES).step_by(step) {
                let filter = building_layer_filter(slice, step);
                assert_eq!(
                    filter[1][2],
                    serde_json::json!(edge),
                    "slice {slice} of {mode}"
                );
                edge = filter[2][2].as_f64().expect("an upper edge");
            }
            assert_eq!(edge, MAX_BUILDING_HEIGHT, "{mode} slices stop short");
        }
    }

    #[test]
    fn the_building_layers_use_constant_paint() {
        let json = building_layer_json(3, 1, "a");
        let paint = &json["paint"];
        // Data-driven paint (a `step` / `get` expression) would be re-evaluated
        // per building every frame and costs about twenty times as much.
        assert!(paint["fill-extrusion-height"].is_number(), "{paint}");
        assert!(paint["fill-extrusion-color"].is_string(), "{paint}");
    }

    #[test]
    fn a_stale_frame_cannot_end_a_flight() {
        // Drawn before the fly-to reached the render thread: it belongs to the
        // flight before this one, or to none at all.
        assert!(!frame_ends_flight(None, false, 1));
        assert!(!frame_ends_flight(Some(0), false, 1));
        // In the air, so not over whatever it says about the flight.
        assert!(!frame_ends_flight(Some(1), true, 1));
        // Drawn after the command landed, and reporting the flight done.
        assert!(frame_ends_flight(Some(1), false, 1));
        // Still true for later frames, so a dropped landing frame is not the
        // only chance the UI gets.
        assert!(frame_ends_flight(Some(1), false, 1));
    }

    #[test]
    fn nearby_bands_do_not_trigger_a_layer_rebuild() {
        let base = Band { height: 100.0 };
        assert!(base.close_to(Band { height: 101.0 }));
        assert!(!base.close_to(Band { height: 110.0 }));
    }

    /// Opt-in: the map flies the camera itself, so check that a
    /// fly-to actually arrives and reports that it finished.
    #[test]
    fn a_fly_to_reaches_its_destination() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            eprintln!("skipped: set OSM_SOUND_DEMO_RENDERER_TESTS=1 to run");
            return;
        }
        // Generous: the loop has to cover the flight in wall-clock time.
        const PATIENCE: u32 = 4000;
        let target = MapCamera {
            lat: 34.7034131,
            lon: 135.4975879,
            zoom: 12.0,
            ..MapCamera::default()
        };

        let mut engine = Engine::new((480, 360));
        // Let the map come up before asking it to travel.
        for _ in 0..30 {
            engine.pump(Some(SETTLE_PUMP));
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        engine.apply(Command::FlyTo {
            camera: target,
            duration_ms: Some(800.0),
            id: 7,
        });

        let mut moved_midway = false;
        let mut landed_after = None;
        let mut landing = None;
        for frame in 0..PATIENCE {
            engine.pump(Some(Duration::from_millis(4)));
            let Some(rendered) = engine.render() else {
                continue;
            };
            // The map reports its own camera while it is in the air.
            if rendered.flying {
                if let Some(camera) = rendered.camera {
                    // Somewhere between the start and the destination.
                    if camera.lon < MapCamera::default().lon - 0.5 && camera.lon > target.lon + 0.5
                    {
                        moved_midway = true;
                    }
                }
            } else if engine.flight_id.is_none() {
                landed_after = Some(frame);
                landing = Some(rendered);
                break;
            }
        }

        let frames = landed_after.unwrap_or_else(|| {
            panic!(
                "the fly-to never finished: flight_id {:?}, camera {:?}",
                engine.flight_id, engine.camera
            )
        });
        eprintln!("flew in {frames} frames, midway sample seen: {moved_midway}");
        let landing = landing.expect("the landing frame");
        // The engine knowing where it landed is not enough: the UI only ever
        // learns the camera from a frame, so the destination has to be on the
        // one that reports the flight over.
        let reported = landing
            .camera
            .expect("the landing frame reports where the map stopped");
        assert!(
            (reported.zoom - target.zoom).abs() < 0.01,
            "the landing frame reported zoom {}, wanted {}",
            reported.zoom,
            target.zoom
        );
        assert!(
            moved_midway,
            "the camera jumped rather than flying: no midway position was reported"
        );
        assert!(
            (engine.camera.lat - target.lat).abs() < 0.01
                && (engine.camera.lon - target.lon).abs() < 0.01,
            "landed at {:?}, wanted {target:?}",
            engine.camera
        );
        // The zoom is part of the destination: landing over the right place at
        // the wrong scale is still the wrong camera.
        assert!(
            (engine.camera.zoom - target.zoom).abs() < 0.01,
            "landed at zoom {}, wanted {}",
            engine.camera.zoom,
            target.zoom
        );
    }

    /// Opt-in: an absolute camera from the UI has to take the wheel back.
    #[test]
    fn a_camera_command_cancels_a_fly_to() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            return;
        }
        let mut engine = Engine::new((480, 360));
        for _ in 0..30 {
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        engine.apply(Command::FlyTo {
            camera: MapCamera {
                lat: -1.279803,
                lon: 36.816647,
                zoom: 12.0,
                ..MapCamera::default()
            },
            duration_ms: Some(6000.0),
            id: 11,
        });
        engine.render().expect("a frame starts the flight");
        assert!(engine.flight_id.is_some(), "the flight never started");

        let taken_back = MapCamera {
            lat: 43.06868,
            lon: 141.35079,
            ..MapCamera::default()
        };
        engine.apply(Command::Camera(taken_back));
        assert!(engine.flight_id.is_none(), "the flight was not cancelled");

        engine.render().expect("a frame after the cancel");
        assert!(
            (engine.camera.lon - taken_back.lon).abs() < 0.01,
            "the map kept flying: {:?}",
            engine.camera
        );
    }

    /// Opt-in: drives the real renderer to confirm that swapping a band's
    /// extrusion layer actually changes the rendered image. Needs the network
    /// for tiles, and a graphics device.
    #[test]
    fn band_heights_change_the_rendered_image() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            eprintln!("skipped: set OSM_SOUND_DEMO_RENDERER_TESTS=1 to run");
            return;
        }

        let mut engine = Engine::new((480, 360));
        // Continuous mode draws whatever has loaded so far, so let the tiles
        // arrive before comparing anything. Pumping is what makes them arrive:
        // the style load and every tile finish on the runtime, so a loop that
        // only renders draws an empty map for as long as it runs.
        let settle = |engine: &mut Engine| {
            let started = Instant::now();
            let mut last = None;
            while started.elapsed() < SETTLE_DEADLINE {
                engine.pump(Some(SETTLE_PUMP));
                engine.mark_dirty();
                last = engine.render();
            }
            last.expect("a frame renders")
        };

        let flat = settle(&mut engine);
        assert!(
            flat.rgba.iter().any(|byte| *byte != 0),
            "the renderer never produced an image"
        );

        engine.apply(Command::Bands(Box::new([Band { height: 220.0 }; SLICES])));
        let tall = settle(&mut engine);

        assert_eq!((flat.width, flat.height), (tall.width, tall.height));
        let changed = flat
            .rgba
            .iter()
            .zip(tall.rgba.iter())
            .filter(|(a, b)| a != b)
            .count();
        let ratio = changed as f64 / flat.rgba.len() as f64;
        eprintln!("{:.1}% of the subpixels changed", ratio * 100.0);
        assert!(
            ratio > 0.05,
            "raising every band barely changed the image ({ratio})"
        );
    }

    /// Opt-in: confirms the rings' `distance` filters reach the buildings —
    /// that the map evaluates them against building polygons — and
    /// that they cut the buildings by distance: raising the outer rings changes
    /// a different part of the image from raising the inner ones.
    #[test]
    fn wave_rings_cut_the_buildings_by_distance() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            eprintln!("skipped: set OSM_SOUND_DEMO_RENDERER_TESTS=1 to run");
            return;
        }

        let mut engine = Engine::new((480, 360));
        let settle = |engine: &mut Engine| {
            let started = Instant::now();
            let mut last = None;
            while started.elapsed() < SETTLE_DEADLINE {
                engine.pump(Some(SETTLE_PUMP));
                engine.mark_dirty();
                last = engine.render();
            }
            last.expect("a frame renders")
        };
        let changed = |a: &Frame, b: &Frame| {
            let changed = a
                .rgba
                .iter()
                .zip(b.rgba.iter())
                .filter(|(a, b)| a != b)
                .count();
            changed as f64 / a.rgba.len() as f64
        };
        let raised = |rings: std::ops::Range<usize>| {
            let mut bands = [Band::default(); SLICES];
            for band in &mut bands[rings] {
                band.height = 220.0;
            }
            Command::Bands(Box::new(bands))
        };

        let camera = MapCamera::default();
        engine.apply(Command::Wave(Some((camera.lon, camera.lat))));
        let flat = settle(&mut engine);

        engine.apply(raised(0..3));
        let inner = settle(&mut engine);
        engine.apply(raised(3..wave::RINGS));
        let outer = settle(&mut engine);

        let inner_changed = changed(&flat, &inner);
        let outer_changed = changed(&flat, &outer);
        let between = changed(&inner, &outer);
        eprintln!(
            "inner rings: {:.1}%, outer rings: {:.1}%, between them: {:.1}%",
            inner_changed * 100.0,
            outer_changed * 100.0,
            between * 100.0
        );
        assert!(
            inner_changed > 0.02,
            "the inner rings drew nothing ({inner_changed})"
        );
        assert!(
            outer_changed > 0.02,
            "the outer rings drew nothing ({outer_changed})"
        );
        assert!(
            between > 0.02,
            "the inner and outer rings drew the same ({between})"
        );
    }

    /// Opt-in: confirms a palette actually reaches the buildings.
    ///
    /// The style underneath is toner and the buildings' resting colour is grey,
    /// so the map is very nearly monochrome until something colours it. That
    /// makes "how many pixels have a colour at all" a direct reading of whether
    /// the palette landed, rather than the weaker "the image changed".
    #[test]
    fn a_palette_colours_the_buildings() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            eprintln!("skipped: set OSM_SOUND_DEMO_RENDERER_TESTS=1 to run");
            return;
        }

        let mut engine = Engine::new((480, 360));
        let settle = |engine: &mut Engine| {
            let started = Instant::now();
            let mut last = None;
            while started.elapsed() < SETTLE_DEADLINE {
                engine.pump(Some(SETTLE_PUMP));
                engine.mark_dirty();
                last = engine.render();
            }
            last.expect("a frame renders")
        };

        // Raised first, so the buildings are worth colouring in.
        engine.apply(Command::Bands(Box::new([Band { height: 220.0 }; SLICES])));
        let grey = settle(&mut engine);

        let hues: [f64; SLICES] =
            std::array::from_fn(|slice| slice as f64 * (360.0 / SLICES as f64));
        engine.apply(Command::Palette(Some(Box::new(hues))));
        // The white light the painted mode uses; see `PALETTE_LIGHT`.
        engine.apply(Command::Light(Light {
            hue: 0.0,
            saturation: 0.0,
            lightness: 100.0,
            intensity: 0.5,
        }));
        let painted = settle(&mut engine);

        let before = coloured_fraction(&grey.rgba);
        let after = coloured_fraction(&painted.rgba);
        eprintln!("coloured subpixels: {before:.3} grey, {after:.3} painted");
        assert!(
            after > before * 3.0 && after > 0.02,
            "the palette did not colour the map ({before} -> {after})"
        );

        // Colour alone is not enough: with no light every face of every
        // building takes the same value and neighbours in one height band merge
        // into a single block. The light is what separates them, and it must do
        // that without washing the colour back out.
        let shades = distinct_colours(&painted.rgba);
        eprintln!("distinct shades: {shades}");
        assert!(
            shades > BINS * 20,
            "the painted skyline is flat, not shaded ({shades} shades)"
        );

        // And back: the buildings return to the grey the light tints.
        engine.apply(Command::Palette(None));
        let returned = coloured_fraction(&settle(&mut engine).rgba);
        assert!(
            returned < after / 2.0,
            "clearing the palette left the map coloured ({after} -> {returned})"
        );
    }

    /// How many distinct colours the frame holds, quantised so noise does not
    /// count. Flat-lit buildings give one shade per band; shaded ones give a
    /// spread, which is what tells one face from the next.
    fn distinct_colours(rgba: &[u8]) -> usize {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| (pixel[0] >> 3, pixel[1] >> 3, pixel[2] >> 3))
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    /// The fraction of a frame that has a colour rather than a shade of grey.
    fn coloured_fraction(rgba: &[u8]) -> f64 {
        let pixels = rgba.as_chunks::<4>().0;
        if pixels.is_empty() {
            return 0.0;
        }
        let coloured = pixels
            .iter()
            .filter(|pixel| {
                let high = pixel[0].max(pixel[1]).max(pixel[2]);
                let low = pixel[0].min(pixel[1]).min(pixel[2]);
                // Grey has every channel equal; anything with a real spread
                // between them is a colour.
                high.saturating_sub(low) > 24
            })
            .count();
        coloured as f64 / pixels.len() as f64
    }

    /// What `prefetch_zoom_delta` buys and what it costs.
    ///
    /// The frame-rate probe below holds the camera in one place, so the tile
    /// cover never changes and prefetching never happens: it only fires when
    /// the map moves, requesting a coarse parent tile so there is something to
    /// draw over ground whose own tile has not arrived. So this one moves.
    ///
    /// Two numbers per setting. `filled` is the fraction of the frame that is
    /// not the style's flat background, sampled shortly after each jump — that
    /// is what prefetching is for. `fps` is what it costs to render the extra
    /// tiles. Run with a cleared cache, or the second setting measures the
    /// first one's downloads:
    ///
    /// ```text
    /// rm -f "$TMPDIR/osm-sound-demo-slint-tiles.sqlite"
    /// OSM_SOUND_DEMO_RENDERER_TESTS=1 OSM_SOUND_DEMO_PREFETCH=0 \
    ///   cargo test --release --features metal report_prefetch_effect -- --nocapture
    /// ```
    #[test]
    fn report_prefetch_effect() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            return;
        }
        // Far enough apart that no jump reuses the last one's tiles.
        const JUMPS: [(f64, f64); 6] = [
            (139.767165, 35.680655),
            (135.4975879, 34.7034131),
            (141.35079, 43.06868),
            (130.4017509, 33.5898988),
            (132.455486, 34.394377),
            (140.883518, 38.260128),
        ];
        /// How long each location gets before its coverage is read. Short on
        /// purpose: given long enough every setting ends up fully drawn, and
        /// the question is what is on screen while the tiles are still coming.
        const DWELL: Duration = Duration::from_millis(1200);

        let size = probe_size();
        let mut engine = Engine::new(size);
        let warm_up = Instant::now();
        while warm_up.elapsed() < SETTLE_DEADLINE {
            engine.pump(Some(SETTLE_PUMP));
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        let mut frames = 0u32;
        let mut filled = Vec::new();
        let measured = Instant::now();
        for (index, (lon, lat)) in JUMPS.iter().enumerate() {
            engine.apply(Command::Camera(MapCamera {
                lon: *lon,
                lat: *lat,
                // Spun as the demo spins it, so the cover keeps changing rather
                // than settling the moment the jump lands.
                bearing: f64::from(index as u32) * 40.0,
                ..MapCamera::default()
            }));

            let dwell = Instant::now();
            let mut last = None;
            while dwell.elapsed() < DWELL {
                engine.pump(Some(PUMP_BUDGET));
                engine.mark_dirty();
                if let Some(frame) = engine.render() {
                    frames += 1;
                    last = Some(frame);
                }
            }
            let frame = last.expect("a frame at every location");
            filled.push(background_fraction(&frame.rgba));
        }

        let seconds = measured.elapsed().as_secs_f64();
        let mean = filled.iter().sum::<f64>() / filled.len() as f64;
        eprintln!(
            "{}x{} prefetch={} — filled: {:.1}% (per jump: {}), {:.1} fps",
            size.0,
            size.1,
            prefetch_zoom_delta().map_or("default".to_owned(), |delta| delta.to_string()),
            mean * 100.0,
            filled
                .iter()
                .map(|value| format!("{:.0}%", value * 100.0))
                .collect::<Vec<_>>()
                .join(" "),
            f64::from(frames) / seconds,
        );
    }

    /// The fraction of a frame that is not the style's flat background.
    ///
    /// The toner style paints white behind everything, so ground with no tile
    /// yet stays white while ground with one picks up roads and buildings.
    fn background_fraction(rgba: &[u8]) -> f64 {
        let pixels = rgba.as_chunks::<4>().0;
        if pixels.is_empty() {
            return 0.0;
        }
        let drawn = pixels
            .iter()
            .filter(|pixel| pixel[0] < 240 || pixel[1] < 240 || pixel[2] < 240)
            .count();
        drawn as f64 / pixels.len() as f64
    }

    /// Opt-in timing probe for the render path the app actually uses.
    /// Same probe as the WGPU branch carries, so the two backends can be
    /// compared on identical work. Wall clock, not per-call timing: a layer
    /// swap returns as soon as the work is queued.
    #[test]
    fn report_playing_frame_rate() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            return;
        }
        let size = probe_size();
        let mut engine = Engine::new(size);
        let warm_up = Instant::now();
        while warm_up.elapsed() < SETTLE_DEADLINE {
            engine.pump(Some(SETTLE_PUMP));
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        const BUDGET: Duration = Duration::from_secs(5);

        fn rate(engine: &mut Engine, mut step: impl FnMut(&mut Engine, u32)) -> f64 {
            let started = Instant::now();
            let mut frames = 0u32;
            while started.elapsed() < BUDGET {
                step(engine, frames);
                // As the render thread does: without it the map never finishes
                // loading and this times an empty frame.
                engine.pump(Some(PUMP_BUDGET));
                engine.mark_dirty();
                if engine.render().is_some() {
                    frames += 1;
                }
            }
            f64::from(frames) / started.elapsed().as_secs_f64()
        }

        let still = rate(&mut engine, |_, _| {});
        let camera = rate(&mut engine, |engine, frame| {
            engine.apply(Command::Camera(MapCamera {
                bearing: f64::from(frame) * 2.0,
                ..MapCamera::default()
            }));
        });
        let playing = rate(&mut engine, |engine, frame| {
            engine.apply(Command::Camera(MapCamera {
                bearing: f64::from(frame) * 2.0,
                ..MapCamera::default()
            }));
            let level = (f64::from(frame) / 10.0).sin().abs();
            engine.apply(Command::Bands(Box::new(
                [Band {
                    height: 20.0 + level * 180.0,
                }; SLICES],
            )));
        });

        eprintln!(
            "{}x{} — still: {still:.1} fps, camera only: {camera:.1} fps, camera + {} bands: {playing:.1} fps",
            size.0, size.1, BINS,
        );
    }

    /// Splits a frame into the phases `Engine::render` times, plus the pump
    /// the render thread runs between frames, for a still map and a turning
    /// camera. What is left of the frame interval is the test loop itself.
    #[test]
    fn report_frame_phases() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            return;
        }
        let size = probe_size();
        let mut engine = Engine::new(size);
        let warm_up = Instant::now();
        while warm_up.elapsed() < SETTLE_DEADLINE {
            engine.pump(Some(SETTLE_PUMP));
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        const BUDGET: Duration = Duration::from_secs(5);
        let mut measure = |label: &str, turn: bool| {
            for counter in &PHASE_NANOS {
                counter.store(0, Ordering::Relaxed);
            }
            let mut pump = Duration::ZERO;
            let mut frames = 0u32;
            let started = Instant::now();
            while started.elapsed() < BUDGET {
                if turn {
                    engine.apply(Command::Camera(MapCamera {
                        bearing: f64::from(frames) * 2.0,
                        ..MapCamera::default()
                    }));
                }
                let pumped = Instant::now();
                engine.pump(Some(PUMP_BUDGET));
                pump += pumped.elapsed();
                engine.mark_dirty();
                if engine.render().is_some() {
                    frames += 1;
                }
            }
            let frames_f = f64::from(frames.max(1));
            let ms = |nanos: u64| nanos as f64 / 1e6 / frames_f;
            let [wait, read, copy] = PHASE_NANOS
                .each_ref()
                .map(|counter| ms(counter.load(Ordering::Relaxed)));
            let frame = started.elapsed().as_secs_f64() * 1e3 / frames_f;
            eprintln!(
                "{}x{} {label:<7} {:5.1} fps | frame {frame:6.2} ms = wait {wait:6.2} + read {read:6.2} + copy {copy:5.2} + pump {:5.2} + rest {:5.2}",
                size.0,
                size.1,
                1e3 / frame,
                pump.as_secs_f64() * 1e3 / frames_f,
                frame - wait - read - copy - pump.as_secs_f64() * 1e3 / frames_f,
            );
        };
        measure("still", false);
        measure("camera", true);
    }

    #[test]
    fn report_frame_costs() {
        if std::env::var_os("OSM_SOUND_DEMO_RENDERER_TESTS").is_none() {
            return;
        }
        let size = probe_size();
        let mut engine = Engine::new(size);
        // Warm up so every band has a layer and the tiles are cached.
        let warm_up = Instant::now();
        while warm_up.elapsed() < SETTLE_DEADLINE {
            engine.pump(Some(SETTLE_PUMP));
            engine.mark_dirty();
            engine.render().expect("warm-up frame");
        }

        let time = |engine: &mut Engine| {
            let started = std::time::Instant::now();
            engine.render().expect("frame");
            started.elapsed()
        };

        let mut camera_only = std::time::Duration::ZERO;
        let mut one_band = std::time::Duration::ZERO;
        let mut all_bands = std::time::Duration::ZERO;
        const ROUNDS: u32 = 5;
        for step in 1..=ROUNDS {
            let nudge = f64::from(step);
            engine.apply(Command::Camera(MapCamera {
                bearing: nudge * 2.0,
                ..MapCamera::default()
            }));
            camera_only += time(&mut engine);

            let mut bands = engine.bands;
            bands[0].height += 40.0;
            engine.apply(Command::Bands(Box::new(bands)));
            one_band += time(&mut engine);

            let bands = [Band {
                height: 20.0 * nudge,
            }; SLICES];
            engine.apply(Command::Bands(Box::new(bands)));
            all_bands += time(&mut engine);
        }
        eprintln!(
            "{}x{} per frame — camera only: {:?}, one band moved: {:?}, all {} moved: {:?}",
            size.0,
            size.1,
            camera_only / ROUNDS,
            one_band / ROUNDS,
            BINS,
            all_bands / ROUNDS,
        );
    }
}

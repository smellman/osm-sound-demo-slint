//! Application state: release browsing, transport controls, and the frame loop
//! that couples the audio spectrum to the map.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::audio::{Analyzer, AudioPlayer, VjMode};
use crate::gamepad::{Action, Gamepads};
use crate::library::{self, LocalAlbum};
use crate::locate;
use crate::map::{self, CameraBoost, Light, MapLibre};
use crate::otherman::{self, ListItem, Release};
use crate::{AppWindow, MapAdapter};

/// Fly-to destinations, same set as the web demo's dropdown. Longitude first,
/// as MapLibre and GeoJSON order a position.
const PLACES: &[(&str, f64, f64)] = &[
    ("Tokyo / Japan", 139.767165, 35.680655),
    ("Osaka / Japan", 135.4975879, 34.7034131),
    ("Sapporo / Japan", 141.35079, 43.06868),
    ("Hiroshima / Japan", 132.455486, 34.394377),
    ("Fukuoka / Japan", 130.4017509, 33.5898988),
    ("Sendai / Japan", 140.883518, 38.260128),
    ("Kyoto / Japan", 135.759535, 34.985034),
    ("Shimane / Japan", 133.064008, 35.463968),
    // Centred on Chiba station rather than the city, so the jump lands on
    // something recognisable. OSM's own node for the station, since OSM is what
    // the tiles are drawn from.
    ("Chiba / Japan", 140.114626, 35.613310),
    ("Firenze / Italy", 11.248662, 43.777424),
    ("Prishtina / Kosovo", 21.163569, 42.663895),
    ("Nairobi / Kenya", 36.816647, -1.279803),
    ("Manila / Philippines", 121.067019, 14.656875),
    // Midtown rather than the city centroid: this demo is about the skyline,
    // and Times Square is where the towers are. OSM's node for it.
    ("New York / America", -73.985972, 40.757010),
];

const FLY_TO_ZOOM: f64 = 16.0;

/// The project's source, opened from About.
const PROJECT_URL: &str = "https://github.com/smellman/osm-sound-demo-slint";

/// Picks the VJ input device by a substring of its name.
const INPUT_VAR: &str = "OSM_SOUND_DEMO_INPUT";

/// Degrees of bearing per second, matching the web demo's `now / 500`.
const BEARING_DEG_PER_SEC: f64 = 2.0;
/// Degrees of hue per second, matching the web demo's `now / 100`.
const HUE_DEG_PER_SEC: f64 = 10.0;

/// The web demo's light, restored now that the bindings can set it:
///
/// ```js
/// map.setLight({
///   color: 'hsl(' + ((now / 100) % 360) + ',' + Math.min(50 + avg / 4, 100) + '%,50%)',
///   intensity: Math.min(1, (avg / 256) * 10),
/// })
/// ```
///
/// `avg` is the mean band level, which is 0..1 here rather than 0..255.
const LIGHT_SATURATION_BASE: f64 = 50.0;
const LIGHT_SATURATION_GAIN: f64 = 255.0 / 4.0;
const LIGHT_INTENSITY_GAIN: f64 = 10.0;

/// A freshly started track reports an empty queue for a moment; ignore
/// end-of-track detection until it has had a chance to fill.
const END_OF_TRACK_GRACE: Duration = Duration::from_millis(750);

/// Whether `OSM_SOUND_DEMO_FPS` asked for the frame rate on stderr. The status
/// line only shows it while a track plays, which is no help when the question
/// is why the map is slow in the first place.
fn fps_logging() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OSM_SOUND_DEMO_FPS").is_some())
}

/// How long a message to the user holds the status line before the ambient
/// readout takes it back. Without this the line is rewritten within
/// `STATUS_INTERVAL`, so anything said there is gone before it can be read —
/// which is why Locate Me looked like it did nothing at all.
const NOTICE_LINGER: Duration = Duration::from_secs(5);

/// The status line is refreshed on a timer rather than every tick: it is only
/// read by a human, and rebuilding it 60 times a second repaints the overlay
/// for nothing.
const STATUS_INTERVAL: Duration = Duration::from_millis(200);

/// The gamepad's A button fires a "drop": the camera recoils and whips round
/// while the skyline shoots up, then everything settles back. All of it decays
/// from a hard hit, so the effect reads as an impact rather than a wobble.
const DROP_LENGTH: Duration = Duration::from_millis(2200);
/// Zoom levels pulled back at the moment of impact.
const DROP_ZOOM_OUT: f64 = 2.5;
/// Degrees of pitch flattened at the moment of impact.
const DROP_PITCH: f64 = 30.0;
/// Peak extra bearing, swung out and back over the drop.
const DROP_BEARING: f64 = 220.0;
/// Extra building height and hue speed at the moment of impact, as multipliers.
const DROP_HEIGHT_GAIN: f64 = 1.4;
const DROP_HUE_GAIN: f64 = 9.0;

/// Gamepad sensitivity. Panning is expressed in screen pixels per second so it
/// feels the same at every zoom level, exactly as a drag does.
const STICK_PAN_PX_PER_SEC: f64 = 700.0;
/// Zoom levels per second at full right-stick deflection.
const STICK_ZOOM_PER_SEC: f64 = 1.2;
/// Degrees per second at full right-stick deflection.
const STICK_TURN_DEG_PER_SEC: f64 = 120.0;
/// Volume travelled per second with a trigger held down.
const TRIGGER_VOLUME_PER_SEC: f32 = 0.7;

/// The B button fires an orbit: a full turn around where you are standing,
/// easing in and out, with a gentle push in. Deliberately smooth, where the
/// drop is an impact.
const ORBIT_LENGTH: Duration = Duration::from_millis(3000);
const ORBIT_ZOOM_IN: f64 = 0.8;
/// Hue speed multiplier at the midpoint of an orbit.
const ORBIT_HUE_GAIN: f64 = 2.5;

/// Where the tracks come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Otherman Records' catalogue, streamed.
    Otherman,
    /// Albums under the music directory; see [`library`].
    Local,
}

struct State {
    map: Rc<RefCell<MapLibre>>,
    audio: AudioPlayer,
    analyzer: Analyzer,
    gamepads: Gamepads,
    /// Which entry of `PLACES` L1/R1 steps through.
    place: usize,
    /// Listening to an input device instead of a track.
    vj: Option<VjMode>,
    /// A message holding the status line, and when it was posted.
    notice: Option<(String, Instant)>,
    /// A location lookup is in flight, so the button does not stack them up.
    locating: bool,
    /// When the current drop effect started, if one is running.
    drop_started: Option<Instant>,
    /// When the current orbit effect started, if one is running.
    orbit_started: Option<Instant>,
    /// Whether the skyline is lit by the music, or painted a colour per height
    /// band. See [`toggle_light`].
    lit: bool,
    source: Source,
    /// Which release the D-pad steps through.
    release_index: usize,
    /// Local Music's albums, empty until the scan is in or when there is no
    /// music directory.
    albums: Vec<LocalAlbum>,
    /// Which album the D-pad steps through in Local Music, as an index into
    /// `albums` rather than into the filtered dropdown.
    album_index: usize,
    /// The artist the album dropdown is narrowed to; `None` lists them all.
    artist: Option<String>,
    volume: f32,
    /// Accumulated hue rotation, so the drop can speed it up without the phase
    /// jumping when it decays.
    hue: f64,
    releases: Vec<ListItem>,
    release: Option<Release>,
    track_index: usize,
    playing: bool,
    /// Bumped on every load so a slow download for an abandoned track can be
    /// discarded when it finally arrives.
    generation: u64,
    busy: bool,
    track_started: Instant,
    last_tick: Instant,
    frames: u32,
    /// `rendered_count` at the last frame-rate report, for the delta.
    rendered_shown: u64,
    fps_window: Instant,
    fps: f32,
    status_shown: Instant,
}

impl State {
    fn current_track_title(&self) -> String {
        match self.source {
            Source::Otherman => match (&self.release, self.current_track()) {
                (Some(release), Some(track)) => {
                    format!("{} / {}", track.title, release.artists())
                }
                _ => "No track selected, please select a release.".to_string(),
            },
            Source::Local => match self.current_local_track() {
                Some(track) => format!("{} / {}", track.title, track.artist),
                None => "No track selected, please select an album.".to_string(),
            },
        }
    }

    fn current_track(&self) -> Option<&otherman::Track> {
        self.release
            .as_ref()
            .and_then(|release| release.tracklist.get(self.track_index))
    }

    fn current_album(&self) -> Option<&LocalAlbum> {
        self.albums.get(self.album_index)
    }

    /// Indices into `albums` of those the artist dropdown lets through.
    fn shown_albums(&self) -> Vec<usize> {
        library::by_artist(&self.albums, self.artist.as_deref())
    }

    fn current_local_track(&self) -> Option<&library::LocalTrack> {
        self.current_album()
            .and_then(|album| album.tracks.get(self.track_index))
    }

    /// The labels of what the release dropdown lists for the current source.
    fn collection_labels(&self) -> Vec<SharedString> {
        match self.source {
            Source::Otherman => self.releases.iter().map(|r| r.label().into()).collect(),
            Source::Local => self
                .shown_albums()
                .into_iter()
                .map(|index| self.albums[index].label().into())
                .collect(),
        }
    }

    /// The release dropdown's position for the current source.
    fn collection_index(&self) -> usize {
        match self.source {
            Source::Otherman => self.release_index,
            Source::Local => self
                .shown_albums()
                .iter()
                .position(|&index| index == self.album_index)
                .unwrap_or(0),
        }
    }

    /// The labels of the selected release's or album's tracks.
    fn track_labels(&self) -> Vec<SharedString> {
        match self.source {
            Source::Otherman => self
                .release
                .iter()
                .flat_map(|release| &release.tracklist)
                .map(|track| track.title.as_str().into())
                .collect(),
            Source::Local => self
                .current_album()
                .iter()
                .flat_map(|album| &album.tracks)
                .map(|track| track.label().into())
                .collect(),
        }
    }

    fn track_count(&self) -> usize {
        match self.source {
            Source::Otherman => self.release.as_ref().map_or(0, |r| r.tracklist.len()),
            Source::Local => self.current_album().map_or(0, |a| a.tracks.len()),
        }
    }

    fn has_selection(&self) -> bool {
        match self.source {
            Source::Otherman => self.release.is_some(),
            Source::Local => self.current_album().is_some(),
        }
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let share = select_window_renderer()?;
    let ui = AppWindow::new()?;
    // Full screen by default; `OSM_SOUND_DEMO_WINDOWED` is for running it
    // alongside other work.
    let full_screen = std::env::var_os("OSM_SOUND_DEMO_WINDOWED").is_none();
    // On Linux it is asked of winit once the window exists, not through
    // Slint; see `filter_window_events`.
    ui.window()
        .set_fullscreen(full_screen && !cfg!(target_os = "linux"));
    // A finished frame runs the tick at once rather than waiting for the timer,
    // so the frame rate is set by how fast frames are drawn and the display
    // shows them, not by the timer's 16 ms.
    let map = map::create_map(ui.get_map_size(), share, {
        let ui = ui.as_weak();
        move || {
            let _ = ui.upgrade_in_event_loop(|ui| ui.global::<MapAdapter>().invoke_tick());
        }
    });
    map.borrow().attach_window(ui.window());
    #[cfg(shared_frames)]
    filter_window_events(&ui, full_screen, map.borrow().pause_for_resize());
    // A device that will not open is not fatal: the map and VJ mode work
    // without one, and ▶ tries it again. See `AudioPlayer`.
    let (mut audio, analyzer) = AudioPlayer::new();
    let audio_failure = audio.open_output().err();

    let now = Instant::now();
    let state = Rc::new(RefCell::new(State {
        map: Rc::clone(&map),
        audio,
        analyzer,
        gamepads: Gamepads::new(),
        place: 0,
        vj: None,
        notice: None,
        locating: false,
        drop_started: None,
        orbit_started: None,
        lit: true,
        source: Source::Otherman,
        release_index: 0,
        albums: Vec::new(),
        album_index: 0,
        artist: None,
        volume: 1.0,
        hue: 0.0,
        releases: Vec::new(),
        release: None,
        track_index: 0,
        playing: false,
        generation: 0,
        busy: false,
        track_started: now,
        last_tick: now,
        frames: 0,
        rendered_shown: 0,
        fps_window: now,
        fps: 0.0,
        status_shown: now,
    }));

    map::init(&ui, &map);
    setup_places(&ui);
    connect_transport(&ui, &state);
    connect_tick(&ui, &state);
    load_release_list(&ui);
    load_library(&ui);
    if let Some(error) = audio_failure {
        eprintln!("{error}");
        notify(&ui, no_output_message(&*error));
    }

    ui.run()?;

    // The event loop has returned, whether from Q, Cmd+Q or the close button.
    // Release everything here rather than leaving it to process exit: dropping
    // the state stops the audio device, and dropping the last handle to the map
    // waits for the render thread, which is what lets MapLibre Native close its
    // tile cache properly.
    STATE.with(|slot| *slot.borrow_mut() = None);
    drop(ui);
    drop(state);
    drop(map);
    Ok(())
}

fn setup_places(ui: &AppWindow) {
    let labels: Vec<SharedString> = PLACES
        .iter()
        .map(|(name, _, _)| SharedString::from(*name))
        .collect();
    ui.set_places(ModelRc::new(VecModel::from(labels)));

    ui.on_place_selected({
        let ui_handle = ui.as_weak();
        move |index| {
            if let Some(ui) = ui_handle.upgrade() {
                fly_to_place(&ui, index.max(0) as usize);
            }
        }
    });
}

/// Flies to one of `PLACES` and keeps the dropdown in step, so the map and the
/// UI agree however the choice was made.
fn fly_to_place(ui: &AppWindow, index: usize) {
    let Some((_, lon, lat)) = PLACES.get(index) else {
        return;
    };
    let _ = with_state(|state| state.place = index);
    ui.set_place_index(index as i32);
    ui.global::<MapAdapter>()
        .invoke_request_fly_to(*lon as f32, *lat as f32, FLY_TO_ZOOM as f32);
}

/// Flies to a located position and says where it went.
fn fly_to_located(ui: &AppWindow, located: &locate::Located) {
    notify(ui, format!("Flying to {}", located.label));
    ui.global::<MapAdapter>().invoke_request_fly_to(
        located.lon as f32,
        located.lat as f32,
        FLY_TO_ZOOM as f32,
    );
}

/// Steps through `PLACES` for the gamepad's L1 / R1 bumpers.
fn step_place(ui: &AppWindow, delta: isize) {
    let Some(current) = with_state(|state| state.place) else {
        return;
    };
    let next = (current as isize + delta).rem_euclid(PLACES.len() as isize) as usize;
    fly_to_place(ui, next);
}

/// Steps through the release catalogue, or the albums in Local Music, for the
/// gamepad's D-pad.
fn step_release(ui: &AppWindow, delta: isize) {
    let Some((current, count)) =
        with_state(|state| (state.collection_index(), state.collection_labels().len()))
    else {
        return;
    };
    if count == 0 {
        return;
    }
    let next = (current as isize + delta).rem_euclid(count as isize) as usize;
    select_release(ui, next);
}

/// The light the painted skyline is shaded by: white, and steady rather than
/// following the music.
///
/// Not darkness. The first attempt turned the light off, and a scene with no
/// light is lit flatly from every direction: two buildings side by side in the
/// same height band came out one solid block, and the skyline lost its shape.
/// A light is what puts a different value on each face.
///
/// White, because the light's colour multiplies into the buildings'. Measured
/// over the palette at 480x360, counting distinct shades against how much of
/// the frame still holds a colour at all:
///
/// | light | shades | coloured |
/// | --- | --- | --- |
/// | none (the old off) | 281 | 84% |
/// | white, intensity 0.3 | 560 | 84% |
/// | white, intensity 0.5 | 682 | 84% |
/// | white, intensity 0.7 | 742 | 81% |
/// | white, intensity 1.0 | 631 | 41% |
///
/// 0.5 is where the shading has arrived and the colour has not yet started to
/// wash out. `a_palette_colours_the_buildings` holds both ends of that.
const PALETTE_LIGHT: Light = Light {
    hue: 0.0,
    saturation: 0.0,
    lightness: 100.0,
    intensity: 0.5,
};

/// Steps through how finely the skyline is cut into height slices.
///
/// The style carries every slice as its own layer from the start; the coarse
/// setting hides all but every fourth and widens those to cover the gap. Hiding
/// rather than removing is what makes this cheap to switch and, more to the
/// point, what keeps MapLibre Native from re-running tile layout for the
/// building source — the thing that once left the map blank while a track
/// played.
///
/// The fine setting is not free to *render*, though: at 1280x800 on Metal, 64
/// visible layers draw at 33.4 fps against 80.4 for the same style with 48 of
/// them hidden. It is a setting to reach for on a machine that can afford it.
fn toggle_slices(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let map = state.borrow().map.clone();
    let mut map = map.borrow_mut();
    let next = match crate::map::SLICE_MODES
        .iter()
        .position(|mode| *mode == map.slices())
    {
        Some(index) => crate::map::SLICE_MODES[(index + 1) % crate::map::SLICE_MODES.len()],
        None => crate::map::SLICE_MODES[0],
    };
    map.set_slices(next);
    // The palette is a hue per slice, so a different number of them is a
    // different palette; leave it alone when the skyline is not painted.
    if !state.borrow().lit {
        map.set_palette(Some(palette()));
    }
    notify(ui, format!("skyline: {next} slices"));
}

/// Wave mode, the web demo's: the buildings are cut into rings around the
/// map's centre rather than by height, and the beat travels outwards through
/// them. The slice setting is kept for when it is turned off.
fn toggle_wave(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let map = state.borrow().map.clone();
    let on = {
        let mut map = map.borrow_mut();
        let on = !map.wave();
        map.set_wave(on);
        on
    };
    ui.set_wave(on);
    notify(
        ui,
        if on {
            "skyline: wave"
        } else {
            "skyline: by height"
        },
    );
}

/// Switches between the two ways the skyline is coloured.
///
/// **Lit** is the web demo's: one light over the whole scene, its colour and
/// intensity following the music, over flat grey buildings.
///
/// **Painted** gives each of the sixteen height bands a colour of its own, so
/// the skyline reads as a gradient from the low buildings to the towers, and
/// swaps the music's light for the steady white one that keeps the buildings
/// apart. Turning the light off on its own just left the map its original
/// monochrome, which is not worth a button.
///
/// The hue goes on accumulating while painted, so going back to lit resumes the
/// animation rather than jumping to a new phase.
fn toggle_light(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let lit = {
        let mut state = state.borrow_mut();
        state.lit = !state.lit;
        state.lit
    };

    let map = state.borrow().map.clone();
    let mut map = map.borrow_mut();
    if lit {
        map.set_palette(None);
    } else {
        map.set_light(PALETTE_LIGHT);
        map.set_palette(Some(palette()));
    }
    notify(
        ui,
        if lit {
            "colour: lit"
        } else {
            "colour: by height"
        },
    );
}

/// A hue per height band, spread evenly around the wheel from a starting point
/// that differs every time.
///
/// Evenly spread rather than sixteen independent random hues: independent draws
/// clump, and two neighbouring bands landing on the same colour is exactly what
/// this is meant to show apart. The offset is what keeps it from being the same
/// rainbow every time.
fn palette() -> [f64; crate::map::SLICES] {
    let offset = f64::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos() % 360),
    );
    let step = 360.0 / crate::map::SLICES as f64;
    std::array::from_fn(|slice| (offset + slice as f64 * step).rem_euclid(360.0))
}

/// Tells the UI how much of each edge the system bars take, on the platform
/// that does not tell it itself.
///
/// Slint reads Android's insets through a Java helper it ships, and that helper
/// has to be compiled into the APK — which `cargo-apk` cannot do, since it
/// builds Rust and a manifest and no Java. So `safe-area-insets` reads as zero
/// there and the transport bar ends up under the navigation bar.
///
/// The activity knows anyway. Its content rect is the part of the window not
/// covered by system decorations, maintained natively through
/// `onContentRectChanged`, so the difference between that and the window is the
/// inset. No JNI, no Java class, and no need to be on the UI thread.
///
/// Read every tick rather than once: it changes when the device is turned, and
/// when the navigation bar comes and goes.
#[cfg(target_os = "android")]
fn apply_insets(ui: &AppWindow) {
    let Some(android) = crate::android_app() else {
        return;
    };
    let Some(window) = android.native_window() else {
        return;
    };
    let (width, height) = (window.width(), window.height());
    if width <= 0 || height <= 0 {
        return;
    }
    let rect = android.content_rect();
    // An empty content rect is the value it starts at, before the activity has
    // been told; taking it literally would inset the whole window away.
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }

    // The rect is in physical pixels and the UI is laid out in logical ones.
    let scale = ui.window().scale_factor().max(f32::MIN_POSITIVE);
    let edge = |pixels: i32| (pixels.max(0) as f32) / scale;
    ui.set_inset_left(edge(rect.left));
    ui.set_inset_top(edge(rect.top));
    ui.set_inset_right(edge(width - rect.right));
    ui.set_inset_bottom(edge(height - rect.bottom));
}

/// Every other platform reports its own; the properties keep their bindings.
#[cfg(not(target_os = "android"))]
fn apply_insets(_ui: &AppWindow) {}

/// What a face button does, whether it came from the pad or the keyboard.
///
/// The keyboard sends the button's name rather than the action, so the two
/// routes cannot drift apart: there is one mapping from a face button to what
/// it does, and it is this one.
fn face_button_action(button: &str) -> Option<Action> {
    match button {
        "a" => Some(Action::Drop),
        "b" => Some(Action::Orbit),
        "x" => Some(Action::ToggleSlices),
        "y" => Some(Action::ToggleLight),
        _ => None,
    }
}

/// Dispatches one gamepad action.
fn run_action(ui: &AppWindow, state: &Rc<RefCell<State>>, action: Action) {
    match action {
        Action::Play => {
            if !state.borrow().playing {
                start(ui, state);
            }
        }
        Action::Stop => {
            if state.borrow().playing {
                stop(ui, state);
            }
        }
        Action::PreviousPlace => step_place(ui, -1),
        Action::NextPlace => step_place(ui, 1),
        Action::PreviousTrack => step_track(ui, state, -1),
        Action::NextTrack => step_track(ui, state, 1),
        Action::PreviousRelease => step_release(ui, -1),
        Action::NextRelease => step_release(ui, 1),
        Action::Drop => state.borrow_mut().drop_started = Some(Instant::now()),
        Action::Orbit => state.borrow_mut().orbit_started = Some(Instant::now()),
        Action::ToggleLight => toggle_light(ui, state),
        Action::ToggleSlices => toggle_slices(ui, state),
        Action::ToggleWave => toggle_wave(ui, state),
    }
}

/// The orbit envelope: how far through the turn, and how strongly it is
/// pushing. Returns `None` once it has finished.
fn orbit_envelope(started: Instant) -> Option<(f64, f64)> {
    let elapsed = started.elapsed();
    if elapsed >= ORBIT_LENGTH {
        return None;
    }
    let t = elapsed.as_secs_f64() / ORBIT_LENGTH.as_secs_f64();
    // Smoothstep, so the turn starts and finishes gently.
    Some((t * t * (3.0 - 2.0 * t), t))
}

/// The drop envelope: how hard the effect is hitting right now, and how far
/// through it is. Returns `None` once it has finished.
fn drop_envelope(started: Instant) -> Option<(f64, f64)> {
    let elapsed = started.elapsed();
    if elapsed >= DROP_LENGTH {
        return None;
    }
    let t = elapsed.as_secs_f64() / DROP_LENGTH.as_secs_f64();
    // Cubic decay from a hard hit, so it lands and then settles.
    let punch = (1.0 - t).powi(3);
    Some((punch, t))
}

/// Fetches the release catalogue in the background and fills the dropdown.
fn load_release_list(ui: &AppWindow) {
    let ui_handle = ui.as_weak();
    std::thread::spawn(move || {
        let result = otherman::fetch_all_releases();
        let _ = ui_handle.upgrade_in_event_loop(move |ui| match result {
            Ok(releases) => {
                let Some(source) = with_state(|state| {
                    state.releases = releases;
                    state.source
                }) else {
                    return;
                };
                // Local Music owns the dropdown for now; switching back fills
                // it from the list just stored.
                if source == Source::Otherman {
                    refresh_collection(&ui);
                    // The dropdown already shows the first entry, so load it
                    // to match rather than leaving the transport disabled.
                    select_release(&ui, 0);
                }
            }
            Err(error) => {
                eprintln!("fetching the release list failed: {error}");
                ui.set_track_title("Could not load the Otherman Records catalogue.".into());
            }
        });
    });
}

/// Scans the music directory in the background, and offers Local Music once
/// it has found something to play.
fn load_library(ui: &AppWindow) {
    let Some(dir) = library::music_dir() else {
        return;
    };
    let ui_handle = ui.as_weak();
    std::thread::spawn(move || {
        let started = Instant::now();
        let albums = library::scan(&dir);
        eprintln!(
            "Local Music: {} albums in {} in {:.2?}",
            albums.len(),
            dir.display(),
            started.elapsed()
        );
        let _ = ui_handle.upgrade_in_event_loop(move |ui| {
            let available = !albums.is_empty();
            let artists = with_state(|state| {
                state.albums = albums;
                let mut labels: Vec<SharedString> = vec!["All Artists".into()];
                labels.extend(
                    library::artists(&state.albums)
                        .into_iter()
                        .map(SharedString::from),
                );
                labels
            });
            if let Some(artists) = artists {
                ui.set_artists(ModelRc::new(VecModel::from(artists)));
            }
            ui.set_local_available(available);
        });
    });
}

/// Switches between Otherman's catalogue and Local Music. Whatever was playing
/// stops; each side keeps the release or album it had selected.
fn toggle_local(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let source = {
        let state = state.borrow();
        match state.source {
            Source::Otherman if !state.albums.is_empty() => Source::Local,
            Source::Otherman => return,
            Source::Local => Source::Otherman,
        }
    };
    if state.borrow().playing || state.borrow().busy {
        stop(ui, state);
    }
    {
        let mut state = state.borrow_mut();
        state.source = source;
        state.track_index = 0;
    }
    ui.set_local(source == Source::Local);
    refresh_collection(ui);
    let has_selection = state.borrow().has_selection();
    ui.set_has_release(has_selection);
    refresh_title(ui);
    refresh_tracks(ui);
    notify(
        ui,
        match source {
            Source::Local => "Local Music",
            Source::Otherman => "Otherman Records",
        },
    );
}

/// Fills the release dropdown from the current source.
fn refresh_collection(ui: &AppWindow) {
    let Some((labels, index)) =
        with_state(|state| (state.collection_labels(), state.collection_index()))
    else {
        return;
    };
    ui.set_releases(ModelRc::new(VecModel::from(labels)));
    ui.set_release_index(index as i32);
}

/// Fills the track dropdown from the selected release or album.
fn refresh_tracks(ui: &AppWindow) {
    let Some((labels, index)) = with_state(|state| (state.track_labels(), state.track_index))
    else {
        return;
    };
    ui.set_tracks(ModelRc::new(VecModel::from(labels)));
    ui.set_track_index(index as i32);
}

// The application state is reachable from any callback on the UI thread, so
// background results can find it after `upgrade_in_event_loop`.
thread_local! {
    static STATE: RefCell<Option<Rc<RefCell<State>>>> = const { RefCell::new(None) };
}

/// Runs `f` against the application state, returning whatever it produced, or
/// `None` if the state is gone (only during shutdown).
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|slot| {
        let state = slot.borrow().clone()?;
        Some(f(&mut state.borrow_mut()))
    })
}

fn connect_transport(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    STATE.with(|slot| *slot.borrow_mut() = Some(Rc::clone(state)));

    ui.on_release_selected({
        let ui_handle = ui.as_weak();
        move |index| {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            select_release(&ui, index.max(0) as usize);
        }
    });

    ui.on_toggle_play({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            let playing = state.borrow().playing;
            if playing {
                stop(&ui, &state);
            } else {
                start(&ui, &state);
            }
        }
    });

    ui.on_track_selected({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move |index| {
            if let Some(ui) = ui_handle.upgrade() {
                select_track(&ui, &state, index.max(0) as usize);
            }
        }
    });

    ui.on_artist_selected({
        let ui_handle = ui.as_weak();
        move |index| {
            if let Some(ui) = ui_handle.upgrade() {
                select_artist(&ui, index.max(0) as usize);
            }
        }
    });

    ui.on_toggle_local({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            if let Some(ui) = ui_handle.upgrade() {
                toggle_local(&ui, &state);
            }
        }
    });

    ui.on_next_track({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            if let Some(ui) = ui_handle.upgrade() {
                step_track(&ui, &state, 1);
            }
        }
    });

    ui.on_prev_track({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            if let Some(ui) = ui_handle.upgrade() {
                step_track(&ui, &state, -1);
            }
        }
    });

    ui.on_volume_changed({
        let state = Rc::clone(state);
        move |volume| {
            let mut state = state.borrow_mut();
            state.volume = volume;
            state.audio.set_volume(volume);
        }
    });

    ui.on_quit({
        let state = Rc::clone(state);
        move || {
            // Silence the output before the window goes, so quitting does not
            // leave a tail of audio playing through the teardown.
            let mut state = state.borrow_mut();
            state.audio.stop();
            state.playing = false;
            // Any download still in flight is now nobody's track.
            state.generation += 1;
            drop(state);
            if let Err(error) = slint::quit_event_loop() {
                eprintln!("could not quit cleanly: {error}");
            }
        }
    });

    ui.on_open_project(|| open_in_browser(PROJECT_URL));

    ui.on_clear_map_cache({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            state.borrow().map.borrow_mut().clear_cache();
            notify(&ui, "Map cache cleared; reloading the map");
        }
    });

    ui.on_face_button({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move |button| {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            if let Some(action) = face_button_action(&button) {
                run_action(&ui, &state, action);
            }
        }
    });

    ui.on_toggle_wave({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            if let Some(ui) = ui_handle.upgrade() {
                toggle_wave(&ui, &state);
            }
        }
    });

    ui.on_toggle_vj({
        let ui_handle = ui.as_weak();
        let state = Rc::clone(state);
        move || {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            if state.borrow().vj.is_some() {
                let mut state = state.borrow_mut();
                state.vj = None;
                // Nothing feeds the analyser now, so the skyline would freeze
                // at whatever it last heard.
                state.audio.stop();
                state.map.borrow_mut().reset_levels();
                drop(state);
                ui.set_vj(false);
                notify(&ui, "VJ mode off");
                return;
            }

            // A track and an input would both be feeding the same analyser.
            if state.borrow().playing {
                stop(&ui, &state);
            }
            let wanted = std::env::var(INPUT_VAR).ok();
            let started = state
                .borrow()
                .audio
                .start_vj(wanted.as_deref().filter(|name| !name.is_empty()));
            match started {
                Ok(vj) => {
                    notify(&ui, format!("VJ mode: listening to {}", vj.device()));
                    state.borrow_mut().vj = Some(vj);
                    ui.set_vj(true);
                }
                Err(error) => {
                    eprintln!("VJ mode failed: {error}");
                    notify(&ui, format!("VJ mode unavailable: {error}"));
                }
            }
        }
    });

    ui.on_locate_me({
        let ui_handle = ui.as_weak();
        move || {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            // The variable answers without asking anyone, which is what to use
            // at a venue or offline.
            if let Some(home) = locate::home() {
                fly_to_located(&ui, &home);
                return;
            }
            if with_state(|state| std::mem::replace(&mut state.locating, true)) != Some(false) {
                return;
            }

            notify(&ui, "Locating…");
            let ui_handle = ui.as_weak();
            std::thread::spawn(move || {
                let result = locate::lookup();
                let _ = ui_handle.upgrade_in_event_loop(move |ui| {
                    let _ = with_state(|state| state.locating = false);
                    match result {
                        Ok(located) => fly_to_located(&ui, &located),
                        Err(error) => {
                            eprintln!("locating failed: {error}");
                            notify(&ui, format!("Could not work out where you are: {error}"));
                        }
                    }
                });
            });
        }
    });

    ui.on_open_release({
        let state = Rc::clone(state);
        move || {
            let state = state.borrow();
            match state.source {
                Source::Otherman => {
                    if let Some(release) = state.release.as_ref() {
                        open_in_browser(&format!("{}{}", otherman::RELEASE_LINK_BASE, release.id));
                    }
                }
                // The file manager, by way of the same opener.
                Source::Local => {
                    if let Some(album) = state.current_album() {
                        open_in_browser(&album.dir.to_string_lossy());
                    }
                }
            }
        }
    });
}

/// Selects a release, or in Local Music an album.
fn select_release(ui: &AppWindow, index: usize) {
    if with_state(|state| state.source) == Some(Source::Local) {
        select_album(ui, index);
        return;
    }
    let id = {
        let borrowed = STATE.with(|slot| slot.borrow().clone());
        let Some(state) = borrowed else { return };
        let state = state.borrow();
        match state.releases.get(index) {
            Some(item) if state.release.as_ref().is_some_and(|r| r.id == item.id) => return,
            Some(item) => item.id.clone(),
            None => return,
        }
    };

    ui.set_busy(true);
    let ui_handle = ui.as_weak();
    std::thread::spawn(move || {
        let result = otherman::fetch_release(&id);
        let _ = ui_handle.upgrade_in_event_loop(move |ui| {
            // Switched to Local Music while this was loading: keep the
            // release for when Otherman comes back, and leave the player and
            // the UI to Local Music.
            if with_state(|state| state.source) != Some(Source::Otherman) {
                if let Ok(release) = result {
                    let _ = with_state(|state| {
                        state.release = Some(release);
                        state.release_index = index;
                    });
                }
                return;
            }
            ui.set_busy(false);
            match result {
                Ok(release) => {
                    with_state(|state| {
                        state.audio.stop();
                        state.playing = false;
                        state.busy = false;
                        state.generation += 1;
                        state.release = Some(release);
                        state.release_index = index;
                        state.track_index = 0;
                    });
                    ui.set_release_index(index as i32);
                    ui.set_playing(false);
                    ui.set_has_release(true);
                    refresh_title(&ui);
                    refresh_tracks(&ui);
                }
                Err(error) => {
                    eprintln!("fetching release {id} failed: {error}");
                    ui.set_track_title(format!("Could not load release {id}: {error}").into());
                }
            }
        });
    });
}

/// Selects one of Local Music's albums by its place in the album dropdown,
/// stopping whatever was playing.
fn select_album(ui: &AppWindow, position: usize) {
    let selected = with_state(|state| {
        let Some(index) = state.shown_albums().get(position).copied() else {
            return false;
        };
        state.audio.stop();
        state.playing = false;
        state.busy = false;
        state.generation += 1;
        state.album_index = index;
        state.track_index = 0;
        state.map.borrow_mut().reset_levels();
        true
    });
    if selected != Some(true) {
        return;
    }
    ui.set_release_index(position as i32);
    ui.set_playing(false);
    ui.set_busy(false);
    ui.set_has_release(true);
    refresh_title(ui);
    refresh_tracks(ui);
}

/// Narrows the album dropdown to one artist, or with 0 lists every album. The
/// album that was selected stays selected, and playing, if the artist still
/// lists it; otherwise the artist's first album takes its place.
fn select_artist(ui: &AppWindow, position: usize) {
    let kept = with_state(|state| {
        state.artist = match position {
            0 => None,
            _ => library::artists(&state.albums)
                .get(position - 1)
                .map(|artist| artist.to_string()),
        };
        state.shown_albums().contains(&state.album_index)
    });
    let Some(kept) = kept else { return };
    ui.set_artist_index(position as i32);
    refresh_collection(ui);
    if !kept {
        select_album(ui, 0);
    }
}

/// Picks a track from the track dropdown and plays it: choosing one is asking
/// to hear it.
fn select_track(ui: &AppWindow, state: &Rc<RefCell<State>>, index: usize) {
    {
        let mut state = state.borrow_mut();
        if index >= state.track_count() {
            return;
        }
        state.track_index = index;
    }
    refresh_title(ui);
    ui.set_track_index(index as i32);
    stop(ui, state);
    start(ui, state);
}

/// Puts a message on the status line and keeps it there for a moment.
fn notify(ui: &AppWindow, message: impl Into<String>) {
    let message = message.into();
    ui.set_status(message.clone().into());
    let _ = with_state(|state| state.notice = Some((message, Instant::now())));
}

fn refresh_title(ui: &AppWindow) {
    let title = STATE
        .with(|slot| slot.borrow().clone())
        .map(|state| state.borrow().current_track_title())
        .unwrap_or_default();
    ui.set_track_title(title.into());
}

/// Starts (or restarts) the current track.
///
/// A worker thread opens the stream and waits only for the first few
/// kilobytes, then hands the reader to the UI thread, which owns the player.
/// The rest of the track keeps arriving while it plays.
/// What to tell the user when the audio output will not open.
fn no_output_message(error: &dyn std::error::Error) -> String {
    format!(
        "No sound: {error}. Check the sound output in the system settings, then press ▶ to try again."
    )
}

fn start(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    // Before anything is downloaded: without a device there is nothing to
    // play it on.
    let opened = state.borrow_mut().audio.open_output();
    if let Err(error) = opened {
        let message = no_output_message(&*error);
        eprintln!("{message}");
        stop(ui, state);
        // Kept in the track title as well, as a failed track's message is:
        // the status line lets go of a notice after a few seconds.
        ui.set_track_title(message.clone().into());
        notify(ui, message);
        return;
    }
    if state.borrow().source == Source::Local {
        start_local(ui, state);
        return;
    }
    let (url, generation) = {
        let mut state = state.borrow_mut();
        let Some(track) = state.current_track() else {
            return;
        };
        let url = otherman::absolute_url(&track.url);
        state.generation += 1;
        state.busy = true;
        (url, state.generation)
    };

    ui.set_busy(true);
    let ui_handle = ui.as_weak();
    std::thread::spawn(move || {
        let result = otherman::stream(&url);
        let _ = ui_handle.upgrade_in_event_loop(move |ui| {
            let outcome = with_state(|state| {
                if state.generation != generation {
                    // Superseded while downloading: the newer request owns the
                    // busy flag and the UI, so leave both alone.
                    return None;
                }
                state.busy = false;
                state.playing = false;
                let failure = match result {
                    Ok(reader) => match state.audio.play(reader) {
                        Ok(()) => {
                            state.playing = true;
                            state.track_started = Instant::now();
                            None
                        }
                        Err(error) => Some(format!("Could not play this track: {error}")),
                    },
                    Err(error) => Some(format!("Could not stream this track: {error}")),
                };
                Some((state.playing, failure))
            });

            let Some(Some((playing, failure))) = outcome else {
                return;
            };
            ui.set_busy(false);
            ui.set_playing(playing);
            if let Some(failure) = failure {
                eprintln!("{failure} ({url})");
                ui.set_track_title(failure.into());
            }
        });
    });
}

/// Starts the current Local Music track. The file is on disk, so it is opened
/// right here: the decoder reads only the headers before playback begins.
fn start_local(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let failure = {
        let mut state = state.borrow_mut();
        let Some(path) = state.current_local_track().map(|track| track.path.clone()) else {
            return;
        };
        state.generation += 1;
        state.busy = false;
        match state.audio.play_file(&path) {
            Ok(()) => {
                state.playing = true;
                state.track_started = Instant::now();
                None
            }
            Err(error) => {
                state.playing = false;
                Some(format!("Could not play {}: {error}", path.display()))
            }
        }
    };
    ui.set_busy(false);
    ui.set_playing(failure.is_none());
    if let Some(failure) = failure {
        eprintln!("{failure}");
        ui.set_track_title(failure.into());
    }
}

fn stop(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    {
        let mut state = state.borrow_mut();
        state.audio.stop();
        state.playing = false;
        state.busy = false;
        // Invalidate any download still in flight.
        state.generation += 1;
        state.map.borrow_mut().reset_levels();
    }
    ui.set_playing(false);
    ui.set_busy(false);
}

fn step_track(ui: &AppWindow, state: &Rc<RefCell<State>>, delta: isize) {
    let was_playing = {
        let mut state = state.borrow_mut();
        let len = state.track_count();
        if len == 0 {
            return;
        }
        state.track_index = (state.track_index as isize + delta).rem_euclid(len as isize) as usize;
        state.playing
    };

    refresh_title(ui);
    let index = state.borrow().track_index;
    ui.set_track_index(index as i32);
    if was_playing {
        stop(ui, state);
        start(ui, state);
    }
}

/// The Slint renderer that draws the window. All of them draw through wgpu;
/// FemtoVG's default, OpenGL, keeps a 120 Hz display at 60 on macOS. iOS stays
/// on Skia, which Slint builds in there whatever is asked for.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const WINDOW_RENDERER: &str = "femtovg-wgpu";
#[cfg(target_os = "ios")]
const WINDOW_RENDERER: &str = "skia";

/// Draws the window through wgpu's Metal backend on macOS and iOS, so the map's
/// frames can be shown as textures instead of read back — see "Shared frames"
/// in the README. `OSM_SOUND_DEMO_READBACK` keeps the renderer but reads frames
/// back, to compare; `SLINT_BACKEND` overrides the lot.
///
/// Returns whether the map should share its frames with the window rather than
/// have them read back.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn select_window_renderer() -> Result<bool, slint::PlatformError> {
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return Ok(false);
    }
    let selector = slint::BackendSelector::new().renderer_name(WINDOW_RENDERER.to_owned());
    if std::env::var_os("OSM_SOUND_DEMO_READBACK").is_none() {
        let mut settings = map_device_settings();
        settings.backends = slint::wgpu_30::wgpu::Backends::METAL;
        return selector
            .require_wgpu_30(slint::wgpu_30::WGPUConfiguration::Automatic(settings))
            .select()
            .map(|()| true);
    }
    selector.select().map(|()| false)
}

/// Draws the window through wgpu's Vulkan backend on Linux, so the map's frames
/// can be shown as textures instead of read back — see "Shared frames" in the
/// README. `OSM_SOUND_DEMO_READBACK` keeps the renderer but reads frames back,
/// to compare; `SLINT_BACKEND` overrides the lot.
#[cfg(target_os = "linux")]
fn select_window_renderer() -> Result<bool, slint::PlatformError> {
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return Ok(false);
    }
    let selector = slint::BackendSelector::new().renderer_name(WINDOW_RENDERER.to_owned());
    if std::env::var_os("OSM_SOUND_DEMO_READBACK").is_none() {
        let mut settings = map_device_settings();
        settings.backends = slint::wgpu_30::wgpu::Backends::VULKAN;
        return selector
            .require_wgpu_30(slint::wgpu_30::WGPUConfiguration::Automatic(settings))
            .select()
            .map(|()| true);
    }
    selector.select().map(|()| false)
}

/// The window's wgpu device, made fit for the map to render on as well.
///
/// Slint asks for WebGL2's limits by default, which allow no storage buffers
/// in a vertex shader; the map's shaders use them, so the device is asked for
/// WebGPU's own defaults instead — what mln-rs asks for when it makes a device
/// of its own. Slint still raises the texture size to the adapter's.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
fn map_device_settings() -> slint::wgpu_30::WGPUSettings {
    let mut settings = slint::wgpu_30::WGPUSettings::default();
    settings.device_required_limits = slint::wgpu_30::wgpu::Limits::default();
    settings
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
fn select_window_renderer() -> Result<bool, slint::PlatformError> {
    Ok(false)
}

/// The window's winit event filter. Slint keeps one a window, so everything
/// the app needs from winit's events goes through here.
///
/// - `pause_map` on a resize: the map stays off the shared device meanwhile,
///   see "Shared frames" in the README.
/// - On Linux, full screen is asked of winit directly at the window's first
///   resize, with Slint's `full-screen` left false. Asked through Slint, it
///   never happens under Hyprland: the compositor answers the window's first
///   commit, and then its mapping, with configures that are not full screen
///   yet; winit reports each as the window's state, Slint writes that back
///   into `full-screen` and asks to leave full screen, and the compositor acts
///   on that after it has made the window full screen. With the property
///   false all along, Slint has nothing to take back, and it sets the property
///   itself once the compositor reports the window full screen.
#[cfg(shared_frames)]
fn filter_window_events(ui: &AppWindow, full_screen: bool, pause_map: impl Fn() + 'static) {
    use slint::winit_030::winit::window::Fullscreen;
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

    let mut ask_full_screen = cfg!(target_os = "linux") && full_screen;
    ui.window().on_winit_window_event(move |window, event| {
        if !matches!(
            event,
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
        ) {
            return EventResult::Propagate;
        }
        pause_map();
        if ask_full_screen {
            ask_full_screen = false;
            window.with_winit_window(|window| {
                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            });
        }
        EventResult::Propagate
    });
}

fn connect_tick(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let ui_handle = ui.as_weak();
    let state = Rc::clone(state);
    ui.global::<MapAdapter>().on_tick(move || {
        let Some(ui) = ui_handle.upgrade() else {
            return;
        };
        // Button presses are dispatched outside the state borrow below, since
        // they re-enter through the same transport helpers the UI uses.
        let actions = state.borrow_mut().gamepads.poll();
        for action in actions {
            run_action(&ui, &state, action);
        }

        let mut state = state.borrow_mut();

        let now = Instant::now();
        let delta = now.duration_since(state.last_tick);
        state.last_tick = now;
        let seconds = delta.as_secs_f64();
        let levels = state.analyzer.poll(delta);
        let map = Rc::clone(&state.map);

        // Sticks and D-pad, held rather than pressed.
        let sticks = state.gamepads.sample();
        if sticks.moves_map() {
            let mut map = map.borrow_mut();
            let travel = STICK_PAN_PX_PER_SEC * seconds;
            map.pan_by(
                f64::from(sticks.pan.0) * travel,
                f64::from(sticks.pan.1) * travel,
            );
            map.nudge_zoom(f64::from(sticks.zoom) * STICK_ZOOM_PER_SEC * seconds);
            map.nudge_bearing(f64::from(sticks.turn) * STICK_TURN_DEG_PER_SEC * seconds);
        }
        if sticks.volume != 0.0 {
            let volume = (state.volume + sticks.volume * TRIGGER_VOLUME_PER_SEC * seconds as f32)
                .clamp(0.0, 1.0);
            if volume != state.volume {
                state.volume = volume;
                state.audio.set_volume(volume);
                ui.set_volume(volume * 100.0);
            }
        }

        // The map flies itself now; the UI only asks whether it has landed.
        let flying = map.borrow().flying();

        // The drop is applied whether or not a track is playing, so the A
        // button always does something.
        let envelope = state.drop_started.and_then(drop_envelope);
        if envelope.is_none() {
            state.drop_started = None;
        }
        let (punch, drop_t) = envelope.unwrap_or((0.0, 0.0));

        let orbit = state.orbit_started.and_then(orbit_envelope);
        if orbit.is_none() {
            state.orbit_started = None;
        }
        let (turn, orbit_t) = orbit.unwrap_or((0.0, 0.0));

        // Both effects are transient offsets, so they simply add.
        map.borrow_mut().set_boost(CameraBoost {
            zoom: -DROP_ZOOM_OUT * punch + ORBIT_ZOOM_IN * (std::f64::consts::PI * orbit_t).sin(),
            pitch: -DROP_PITCH * punch,
            bearing: DROP_BEARING * (std::f64::consts::PI * drop_t).sin() + 360.0 * turn,
        });

        // Frozen for the duration of a fly-to, as the web demo's `draw` was:
        // it returned early while its own `flyTo` flag was set, and cleared the
        // flag on `moveend`.
        let animating = state.playing || state.vj.is_some();
        if animating && !flying {
            let mut map = map.borrow_mut();
            map.nudge_bearing(seconds * BEARING_DEG_PER_SEC);
            let hue_gain = 1.0
                + DROP_HUE_GAIN * punch
                + ORBIT_HUE_GAIN * (std::f64::consts::PI * orbit_t).sin();
            state.hue += seconds * HUE_DEG_PER_SEC * hue_gain;

            // The style's light follows the mean band level, as the web demo's
            // `setLight` did.
            if state.lit {
                let average = f64::from(levels.iter().sum::<f32>()) / crate::audio::BINS as f64;
                map.set_light(Light {
                    hue: state.hue.rem_euclid(360.0),
                    // The web demo's light was always half lightness.
                    lightness: 50.0,
                    saturation: (LIGHT_SATURATION_BASE + average * LIGHT_SATURATION_GAIN)
                        .min(100.0),
                    intensity: (average * LIGHT_INTENSITY_GAIN).min(1.0),
                });
            }
            let gain = 1.0 + DROP_HEIGHT_GAIN * punch;
            map.apply_levels(&levels, gain);
        }

        if map::push_state(&ui, &mut map.borrow_mut()) {
            state.frames += 1;
        }

        let window = state.fps_window.elapsed();
        if window >= Duration::from_secs(1) {
            state.fps = state.frames as f32 / window.as_secs_f32();
            if fps_logging() {
                // Two rates, because a low one means different things on either
                // side of the frame channel: the render thread not finishing
                // frames, or the UI not keeping up with the ones it finished.
                let rendered = map.borrow().rendered_count();
                let produced = rendered - state.rendered_shown;
                state.rendered_shown = rendered;
                eprintln!(
                    "fps: {:.1} shown, {:.1} rendered",
                    state.fps,
                    produced as f32 / window.as_secs_f32(),
                );
            }
            state.frames = 0;
            state.fps_window = Instant::now();
        }
        if state.status_shown.elapsed() >= STATUS_INTERVAL {
            state.status_shown = Instant::now();
            let camera = map.borrow().camera();
            // The still renderer only redraws on change, so frames per second
            // is only meaningful while the animation is running.
            let rate = if state.playing || state.vj.is_some() {
                format!(" · {:.0} fps", state.fps)
            } else {
                String::new()
            };
            apply_insets(&ui);
            // Naming the pad is the only feedback that it was picked up at all.
            let input = match state.gamepads.name() {
                Some(name) => format!("🎮 {name}"),
                None => "drag to pan, scroll to zoom".to_owned(),
            };
            let fresh = state
                .notice
                .as_ref()
                .is_some_and(|(_, posted)| posted.elapsed() < NOTICE_LINGER);
            if !fresh {
                state.notice = None;
                // The style's sources have to be credited, and this line is
                // the only text the map carries.
                let attribution = ui.get_attribution();
                let credit = if attribution.is_empty() {
                    String::new()
                } else {
                    format!(" · {attribution}")
                };
                ui.set_status(
                    format!(
                        "{:.4}, {:.4} · z{:.1}{rate} · {input}{credit}",
                        camera.lon, camera.lat, camera.zoom
                    )
                    .into(),
                );
            }
        }

        // Auto-advance at the end of a track, like the web demo's `ended` event.
        let ended = state.playing
            && !state.busy
            && state.track_started.elapsed() > END_OF_TRACK_GRACE
            && state.audio.finished();
        drop(state);
        if ended {
            step_to_next_after_end(&ui);
        }
    });
}

fn step_to_next_after_end(ui: &AppWindow) {
    let Some(state) = STATE.with(|slot| slot.borrow().clone()) else {
        return;
    };
    // `playing` is still set here, so `step_track` restarts on the next track.
    step_track(ui, &state, 1);
}

/// iOS has no `open` and no process spawning to run it with, so a URL goes to
/// `UIApplication`, which hands it to whichever app claims the scheme — Safari,
/// for the https links here.
#[cfg(target_os = "ios")]
fn open_in_browser(url: &str) {
    use objc2::MainThreadMarker;
    use objc2_foundation::{NSDictionary, NSString, NSURL};
    use objc2_ui_kit::UIApplication;

    // UIKit insists on the main thread, which is where Slint runs callbacks.
    let Some(main_thread) = MainThreadMarker::new() else {
        eprintln!("could not open {url}: not on the main thread");
        return;
    };
    let Some(target) = NSURL::URLWithString(&NSString::from_str(url)) else {
        eprintln!("could not open {url}: UIKit does not read it as a URL");
        return;
    };
    // SAFETY: the options dictionary is empty, so it holds no value whose type
    // could be the wrong one, and no completion handler is passed.
    unsafe {
        UIApplication::sharedApplication(main_thread).openURL_options_completionHandler(
            &target,
            &NSDictionary::new(),
            None,
        );
    }
}

#[cfg(not(target_os = "ios"))]
fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let command = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let command = ("xdg-open", vec![url]);

    if let Err(error) = std::process::Command::new(command.0)
        .args(command.1)
        .spawn()
    {
        eprintln!("could not open {url}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::action_for_button;

    #[test]
    fn the_keyboard_and_the_pad_agree_on_the_face_buttons() {
        // Two routes to the same four actions, so the risk is that one is
        // changed and the other is forgotten. Checked against the pad's own
        // mapping rather than against a second copy of the answer.
        for (key, button) in [
            ("a", gilrs::Button::South),
            ("b", gilrs::Button::East),
            ("x", gilrs::Button::West),
            ("y", gilrs::Button::North),
        ] {
            assert_eq!(
                face_button_action(key),
                action_for_button(button),
                "the {key} key and its button have drifted apart"
            );
        }
    }

    #[test]
    fn an_unknown_key_does_nothing() {
        assert_eq!(face_button_action("z"), None);
        assert_eq!(face_button_action(""), None);
    }
}

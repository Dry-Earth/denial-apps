//! The Camera window. A camera is judged on its picture, so it keeps to
//! Denial's mobile materials (denial/docs/MOBILE_APP_MATERIALS.md) as an
//! opaque window: always the dark palette on black, raised islands for the
//! controls, glass only over its own picture. The preview is centred, the
//! top pill holds the timer and the grid, the lenses sit on the preview, and
//! the last photo, the shutter and the camera switch are centred under it.
//! The gallery (`gallery`) shows the photos one by one and as a grid.

mod gallery;

use denial_look::words::{fill, tr};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use denial_look::mobile::GESTURE_INSET;
use denial_look::{Appearance, INSET, Look, SettingsWatch, Tween, decelerate, floating, motion, palette};
use denial_look_gpui::{Icon, chip, color, icon, island, solid};
use gpui::{
    App, AsyncApp, AsyncWindowContext, ClickEvent, Context, FocusHandle, Focusable, Font, FontWeight, ListState,
    ObjectFit, RenderImage, SharedString, Stateful, Subscription, Task, Transformation, WeakEntity, Window, actions,
    div, img, prelude::*, px, radians, relative,
};

use braun::client::Info;
use futures_lite::StreamExt;

use crate::engine::{Command, Commands, Event, Facing};
use crate::filters::{self, Filter};
use crate::library::{self, Loaded, Request};
use crate::roll::Roll;
use crate::session;

use gallery::{GridRow, Viewer};

actions!(camera, [Back]);

/// The top pill, which holds the timer and the grid.
const BAR: f32 = 44.0;
/// The shutter: a ring, a gap and the release disc.
const SHUTTER: f32 = 80.0;
const RING: f32 = 4.0;
const RELEASE: f32 = 64.0;
const RELEASE_PRESSED: f32 = 56.0;
const RELEASE_BUSY: f32 = 44.0;
/// The stop square the shutter shows during the timer.
const STOP: f32 = 26.0;
/// The last photo and the camera switch.
const SIDE: f32 = 52.0;
const SIDE_RADIUS: f32 = 12.0;
const ICON: f32 = 24.0;
/// The lens buttons on the preview, and their glass.
const ZOOM: f32 = 38.0;
const ZOOM_TINT: f32 = 0.35;
/// The crops each way's own camera offers.
const ZOOMS: [f32; 2] = [1.0, 2.0];
/// The timer's choices, seconds; 0 is off.
const TIMERS: [u32; 3] = [0, 3, 10];
/// Pro mode's manual shutter times, milliseconds.
const PRO_EXPOSURE_MS: [f32; 8] = [1.0, 2.0, 4.0, 8.0, 16.0, 33.0, 66.0, 125.0];
/// Pro mode's manual analogue gains, shown as ISO 100..1600.
const PRO_GAIN: [f32; 5] = [1.0, 2.0, 4.0, 8.0, 16.0];
/// The last photo grows from this part of its size when a photo is saved.
const ARRIVAL_FROM: f32 = 0.5;
/// The focus mark: it lands this much larger and settles.
const MARK: f32 = 64.0;
const MARK_LAND: f32 = 1.3;
const MARK_FOR: Duration = Duration::from_millis(900);
/// The rule-of-thirds lines.
const GRID_ALPHA: f32 = 0.4;
/// Tint over the blurred last frame while the camera opens.
const OPENING_TINT: f32 = 0.35;
/// The preview blinks dark this deep when the burst starts.
const BLINK: f32 = 0.75;
/// One turn of the developing arc.
const SPIN: Duration = Duration::from_millis(900);
const NOTICE: Duration = Duration::from_millis(motion::NOTICE);
/// Before asking logind again after it did not answer.
const LOCK_RETRY: Duration = Duration::from_secs(5);

enum State {
    Opening,
    Live,
    Failed(SharedString),
}

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Camera,
    Viewer,
    Grid,
}

/// The camera modes along the bottom of the iPhone-style camera screen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Photo,
    Video,
    Portrait,
    Pro,
}

/// Where the gallery was when the phone locked, for the unlock.
struct Place {
    screen: Screen,
    photo: Option<PathBuf>,
    from_grid: bool,
}

struct Mark {
    x: f32,
    y: f32,
    at: Instant,
    settle: Tween,
}

pub struct Camera {
    look: Look,
    font: Font,
    focus_handle: FocusHandle,
    commands: Commands,
    recycle: async_channel::Sender<Vec<u8>>,
    library: async_channel::Sender<Request>,
    screen: Screen,
    /// The screen fading in.
    entered: Option<Tween>,
    /// The window can be seen; Denial suspends it otherwise.
    shown: bool,
    /// What the camera was last told: closed (true) or open.
    closed: bool,

    /// The cameras braun offers.
    cameras: Vec<Info>,
    /// The camera open or opening.
    camera: Option<String>,
    facing: Facing,
    /// How many times as tall as it is wide the open camera's frame is,
    /// upright.
    aspect: f32,
    /// The open camera can focus.
    lens: bool,
    state: State,
    preview: Option<Arc<RenderImage>>,
    zoom: f32,
    grid: bool,
    /// Video mode: the shutter starts and stops a recording.
    video_mode: bool,
    /// A recording is running (confirmed by braun), or requested.
    recording: bool,
    record_pending: bool,
    /// The rear torch is on.
    torch: bool,
    /// Main rear camera opened in its 50MP 8192x6144 remosaic mode.
    high_res: bool,
    /// Main rear camera opened in its 8K 7680x4320 remosaic mode for video.
    video_8k: bool,
    /// Stock LUTs installed for photos; index 0 is no filter.
    filters: Vec<Filter>,
    filter_idx: usize,
    /// portraitd is computing a dual-camera depth map.
    portrait_busy: bool,
    /// Portrait depth blur preview is active.
    portrait_blur: bool,
    /// Pro mode shows manual exposure/gain controls.
    pro_mode: bool,
    pro_manual: bool,
    pro_exposure_idx: usize,
    pro_gain_idx: usize,
    /// Seconds the timer waits; 0 is off.
    timer: u32,
    /// When the timer takes the photo.
    countdown: Option<Instant>,
    _countdown: Option<Task<()>>,
    /// The burst is being taken.
    capturing: bool,
    /// Photos being developed.
    developing: usize,
    flash: Option<Tween>,
    mark: Option<Mark>,
    /// The switch's half turn when the cameras change.
    turn: Option<Tween>,
    /// The last photo growing into its place when it is saved.
    arrival: Option<Tween>,
    notice: Option<(SharedString, Instant)>,

    /// While the phone is locked, only the photos taken since.
    photos: Roll,
    /// The gallery as the lock left it.
    place: Option<Place>,
    /// A newer Camera runs: this one quits when its photos are developed.
    replaced: bool,
    thumbnails: HashMap<PathBuf, Arc<RenderImage>>,
    /// The photos the viewer shows and its neighbours, screen-sized.
    screens: HashMap<PathBuf, Arc<RenderImage>>,
    asked_thumbnails: HashSet<PathBuf>,
    asked_screens: HashSet<PathBuf>,
    /// The zoomed photo at its full size, and the one asked for.
    full: Option<(PathBuf, Arc<RenderImage>)>,
    asked_full: Option<PathBuf>,
    viewer: Viewer,
    /// The grid's rows, a day's caption or a row of its photos, worked out
    /// when the photos change.
    grid_rows: Vec<GridRow>,
    grid_list: ListState,
    /// The status bar's height over the window, where Camera lays itself
    /// out under it.
    status_top: f32,

    _insets: Option<Subscription>,
    _events: Task<()>,
    _loaded: Task<()>,
    _settings: Task<()>,
    _lock: Task<()>,
    _replaced: Task<()>,
    _visibility: Subscription,
}

impl Focusable for Camera {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Denial's look as the camera wears it: dark and opaque whatever the
/// appearance, so nothing but the picture colours what is seen.
fn camera_look() -> Look {
    let mut look = Look::load();
    look.appearance = Appearance::Dark;
    look.palette = palette::DARK;
    look.window_alpha = 1.0;
    look.panel_alpha = 1.0;
    look
}

impl Camera {
    pub fn new(
        commands: Commands,
        events: async_channel::Receiver<Event>,
        recycle: async_channel::Sender<Vec<u8>>,
        library: async_channel::Sender<Request>,
        loaded: async_channel::Receiver<Loaded>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // On a phone the camera reaches the top of the screen: photos show
        // under the status bar, and the bars sit below it.
        let (status_top, insets) = denial_look_gpui::under_status_bar(window, cx, |this: &mut Self| &mut this.status_top);
        let look = camera_look();
        Self {
            font: gpui::font(look.font_family(&cx.text_system().all_font_names())),
            look,
            focus_handle: cx.focus_handle(),
            commands,
            recycle,
            library,
            screen: Screen::Camera,
            entered: None,
            shown: true,
            closed: false,
            cameras: Vec::new(),
            camera: None,
            facing: Facing::Back,
            aspect: 4.0 / 3.0,
            lens: false,
            state: State::Opening,
            preview: None,
            zoom: 1.0,
            grid: false,
            video_mode: false,
            recording: false,
            record_pending: false,
            torch: false,
            high_res: true,
            video_8k: false,
            filters: filters::available(),
            filter_idx: 0,
            portrait_busy: false,
            portrait_blur: false,
            pro_mode: false,
            pro_manual: false,
            pro_exposure_idx: 4,
            pro_gain_idx: 0,
            timer: 0,
            countdown: None,
            _countdown: None,
            capturing: false,
            developing: 0,
            flash: None,
            mark: None,
            turn: None,
            arrival: None,
            notice: None,
            // None before logind says that the phone is not locked: over
            // the lock screen not even the first frame has an older photo.
            photos: Roll::new(Instant::now()),
            place: None,
            replaced: false,
            thumbnails: HashMap::new(),
            screens: HashMap::new(),
            asked_thumbnails: HashSet::new(),
            asked_screens: HashSet::new(),
            full: None,
            asked_full: None,
            viewer: Viewer::default(),
            grid_rows: Vec::new(),
            grid_list: denial_look_gpui::list_state(0),
            status_top,
            _insets: insets,
            _events: cx.spawn_in(window, async move |this, cx| Self::follow(this, events, cx).await),
            _loaded: cx.spawn_in(window, async move |this, cx| Self::follow_library(this, loaded, cx).await),
            _settings: cx.spawn(async move |this, cx| Self::follow_settings(this, cx).await),
            _lock: cx.spawn_in(window, async move |this, cx| Self::follow_lock(this, cx).await),
            _replaced: cx.spawn(async move |this, cx| Self::follow_replaced(this, cx).await),
            // Denial suspends a window no one can see; the camera closes
            // with it.
            _visibility: cx.observe_window_visibility(window, |this, visibility, _, _| {
                this.shown = visibility.is_visible();
                this.sync_camera();
            }),
        }
    }

    /// Follows whether the phone is locked; what cannot be read is locked.
    async fn follow_lock(this: WeakEntity<Self>, cx: &mut AsyncWindowContext) {
        loop {
            if let Err(error) = Self::read_lock(&this, cx).await {
                eprintln!("camera: reading whether the phone is locked: {error}");
            }
            if this.update_in(cx, |view, window, cx| view.lock(window, cx)).is_err() {
                return;
            }
            cx.background_executor().timer(LOCK_RETRY).await;
        }
    }

    async fn read_lock(this: &WeakEntity<Self>, cx: &mut AsyncWindowContext) -> zbus::Result<()> {
        let bus = zbus::Connection::system().await?;
        let session = session::graphical(&bus).await?;
        let mut changes = session.receive_locked_hint_changed().await;
        loop {
            let taken = if session.locked_hint().await? {
                this.update_in(cx, |view, window, cx| view.lock(window, cx))
            } else {
                let all = cx.background_spawn(async { library::photos() }).await;
                // It may have locked while they were listed.
                if session.locked_hint().await? {
                    continue;
                }
                this.update_in(cx, |view, window, cx| view.unlock(all, window, cx))
            };
            if taken.is_err() || changes.next().await.is_none() {
                return Ok(());
            }
        }
    }

    /// The phone locked: everything of the photos so far goes, off the
    /// screen and out of memory, and the camera screen is all there is.
    fn lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.photos.locked() && self.screen != Screen::Camera {
            self.place = Some(Place {
                screen: self.screen,
                photo: self.photos.get(self.viewer.index).cloned(),
                from_grid: self.viewer.from_grid,
            });
        }
        if !self.photos.lock(Instant::now()) {
            return;
        }
        self.cancel_countdown();
        self.screen = Screen::Camera;
        self.entered = None;
        self.arrival = None;
        self.notice = None;
        self.viewer = Viewer::default();
        let shown = self.thumbnails.drain().chain(self.screens.drain()).chain(self.full.take());
        for (_, image) in shown {
            let _ = window.drop_image(image);
        }
        if let Some(preview) = self.preview.take() {
            let _ = window.drop_image(preview);
            self.state = State::Opening;
        }
        self.asked_thumbnails.clear();
        self.asked_screens.clear();
        self.asked_full = None;
        self.regroup();
        self.sync_camera();
        cx.notify();
    }

    /// The phone is unlocked: `all` the photos are back, under whatever is on
    /// screen. A gallery the lock closed opens where it was.
    fn unlock(&mut self, all: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.photos.locked() {
            return;
        }
        let shown = self.photos.get(self.viewer.index).cloned();
        self.photos.unlock(all);
        self.regroup();
        if let Some(newest) = self.photos.first().cloned() {
            self.ask_thumbnail(newest);
        }
        let index = |photo: Option<PathBuf>| self.photos.iter().position(|at| Some(at) == photo.as_ref());
        match (self.screen, self.place.take()) {
            (Screen::Camera, Some(place)) => {
                let at = index(place.photo);
                if place.screen == Screen::Grid {
                    self.screen = Screen::Grid;
                } else if let Some(index) = at {
                    self.screen = Screen::Viewer;
                    self.viewer = Viewer::at(index, place.from_grid);
                }
                self.sync_camera();
            }
            (Screen::Viewer, _) => self.viewer.index = index(shown).unwrap_or(0),
            _ => {}
        }
        self.keep_screens(window);
        cx.notify();
    }

    /// Quits once a newer Camera has taken over and no photo is developing.
    async fn follow_replaced(this: WeakEntity<Self>, cx: &mut AsyncApp) {
        if let Err(error) = session::replaced(crate::APP_ID).await {
            return eprintln!("camera: following newer Cameras: {error}");
        }
        let _ = this.update(cx, |view, cx| {
            view.replaced = true;
            view.quit_if_replaced(cx);
        });
    }

    fn quit_if_replaced(&self, cx: &mut Context<Self>) {
        if self.replaced && self.developing == 0 {
            cx.quit();
        }
    }

    async fn follow(this: WeakEntity<Self>, events: async_channel::Receiver<Event>, cx: &mut AsyncWindowContext) {
        while let Ok(event) = events.recv().await {
            if this
                .update_in(cx, |view, window, cx| view.event(event, window, cx))
                .is_err()
            {
                return;
            }
        }
    }

    async fn follow_library(
        this: WeakEntity<Self>,
        loaded: async_channel::Receiver<Loaded>,
        cx: &mut AsyncWindowContext,
    ) {
        while let Ok(image) = loaded.recv().await {
            if this
                .update_in(cx, |view, window, cx| view.loaded(image, window, cx))
                .is_err()
            {
                return;
            }
        }
    }

    /// Takes Denial's look afresh whenever its settings change.
    async fn follow_settings(this: WeakEntity<Self>, cx: &mut AsyncApp) {
        let mut watch = match SettingsWatch::new() {
            Ok(watch) => watch,
            Err(error) => return eprintln!("camera: following Denial's settings: {error}"),
        };
        loop {
            if let Err(error) = watch.changed().await {
                return eprintln!("camera: following Denial's settings: {error}");
            }
            let look = cx.background_spawn(async { camera_look() }).await;
            let taken = this.update(cx, |view, cx| {
                view.font = gpui::font(look.font_family(&cx.text_system().all_font_names()));
                view.look = look;
                cx.notify();
            });
            if taken.is_err() {
                return;
            }
        }
    }

    fn event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            // Opening lasts until the first frame: the last frame shown
            // stays blurred until then.
            Event::Cameras(cameras) => {
                // The camera thread opens the main back camera until told
                // otherwise.
                if self.camera.is_none() {
                    self.camera = Facing::Back.camera(&cameras).map(|camera| camera.id.clone());
                }
                self.cameras = cameras;
            }
            Event::Opened { id, aspect, lens } => {
                if let Some(camera) = self.cameras.iter().find(|camera| camera.id == id) {
                    self.facing = Facing::of(camera);
                }
                self.camera = Some(id);
                self.aspect = aspect;
                self.lens = lens;
                if self.pro_mode && self.pro_manual {
                    self.send_pro_exposure();
                }
            }
            Event::Preview(image) => {
                if let Some(old) = self.preview.replace(image) {
                    let _ = window.drop_image(old.clone());
                    if let Ok(old) = Arc::try_unwrap(old)
                        && let Some(frame) = old.into_frames().into_iter().next()
                    {
                        let _ = self.recycle.try_send(frame.image.into_bytes());
                    }
                }
                self.state = State::Live;
            }
            Event::Captured => self.capturing = false,
            Event::Saved(path, shot) => {
                self.developing = self.developing.saturating_sub(1);
                if self.photos.saved(path.clone(), shot) {
                    self.regroup();
                    // The viewer keeps showing the photo it showed.
                    if self.screen != Screen::Camera {
                        self.viewer.index += 1;
                    }
                }
                if self.photos.contains(&path) {
                    self.ask_thumbnail(path);
                    self.arrival = Some(self.look.tween(motion::NEW_MESSAGE));
                }
                self.note(tr("Saved to Pictures"));
                self.quit_if_replaced(cx);
            }
            Event::PhotoFailed(error) => {
                self.capturing = false;
                self.developing = self.developing.saturating_sub(1);
                self.note(error);
                self.quit_if_replaced(cx);
            }
            Event::Recording { .. } => {
                self.record_pending = false;
                self.recording = true;
                self.note(tr("Recording").to_string());
            }
            Event::RecordSaved(_, _, _) => {
                self.record_pending = false;
                self.recording = false;
                self.note(tr("Video saved").to_string());
            }
            Event::RecordFailed(error) => {
                self.record_pending = false;
                self.recording = false;
                self.note(fill("Recording failed: {error}", &[("error", &error)]));
            }
            Event::DepthSaved(_) => {
                self.portrait_busy = false;
                self.portrait_blur = true;
                self.state = State::Opening;
                self.note(tr("Portrait ready").to_string());
                let _ = self.commands.try_send(Command::PortraitDone(true));
            }
            Event::DepthFailed(error) => {
                self.portrait_busy = false;
                self.portrait_blur = false;
                self.state = State::Opening;
                self.note(fill("Portrait: {error}", &[("error", &error)]));
                let _ = self.commands.try_send(Command::PortraitDone(false));
            }
            Event::Failed(error) => {
                self.recording = false;
                self.record_pending = false;
                self.state = State::Failed(error.into());
            }
        }
        cx.notify();
    }

    fn loaded(&mut self, image: Loaded, window: &mut Window, cx: &mut Context<Self>) {
        match image {
            Loaded::Thumbnail(path, image) => {
                if self.photos.contains(&path) {
                    self.thumbnails.insert(path, image);
                } else {
                    let _ = window.drop_image(image);
                }
            }
            Loaded::Screen(path, image) => {
                if self.wanted_screens().contains(&path) {
                    self.screens.insert(path, image);
                } else {
                    self.asked_screens.remove(&path);
                    let _ = window.drop_image(image);
                }
            }
            Loaded::Full(path, image) => {
                if self.wanted_full().as_ref() == Some(&path) {
                    if let Some((_, old)) = self.full.replace((path, image)) {
                        let _ = window.drop_image(old);
                    }
                } else {
                    let _ = window.drop_image(image);
                }
            }
            Loaded::Failed(path) => eprintln!("camera: cannot show {}", path.display()),
        }
        cx.notify();
    }

    fn ask_thumbnail(&mut self, path: PathBuf) {
        if self.asked_thumbnails.insert(path.clone()) {
            let _ = self.library.try_send(Request::Thumbnail(path));
        }
    }

    fn note(&mut self, text: impl Into<SharedString>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    /// Opens the camera on the camera screen while the window is seen, and
    /// closes it otherwise.
    fn sync_camera(&mut self) {
        let closed = !self.shown || self.screen != Screen::Camera;
        if closed != self.closed && self.commands.try_send(Command::Hide(closed)).is_ok() {
            self.closed = closed;
            if closed {
                self.torch = false;
            } else {
                self.state = State::Opening;
            }
        }
    }

    fn go(&mut self, screen: Screen, cx: &mut Context<Self>) {
        if screen != Screen::Camera {
            self.cancel_countdown();
        }
        self.screen = screen;
        self.entered = Some(self.look.tween(motion::IN));
        self.sync_camera();
        cx.notify();
    }

    /// The shutter: the photo now, or after the timer; during the timer, a
    /// stop.
    fn release(&mut self, cx: &mut Context<Self>) {
        if self.countdown.is_some() {
            self.cancel_countdown();
            cx.notify();
        } else if self.timer > 0 {
            if matches!(self.state, State::Live) && !self.capturing {
                self.start_countdown(cx);
            }
        } else {
            self.shoot(cx);
        }
    }

    fn start_countdown(&mut self, cx: &mut Context<Self>) {
        self.countdown = Some(Instant::now() + Duration::from_secs(self.timer.into()));
        self._countdown = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let waiting = this.update(cx, |view, cx| {
                    let Some(end) = view.countdown else {
                        return false;
                    };
                    cx.notify();
                    if Instant::now() < end {
                        return true;
                    }
                    view.countdown = None;
                    view.shoot(cx);
                    false
                });
                if !matches!(waiting, Ok(true)) {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn cancel_countdown(&mut self) {
        self.countdown = None;
        self._countdown = None;
    }

    fn shoot(&mut self, cx: &mut Context<Self>) {
        if self.capturing || !matches!(self.state, State::Live) {
            return;
        }
        if self.commands.try_send(Command::Shoot).is_ok() {
            self.capturing = true;
            self.developing += 1;
            self.flash = Some(self.look.tween(motion::OUT));
            cx.notify();
        }
    }

    /// Turns to the other way's own camera.
    fn switch(&mut self, cx: &mut Context<Self>) {
        let next = self.facing.other();
        let Some(id) = next.camera(&self.cameras).map(|camera| camera.id.clone()) else {
            return;
        };
        if self.open(id) {
            self.facing = next;
            self.turn = Some(self.look.tween(motion::SLIDE));
            cx.notify();
        }
    }

    /// Opens camera `id`, unless a burst is being taken; true if asked.
    fn open(&mut self, id: String) -> bool {
        if self.capturing || self.recording || self.record_pending || self.portrait_busy {
            return false;
        }
        self.reset_resolution();
        if self.torch {
            self.torch = false;
            let _ = self.commands.try_send(Command::Torch(false));
        }
        if self.commands.try_send(Command::Open(id.clone())).is_err() {
            return false;
        }
        self.camera = Some(id);
        self.state = State::Opening;
        self.mark = None;
        true
    }

    fn record(&mut self, cx: &mut Context<Self>) {
        if self.portrait_busy || !matches!(self.state, State::Live) {
            return;
        }
        if self.recording {
            if self.commands.try_send(Command::RecordStop).is_ok() {
                self.record_pending = true;
                self.note(tr("Saving video...").to_string());
                cx.notify();
            }
        } else if !self.record_pending && self.commands.try_send(Command::RecordStart).is_ok() {
            self.record_pending = true;
            cx.notify();
        }
    }

    fn toggle_torch(&mut self, cx: &mut Context<Self>) {
        if self.portrait_busy || self.recording || self.record_pending {
            return;
        }
        let on = !self.torch;
        if self.commands.try_send(Command::Torch(on)).is_ok() {
            self.torch = on;
            cx.notify();
        }
    }

    fn send_pro_exposure(&self) {
        let exposure_us = PRO_EXPOSURE_MS[self.pro_exposure_idx] * 1000.0;
        let gain = PRO_GAIN[self.pro_gain_idx];
        let _ = self.commands.try_send(Command::Exposure(Some((exposure_us, gain))));
    }

    fn mode(&self) -> Mode {
        if self.pro_mode {
            Mode::Pro
        } else if self.video_mode {
            Mode::Video
        } else if self.portrait_blur || self.portrait_busy {
            Mode::Portrait
        } else {
            Mode::Photo
        }
    }

    /// Leaves Pro mode and returns exposure to auto.
    fn leave_pro(&mut self) {
        self.pro_mode = false;
        if self.pro_manual {
            self.pro_manual = false;
            let _ = self.commands.try_send(Command::Exposure(None));
        }
    }

    /// Selects one of the bottom mode labels. Video, Portrait and Pro are
    /// mutually exclusive; leaving Portrait turns its blur off.
    fn select_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.capturing || self.recording || self.record_pending || self.portrait_busy || self.countdown.is_some() {
            return;
        }
        if self.mode() == mode {
            return;
        }
        self.reset_resolution();
        match mode {
            Mode::Photo => {
                self.leave_pro();
                self.video_mode = false;
                if self.portrait_blur && self.commands.try_send(Command::PortraitBlur(false)).is_ok() {
                    self.portrait_blur = false;
                    self.state = State::Opening;
                    self.note(tr("Portrait off").to_string());
                }
            }
            Mode::Video => {
                self.leave_pro();
                if self.portrait_blur && self.commands.try_send(Command::PortraitBlur(false)).is_ok() {
                    self.portrait_blur = false;
                    self.state = State::Opening;
                }
                self.video_mode = true;
            }
            Mode::Portrait => {
                self.leave_pro();
                self.video_mode = false;
                if !self.portrait_blur {
                    if self.commands.try_send(Command::Portrait).is_ok() {
                        self.portrait_busy = true;
                        self.torch = false;
                        self.state = State::Opening;
                        self.note(tr("Portrait depth...").to_string());
                    }
                }
            }
            Mode::Pro => {
                self.video_mode = false;
                if self.portrait_blur && self.commands.try_send(Command::PortraitBlur(false)).is_ok() {
                    self.portrait_blur = false;
                    self.state = State::Opening;
                }
                self.pro_mode = true;
            }
        }
        cx.notify();
    }

    fn pro_adjust_exposure(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.pro_mode {
            return;
        }
        let next = (self.pro_exposure_idx as isize + delta).clamp(0, PRO_EXPOSURE_MS.len() as isize - 1) as usize;
        if next != self.pro_exposure_idx {
            self.pro_exposure_idx = next;
            self.pro_manual = true;
            self.send_pro_exposure();
            cx.notify();
        }
    }

    fn pro_adjust_gain(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.pro_mode {
            return;
        }
        let next = (self.pro_gain_idx as isize + delta).clamp(0, PRO_GAIN.len() as isize - 1) as usize;
        if next != self.pro_gain_idx {
            self.pro_gain_idx = next;
            self.pro_manual = true;
            self.send_pro_exposure();
            cx.notify();
        }
    }

    fn pro_auto(&mut self, cx: &mut Context<Self>) {
        if self.pro_manual {
            self.pro_manual = false;
            let _ = self.commands.try_send(Command::Exposure(None));
            cx.notify();
        }
    }

    /// True when the open camera is the main rear camera, the only sensor
    /// with 50MP/8K remosaic modes.
    fn main_back(&self) -> bool {
        self.facing == Facing::Back
            && self
                .cameras
                .iter()
                .any(|camera| Some(camera.id.as_str()) == self.camera.as_deref() && camera.role == "main")
    }

    /// Restores the default maximum-resolution main camera mode (8192x6144).
    fn reset_resolution(&mut self) {
        if self.high_res && !self.video_8k {
            return;
        }
        self.high_res = true;
        self.video_8k = false;
        let _ = self.commands.try_send(Command::Resolution(Some((8192, 6144))));
    }

    fn toggle_high_res(&mut self, cx: &mut Context<Self>) {
        if !self.main_back() || self.mode() != Mode::Photo || self.capturing || self.recording || self.record_pending || self.portrait_busy {
            return;
        }
        let on = !self.high_res;
        let resolution = if on { Some((8192, 6144)) } else { Some((4096, 3072)) };
        if self.commands.try_send(Command::Resolution(resolution)).is_ok() {
            self.high_res = on;
            self.video_8k = false;
            self.state = State::Opening;
            self.note(if on { tr("50MP mode") } else { tr("50MP off") });
            cx.notify();
        }
    }

    fn toggle_video_8k(&mut self, cx: &mut Context<Self>) {
        if !self.main_back() || self.mode() != Mode::Video || self.recording || self.record_pending || self.portrait_busy || self.capturing {
            return;
        }
        let on = !self.video_8k;
        let resolution = if on { Some((7680, 4320)) } else { Some((8192, 6144)) };
        if self.commands.try_send(Command::Resolution(resolution)).is_ok() {
            self.video_8k = on;
            self.high_res = false;
            self.state = State::Opening;
            self.note(if on { tr("8K video") } else { tr("8K off") });
            cx.notify();
        }
    }

    /// Cycles the installed stock LUT filters: off, then each filter. The
    /// LUT is applied to developed photos on their way into the gallery.
    fn cycle_filter(&mut self, cx: &mut Context<Self>) {
        let count = self.filters.len();
        if count == 0 {
            return;
        }
        self.filter_idx = (self.filter_idx + 1) % (count + 1);
        let filter = (self.filter_idx > 0).then(|| self.filters[self.filter_idx - 1].clone());
        let label = filter
            .as_ref()
            .map_or_else(|| tr("Filter off").to_string(), |filter| filter.label.clone());
        if self.commands.try_send(Command::Filter(filter)).is_ok() {
            self.note(label);
            cx.notify();
        }
    }

    /// A lens button: camera `id` at `crop`.
    fn pick(&mut self, id: &str, crop: f32, cx: &mut Context<Self>) {
        if self.camera.as_deref() != Some(id) && !self.open(id.to_string()) {
            return;
        }
        self.set_zoom(crop, cx);
        cx.notify();
    }

    /// The lens buttons facing this way, widest first: this way's own
    /// camera at each of `ZOOMS`, and each other camera the device places
    /// against the main one. Each is the camera, its crop and the main
    /// camera's zoom that shows the same.
    fn lenses(&self) -> Vec<(String, f32, f32)> {
        let Some(own) = self.facing.camera(&self.cameras) else {
            return Vec::new();
        };
        let base = own.zoom.unwrap_or(1.0);
        let mut lenses: Vec<_> = ZOOMS.iter().map(|&crop| (own.id.clone(), crop, base * crop)).collect();
        lenses.extend(
            self.facing
                .cameras(&self.cameras)
                .filter(|camera| camera.id != own.id)
                .filter_map(|camera| Some((camera.id.clone(), 1.0, camera.zoom?))),
        );
        lenses.sort_by(|a, b| a.2.total_cmp(&b.2));
        lenses
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        if zoom != self.zoom && self.commands.try_send(Command::Zoom(zoom)).is_ok() {
            self.zoom = zoom;
            self.mark = None;
            cx.notify();
        }
    }

    fn focus_at(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        if !self.lens || !matches!(self.state, State::Live) {
            return;
        }
        if self.commands.try_send(Command::Focus(x, y)).is_ok() {
            self.mark = Some(Mark {
                x,
                y,
                at: Instant::now(),
                settle: self.look.tween(motion::LIFT),
            });
            cx.notify();
        }
    }

    fn back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        match self.screen {
            Screen::Camera => {}
            Screen::Viewer => self.viewer_back(window, cx),
            Screen::Grid => self.go(Screen::Camera, cx),
        }
    }

    /// The upright frame of the whole sensor image inside the window, drawn
    /// with `ObjectFit::Contain` (letterboxed, never cropped): what the
    /// viewfinder shows is exactly what the photo captures. Used to map taps
    /// to the sensor and to draw the grid and focus mark.
    fn frame_rect(&self, width: f32, height: f32) -> (f32, f32, f32, f32) {
        let aspect = self.aspect.max(0.01);
        let screen_aspect = (height / width.max(1.0)).max(0.01);
        let (w, h) = if aspect > screen_aspect {
            (height / aspect, height)
        } else {
            (width, width * aspect)
        };
        ((width - w) / 2.0, (height - h) / 2.0, w, h)
    }

    fn animating(&self, now: Instant) -> bool {
        let running = |tween: &Option<Tween>| tween.is_some_and(|tween| tween.running(now));
        running(&self.entered)
            || match self.screen {
                Screen::Camera => {
                    running(&self.flash)
                        || running(&self.turn)
                        || running(&self.arrival)
                        || self.developing > 0
                        || self.mark.as_ref().is_some_and(|mark| now - mark.at < MARK_FOR)
                        || self.notice.as_ref().is_some_and(|(_, at)| now - *at < NOTICE)
                }
                Screen::Viewer => self.viewer.animating(now),
                Screen::Grid => false,
            }
    }

    /// A raised round control: its pressed fill is the control colour.
    fn round(&self, id: &'static str, diameter: f32) -> Stateful<gpui::Div> {
        let pressed = solid(self.look.palette.control);
        island(&self.look)
            .id(id)
            .flex_none()
            .size(px(diameter))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .active(move |control| control.bg(pressed))
    }

    /// The floating top row over the full-screen preview: torch on the left,
    /// the timer and grid in a glass pill on the right.
    fn top_bar(&self, top: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let glass = color(look.palette.glass, 0.38);
        let blur = px(floating::BACKDROP_BLUR);
        let tint = |on: bool| solid(if on { look.accent } else { look.palette.foreground });
        let pressed = solid(look.palette.control);
        let button = |id: &'static str| {
            div()
                .id(id)
                .h_full()
                .min_w(px(BAR))
                .px(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .rounded_full()
                .cursor_pointer()
                .active(move |button| button.bg(pressed))
        };
        let timer_on = self.timer > 0;
        let timer = button("timer")
            .child(icon(Icon::Timer, px(20.), tint(timer_on)))
            .when(timer_on, |button| {
                button
                    .text_color(tint(true))
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(fill("{seconds} s", &[("seconds", &self.timer.to_string())]))
            })
            .on_click(cx.listener(|this, _, _, cx| {
                let at = TIMERS.iter().position(|&timer| timer == this.timer).unwrap_or(0);
                this.timer = TIMERS[(at + 1) % TIMERS.len()];
                this.note(match this.timer {
                    0 => tr("Timer off").to_string(),
                    seconds => fill("Timer {seconds} s", &[("seconds", &seconds.to_string())]),
                });
                cx.notify();
            }));
        let grid = button("grid")
            .child(icon(Icon::Gridlines, px(20.), tint(self.grid)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.grid = !this.grid;
                cx.notify();
            }));
        let torch = div()
            .id("torch")
            .occlude()
            .size(px(BAR))
            .rounded_full()
            .bg(glass)
            .backdrop_blur(blur)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .active(move |button| button.bg(pressed))
            .child(icon(Icon::Sun, px(20.), tint(self.torch)))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_torch(cx)));
        let badge = |id: &'static str, label: String, on: bool| {
            div()
                .id(id)
                .occlude()
                .h(px(BAR))
                .px(px(14.))
                .rounded_full()
                .bg(if on { color(look.accent, 0.30) } else { glass })
                .backdrop_blur(blur)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .active(move |button| button.bg(pressed))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tint(on))
                .child(label)
        };
        let high_res = badge("high-res", "50MP".to_string(), self.high_res)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_high_res(cx)));
        let video_8k = badge("video-8k", "8K".to_string(), self.video_8k)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_video_8k(cx)));
        let filter_label = if self.filter_idx == 0 {
            tr("FX").to_string()
        } else {
            self.filters
                .get(self.filter_idx - 1)
                .map(|filter| filter.label.chars().take(9).collect::<String>())
                .unwrap_or_else(|| tr("FX").to_string())
        };
        let filter_button = badge("filter", filter_label, self.filter_idx > 0)
            .on_click(cx.listener(|this, _, _, cx| this.cycle_filter(cx)));
        let torch_slot = if self.facing == Facing::Back { Some(torch) } else { None };
        let show_high_res = self.main_back() && self.mode() == Mode::Photo;
        let show_8k = self.main_back() && self.mode() == Mode::Video;
        let show_filter = !self.filters.is_empty() && self.mode() != Mode::Video;
        div()
            .absolute()
            .top(px(top))
            .left(px(INSET))
            .right(px(INSET))
            .h(px(BAR))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .children(torch_slot)
                    .when(show_high_res, |group| group.child(high_res))
                    .when(show_8k, |group| group.child(video_8k))
                    .when(show_filter, |group| group.child(filter_button)),
            )
            .child(
                div()
                    .occlude()
                    .h_full()
                    .rounded_full()
                    .bg(glass)
                    .backdrop_blur(blur)
                    .p(px(2.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(timer)
                    .child(grid),
            )
    }

    /// The full-frame preview behind every control. It is drawn with
    /// `ObjectFit::Contain`; taps are mapped through the same centred frame
    /// rectangle as the grid and focus mark.
    fn preview(&self, width: f32, height: f32, now: Instant, cx: &mut Context<Self>) -> impl IntoElement {
        let (ix, iy, iw, ih) = self.frame_rect(width, height);
        let look = &self.look;
        let layer = || div().absolute().inset_0();
        let mut area = div()
            .id("preview")
            .absolute()
            .inset_0()
            .bg(solid(look.palette.canvas))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let at = event.position();
                let x = (f32::from(at.x) - ix) / iw.max(1.0);
                let y = (f32::from(at.y) - iy) / ih.max(1.0);
                this.focus_at(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), cx);
            }));
        if let Some(image) = &self.preview
            && !matches!(self.state, State::Failed(_))
        {
            area = area.child(img(image.clone()).size_full().object_fit(ObjectFit::Contain));
            if matches!(self.state, State::Opening) {
                area = area.child(
                    layer()
                        .backdrop_blur(px(floating::BACKDROP_BLUR))
                        .bg(color(look.palette.glass, OPENING_TINT)),
                );
            }
        }
        // Soft scrims top and bottom keep white controls readable over a
        // bright scene; each strip is translucent black so the preview stays
        // visible beneath.
        area = area
            .child(div().absolute().top_0().left_0().right_0().h(px(150.)).bg(color(0x000000, 0.08)))
            .child(div().absolute().top_0().left_0().right_0().h(px(96.)).bg(color(0x000000, 0.12)))
            .child(div().absolute().bottom_0().left_0().right_0().h(px(420.)).bg(color(0x000000, 0.08)))
            .child(div().absolute().bottom_0().left_0().right_0().h(px(280.)).bg(color(0x000000, 0.10)))
            .child(div().absolute().bottom_0().left_0().right_0().h(px(160.)).bg(color(0x000000, 0.12)));
        if self.grid {
            let line = || div().absolute().bg(color(0xffffff, GRID_ALPHA));
            for third in [1.0 / 3.0, 2.0 / 3.0] {
                area = area
                    .child(line().top(px(iy + ih * third)).left(px(ix)).w(px(iw)).h(px(1.)))
                    .child(line().left(px(ix + iw * third)).top(px(iy)).h(px(ih)).w(px(1.)));
            }
        }
        if let Some(flash) = self.flash.filter(|flash| flash.running(now)) {
            let t = flash.progress(now);
            area = area.child(layer().bg(color(0x000000, BLINK * (1.0 - t))));
        }
        if let Some(mark) = self.mark.as_ref().filter(|mark| now - mark.at < MARK_FOR) {
            let t = (now - mark.at).as_secs_f32() / MARK_FOR.as_secs_f32();
            let land = MARK_LAND + (1.0 - MARK_LAND) * decelerate(mark.settle.progress(now));
            let size = MARK * land;
            area = area.child(
                div()
                    .absolute()
                    .left(px(ix + mark.x * iw - size / 2.0))
                    .top(px(iy + mark.y * ih - size / 2.0))
                    .size(px(size))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(color(0xffffff, 0.9 * (1.0 - t * t))),
            );
        }
        if let Some(end) = self.countdown {
            let left = end.saturating_duration_since(now).as_secs_f32().ceil().max(1.0);
            area = area.child(
                layer().flex().items_center().justify_center().child(
                    div()
                        .text_size(px(120.))
                        .font_weight(FontWeight::LIGHT)
                        .text_color(solid(0xffffff))
                        .child(format!("{left}")),
                ),
            );
        }
        let message = match &self.state {
            State::Failed(error) => Some(error.clone()),
            State::Opening | State::Live => None,
        };
        area = area.children(message.map(|message| {
            div().absolute().inset_0().flex().items_center().justify_center().p(px(24.)).child(
                island(look)
                    .p(px(16.))
                    .text_size(px(15.))
                    .text_color(solid(look.palette.foreground))
                    .child(message),
            )
        }));
        area
    }

    /// Pro mode's manual exposure and gain controls, floating over the
    /// bottom of the preview above the lenses.
    fn pro_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let foreground = look.palette.foreground;
        let pressed = solid(look.palette.control);
        let button = |id: &'static str, glyph: Icon| {
            div()
                .id(id)
                .flex_none()
                .size(px(30.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .active(move |button| button.bg(pressed))
                .child(icon(glyph, px(16.), solid(foreground)))
        };
        let auto_color = if self.pro_manual { foreground } else { look.accent };
        let auto = div()
            .id("pro-auto")
            .flex_none()
            .h(px(30.))
            .px(px(10.))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(solid(auto_color))
            .active(move |button| button.bg(pressed))
            .child(tr("Auto").to_string())
            .on_click(cx.listener(|this, _, _, cx| this.pro_auto(cx)));
        let exp_minus = button("pro-exp-minus", Icon::Minus)
            .on_click(cx.listener(|this, _, _, cx| this.pro_adjust_exposure(-1, cx)));
        let exp_plus = button("pro-exp-plus", Icon::Plus)
            .on_click(cx.listener(|this, _, _, cx| this.pro_adjust_exposure(1, cx)));
        let gain_minus = button("pro-gain-minus", Icon::Minus)
            .on_click(cx.listener(|this, _, _, cx| this.pro_adjust_gain(-1, cx)));
        let gain_plus = button("pro-gain-plus", Icon::Plus)
            .on_click(cx.listener(|this, _, _, cx| this.pro_adjust_gain(1, cx)));
        let exposure = PRO_EXPOSURE_MS[self.pro_exposure_idx];
        let gain = PRO_GAIN[self.pro_gain_idx];
        let row = || {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .h(px(32.))
        };
        let label = |text: String| {
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(foreground, 0.8))
                .child(text)
        };
        let value = |text: String| {
            div()
                .min_w(px(64.))
                .flex()
                .justify_center()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(solid(foreground))
                .child(text)
        };
        div()
            .occlude()
            .w_full()
            .p(px(8.))
            .rounded(px(look.group_radius()))
            .bg(color(look.palette.glass, 0.55))
            .backdrop_blur(px(floating::BACKDROP_BLUR))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                row()
                    .child(label(tr("Shutter").to_string()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(exp_minus)
                            .child(value(format!("{exposure:.0} ms")))
                            .child(exp_plus),
                    )
                    .child(auto),
            )
            .child(
                row()
                    .child(label(tr("ISO").to_string()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(gain_minus)
                            .child(value(format!("{}", (gain * 100.0).round() as u32)))
                            .child(gain_plus),
                    )
                    .child(div().min_w(px(40.))),
            )
    }

    /// The lenses on the preview, on glass over the picture: .6, 1 and 2
    /// with an ultrawide.
    fn lens_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let buttons = self.lenses().into_iter().enumerate().map(|(index, (id, crop, zoom))| {
            let chosen = self.camera.as_deref() == Some(id.as_str()) && crop == self.zoom;
            div()
                .id(("lens", index))
                .h(px(ZOOM))
                .min_w(px(ZOOM))
                .px(px(6.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(chosen, |button| button.bg(color(look.palette.glass, ZOOM_TINT)))
                .text_size(px(if chosen { 13. } else { 12. }))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(solid(if chosen { look.accent } else { look.palette.foreground }))
                .child(zoom_label(zoom, chosen))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.pick(&id, crop, cx);
                }))
        });
        div()
            .occlude()
            .p(px(3.))
            .gap(px(4.))
            .flex()
            .rounded_full()
            .backdrop_blur(px(floating::BACKDROP_BLUR))
            .bg(color(look.palette.glass, ZOOM_TINT))
            .children(buttons)
    }

    /// The iPhone-style mode carousel: PHOTO · VIDEO · PORTRAIT · PRO.
    fn mode_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let current = self.mode();
        let modes = [
            (Mode::Photo, "Photo"),
            (Mode::Video, "Video"),
            (Mode::Portrait, "Portrait"),
            (Mode::Pro, "Pro"),
        ];
        let buttons = modes.into_iter().enumerate().map(|(index, (mode, label))| {
            let chosen = mode == current;
            div()
                .id(("mode", index))
                .h(px(36.))
                .px(px(14.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(chosen, |button| button.bg(color(look.palette.glass, 0.42)))
                .text_size(px(if chosen { 13. } else { 12. }))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(solid(if chosen { look.accent } else { look.palette.foreground }))
                .child(tr(label).to_string())
                .on_click(cx.listener(move |this, _, _, cx| this.select_mode(mode, cx)))
        });
        div()
            .occlude()
            .p(px(3.))
            .gap(px(2.))
            .flex()
            .rounded_full()
            .backdrop_blur(px(floating::BACKDROP_BLUR))
            .bg(color(look.palette.glass, ZOOM_TINT))
            .children(buttons)
    }

    /// The last photo, the shutter and the switch, over the bottom of the
    /// full-screen preview.
    fn controls(&self, now: Instant, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let foreground = look.palette.foreground;
        let ready = matches!(self.state, State::Live) && !self.capturing && !self.portrait_busy;
        let video_red = 0xffff453a;
        let newest = self.photos.first().and_then(|path| self.thumbnails.get(path)).cloned();
        let last = newest.map(|thumbnail| {
            let grow = self.arrival.map_or(1.0, |arrival| decelerate(arrival.progress(now)));
            let size = SIDE * (ARRIVAL_FROM + (1.0 - ARRIVAL_FROM) * grow);
            let radius = px(SIDE_RADIUS * size / SIDE);
            div()
                .id("last")
                .flex_none()
                .size(px(SIDE))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .active(|last| last.opacity(0.7))
                .child(
                    div()
                        .relative()
                        .size(px(size))
                        .child(img(thumbnail).size_full().rounded(radius).object_fit(ObjectFit::Cover))
                        .when(self.developing > 0, |frame| frame.child(self.developing_arc(radius))),
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_viewer(0, false, window, cx)))
        });
        let video_active = self.video_mode && (self.recording || self.record_pending);
        let disc = if self.countdown.is_some() || video_active {
            div()
                .size(px(STOP))
                .rounded(px(6.))
                .bg(solid(if self.video_mode { video_red } else { foreground }))
        } else {
            let busy = self.capturing || (self.video_mode && self.record_pending);
            let release = if busy { RELEASE_BUSY } else { RELEASE };
            let fill = if self.video_mode { video_red } else { foreground };
            div()
                .size(px(release))
                .rounded_full()
                .bg(color(fill, if ready { 1.0 } else { 0.4 }))
        };
        let shutter = div()
            .id("shutter")
            .group("shutter")
            .flex_none()
            .size(px(SHUTTER))
            .rounded_full()
            .border(px(RING))
            .border_color(solid(foreground))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .child(
                div()
                    .id("release")
                    .child(disc)
                    .when(ready && self.countdown.is_none() && !video_active, |disc| {
                        disc.group_active("shutter", |disc| disc.size(px(RELEASE_PRESSED)))
                    }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if this.video_mode {
                    this.record(cx);
                } else {
                    this.release(cx);
                }
            }));
        let turn = self.turn.map_or(0.0, |turn| decelerate(turn.progress(now)));
        let flip = self
            .round("flip", SIDE)
            .child(
                icon(Icon::Flip, px(ICON), solid(foreground))
                    .with_transformation(Transformation::rotate(radians(std::f32::consts::PI * turn))),
            )
            .on_click(cx.listener(|this, _, _, cx| this.switch(cx)));
        let side = |child: Option<Stateful<gpui::Div>>| div().flex_1().flex().justify_center().children(child);
        div()
            .w_full()
            .px(px(INSET))
            .flex()
            .items_center()
            .child(side(last))
            .child(shutter)
            .child(side(Some(flip)))
    }

    /// A turning arc over the last photo while photos are developed.
    fn developing_arc(&self, radius: gpui::Pixels) -> impl IntoElement {
        let turn = epoch().elapsed().as_secs_f32() / SPIN.as_secs_f32();
        div()
            .absolute()
            .inset_0()
            .rounded(radius)
            .bg(color(0x000000, 0.45))
            .flex()
            .items_center()
            .justify_center()
            .child(
                icon(Icon::Progress, px(ICON), solid(0xffffff))
                    .with_transformation(Transformation::rotate(radians(std::f32::consts::TAU * turn.fract()))),
            )
    }

    /// A chip a gutter under the preview: what was just done, or that
    /// photos are developing.
    fn notice(&self, top: f32, now: Instant) -> Option<impl IntoElement> {
        let text: SharedString = match &self.notice {
            Some((text, at)) if now - *at < NOTICE => text.clone(),
            _ if self.developing > 1 => fill("Developing {count} photos", &[("count", &self.developing.to_string())]).into(),
            _ if self.developing > 0 => tr("Developing").into(),
            _ => return None,
        };
        Some(
            div()
                .absolute()
                .top(px(top))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(chip(&self.look).bg(solid(self.look.palette.raised)).child(text)),
        )
    }

    fn camera_screen(&self, window: &Window, now: Instant, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        let width = f32::from(size.width);
        let height = f32::from(size.height);
        let bar_top = self.status_top + INSET;
        let live = matches!(self.state, State::Live);
        div()
            .size_full()
            .relative()
            .child(self.preview(width, height, now, cx))
            .child(self.top_bar(bar_top, cx))
            .children(self.notice(bar_top + BAR + 8.0, now))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .pb(px(GESTURE_INSET + 10.0))
                    .when(self.pro_mode && live, |stack| {
                        stack.child(div().w_full().px(px(INSET)).child(self.pro_panel(cx)))
                    })
                    .child(self.lens_buttons(cx))
                    .child(self.mode_bar(cx))
                    .child(self.controls(now, cx)),
            )
    }
}

/// A zoom as a lens button shows it: ".6" and "2", and chosen "0.6×" and
/// "2×".
fn zoom_label(zoom: f32, chosen: bool) -> String {
    let number = if zoom.fract() == 0.0 { format!("{zoom}") } else { format!("{zoom:.1}") };
    if chosen {
        format!("{number}×")
    } else {
        number.trim_start_matches('0').to_string()
    }
}

/// A fixed instant for motion that only turns, such as the developing arc.
fn epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

impl Render for Camera {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        if self.animating(now) {
            window.request_animation_frame();
        }
        let entered = self.entered.map_or(1.0, |entered| entered.progress(now));
        let screen = match self.screen {
            Screen::Camera => self.camera_screen(window, now, cx).into_any_element(),
            Screen::Viewer => self.viewer_screen(window, now, cx).into_any_element(),
            Screen::Grid => self.grid_screen(cx).into_any_element(),
        };
        div()
            .size_full()
            .relative()
            .key_context("Camera")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::back))
            .bg(solid(0x000000))
            .font(self.font.clone())
            .text_color(solid(self.look.palette.foreground))
            .line_height(relative(1.3))
            .child(div().size_full().opacity(entered).child(screen))
    }
}

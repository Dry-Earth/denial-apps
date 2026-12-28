//! The camera thread. braun (Phonewave's camera service) finds the cameras,
//! streams them and develops the photos; this thread opens the camera the
//! window picks, passes on what the window asks, turns braun's previews into
//! images and names the photos. The window talks to it through `Command`s
//! and hears back through `Event`s.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use braun::client::{self, Info, Session};
use braun::proto::{Reply, Request};
use gpui::RenderImage;
use image::{Frame, RgbaImage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Facing {
    Back,
    Front,
}

impl Facing {
    pub fn other(self) -> Self {
        match self {
            Facing::Back => Facing::Front,
            Facing::Front => Facing::Back,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Facing::Back => "back",
            Facing::Front => "front",
        }
    }

    pub fn of(camera: &Info) -> Self {
        if camera.facing == Facing::Front.name() {
            Facing::Front
        } else {
            Facing::Back
        }
    }

    /// The cameras facing this way that are cameras to show: not auxiliary
    /// ones.
    pub fn cameras(self, cameras: &[Info]) -> impl Iterator<Item = &Info> {
        cameras
            .iter()
            .filter(move |camera| Facing::of(camera) == self && camera.role != "auxiliary")
    }

    /// The camera to open facing this way: its main one, else the first.
    pub fn camera(self, cameras: &[Info]) -> Option<&Info> {
        self.cameras(cameras)
            .find(|camera| camera.role == "main")
            .or_else(|| self.cameras(cameras).next())
    }
}

pub enum Command {
    /// Open camera `id`.
    Open(String),
    /// The window is hidden (true) or shown again: the camera closes while
    /// no one can see it.
    Hide(bool),
    Shoot,
    /// Focus on this point of the preview, 0 to 1 across and down.
    Focus(f32, f32),
    /// Crop the middle `1 / zoom` of the frame, in the preview and the
    /// photos.
    Zoom(f32),
    /// Start recording a video with braun's hardware encoder.
    RecordStart,
    /// Finish the recording.
    RecordStop,
    /// Set the rear torch on or off.
    Torch(bool),
    /// Ask portraitd for a dual-camera depth map, then reopen the camera.
    Portrait,
    /// The portrait depth request has finished and the camera may reopen.
    PortraitDone(bool),
    /// Turn the portrait depth blur preview on or off.
    PortraitBlur(bool),
    /// Manual exposure as `(exposure_us, analogue_gain)`, or `None` for auto.
    Exposure(Option<(f32, f32)>),
    /// Open the main camera in this sensor mode (8192x6144 for 50MP photos,
    /// 7680x4320 for 8K), or `None` for the binned preview mode.
    Resolution(Option<(u32, u32)>),
    /// Apply this stock LUT to photos after braun develops them; `None` off.
    Filter(Option<crate::filters::Filter>),
}

pub enum Event {
    /// The cameras braun offers.
    Cameras(Vec<Info>),
    /// Camera `id` is open: its frame upright is `aspect` times as tall as
    /// it is wide, and it can focus if it has a `lens`.
    Opened { id: String, aspect: f32, lens: bool },
    Preview(Arc<RenderImage>),
    /// The burst is in; the photo is being developed.
    Captured,
    /// A photo is whole, and when its shutter was released.
    Saved(PathBuf, Instant),
    /// A photo failed; the camera goes on.
    PhotoFailed(String),
    /// Recording has started.
    Recording { width: u32, height: u32, fps: u32 },
    /// The video was written to this path.
    RecordSaved(PathBuf, u64, u64),
    /// Recording failed, or could not start.
    RecordFailed(String),
    /// Portrait depth map was written to this path.
    DepthSaved(PathBuf),
    /// Portrait depth request failed.
    DepthFailed(String),
    /// The camera failed, or braun did.
    Failed(String),
}

/// Commands to the camera thread, which wake it.
#[derive(Clone)]
pub struct Commands {
    sender: async_channel::Sender<Command>,
    wake: Arc<OwnedFd>,
}

impl Commands {
    pub fn try_send(&self, command: Command) -> Result<(), async_channel::TrySendError<Command>> {
        self.sender.try_send(command)?;
        let one = 1u64.to_ne_bytes();
        // SAFETY: writes 8 bytes to the eventfd.
        unsafe { libc::write(self.wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        Ok(())
    }
}

/// The camera thread's side of `Commands`.
pub struct Inbox {
    receiver: async_channel::Receiver<Command>,
    wake: Arc<OwnedFd>,
}

pub fn commands() -> (Commands, Inbox) {
    let (sender, receiver) = async_channel::bounded(8);
    // SAFETY: a new eventfd this process owns.
    let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK)) });
    (
        Commands {
            sender,
            wake: wake.clone(),
        },
        Inbox { receiver, wake },
    )
}

/// A photo braun is taking.
struct Shot {
    path: PathBuf,
    /// Where braun writes it, until it is whole.
    partial: PathBuf,
    /// When the shutter was released.
    at: Instant,
    /// Its burst is in: it no longer needs the camera.
    captured: bool,
}

struct Engine {
    events: async_channel::Sender<Event>,
    recycle: async_channel::Receiver<Vec<u8>>,
    session: Option<Session>,
    cameras: Vec<Info>,
    /// The camera the window picked; until it does, the main back one.
    wanted: Option<String>,
    zoom: f32,
    shown: bool,
    /// The camera asked for and not failed since.
    open: Option<String>,
    /// Something failed: nothing is tried again until the window asks for
    /// something, so that two apps never take the camera back and forth.
    stalled: bool,
    shots: HashMap<u32, Shot>,
    next_shot: u32,
    recording: Option<Recording>,
    portrait_busy: bool,
    portrait_blur: bool,
    resolution: Option<(u32, u32)>,
    filter: Option<crate::filters::Filter>,
    depth: Option<Arc<DepthMap>>,
    last_depth: Option<PathBuf>,
}

struct Recording {
    path: PathBuf,
    partial: PathBuf,
    active: bool,
}

struct DepthMap {
    width: usize,
    height: usize,
    data: Vec<u16>,
    lo: f32,
    hi: f32,
}

/// Runs the camera until the window goes away.
pub fn run(
    inbox: Inbox,
    events: async_channel::Sender<Event>,
    recycle: async_channel::Receiver<Vec<u8>>,
) {
    let mut engine = Engine {
        events,
        recycle,
        session: None,
        cameras: Vec::new(),
        wanted: None,
        zoom: 1.0,
        shown: true,
        open: None,
        stalled: false,
        shots: HashMap::new(),
        next_shot: 1,
        recording: None,
        portrait_busy: false,
        portrait_blur: false,
        resolution: Some((8192, 6144)),
        filter: None,
        depth: None,
        last_depth: None,
    };
    loop {
        engine.catch_up();
        let mut fds = vec![libc::pollfd {
            fd: inbox.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(session) = &engine.session {
            fds.push(libc::pollfd {
                fd: session.fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: `fds` holds valid pollfds for the call.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        let mut count = [0u8; 8];
        // SAFETY: reads the eventfd's count into 8 bytes.
        unsafe { libc::read(inbox.wake.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
        loop {
            match inbox.receiver.try_recv() {
                Ok(command) => engine.command(command),
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => return,
            }
        }
        engine.replies();
        if engine.events.is_closed() {
            return;
        }
    }
}

impl Engine {
    /// Connects to braun and opens the camera when they should be and are
    /// not, unless stalled.
    fn catch_up(&mut self) {
        if self.stalled || self.portrait_busy {
            return;
        }
        if self.session.is_none() {
            match Session::connect().and_then(|session| Ok((session, client::cameras()?))) {
                Ok((session, cameras)) => {
                    let _ = self.events.send_blocking(Event::Cameras(cameras.clone()));
                    self.cameras = cameras;
                    let _ = session.send(&Request::Zoom(self.zoom), &[]);
                    self.session = Some(session);
                }
                Err(error) => return self.failed(format!("camera service: {error}")),
            }
        }
        if self.shown && self.open.is_none() {
            self.open_wanted();
        }
    }

    fn open_wanted(&mut self) {
        let wanted = self.wanted.clone().or_else(|| Facing::Back.camera(&self.cameras).map(|camera| camera.id.clone()));
        let Some(id) = wanted else {
            return self.failed("no camera".into());
        };
        let main = self.cameras.iter().any(|camera| camera.id == id && camera.role == "main");
        let sent = match self.resolution.filter(|_| main) {
            Some((width, height)) => self.send(&Request::OpenSize(id.clone(), width, height), &[]),
            None => self.send(&Request::Open(id.clone()), &[]),
        };
        if sent {
            self.open = Some(id);
        }
    }

    /// Sends `request`; false if braun is gone.
    fn send(&mut self, request: &Request, fds: &[std::os::fd::BorrowedFd<'_>]) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        if session.send(request, fds).is_ok() {
            return true;
        }
        self.lost("the camera service stopped".into());
        false
    }

    fn command(&mut self, command: Command) {
        self.stalled = false;
        match command {
            Command::Open(id) => {
                if self.wanted.as_deref() != Some(id.as_str()) {
                    self.portrait_blur = false;
                    self.depth = None;
                }
                self.wanted = Some(id);
                if self.shown && self.session.is_some() {
                    self.open_wanted();
                }
            }
            Command::Hide(hidden) => {
                self.shown = !hidden;
                if hidden && self.open.take().is_some() {
                    self.send(&Request::Close, &[]);
                }
            }
            Command::Zoom(zoom) => {
                self.zoom = zoom;
                self.send(&Request::Zoom(zoom), &[]);
            }
            Command::Focus(x, y) => {
                self.send(&Request::Focus(x, y), &[]);
            }
            Command::Shoot => {
                if let Err(error) = self.shoot() {
                    let _ = self.events.send_blocking(Event::PhotoFailed(format!("saving the photo: {error}")));
                }
            }
            Command::RecordStart => {
                if let Err(error) = self.record_start() {
                    let _ = self.events.send_blocking(Event::RecordFailed(error));
                }
            }
            Command::RecordStop => {
                if self.recording.as_ref().is_some_and(|rec| rec.active) {
                    self.send(&Request::RecordStop, &[]);
                }
            }
            Command::Torch(on) => {
                self.send(&Request::Torch(if on { 96 } else { 0 }), &[]);
            }
            Command::Portrait => self.portrait(),
            Command::PortraitDone(ok) => {
                self.portrait_busy = false;
                self.stalled = false;
                if ok {
                    if let Some(path) = self.last_depth.take()
                        && let Ok(depth) = load_depth(&path)
                    {
                        self.depth = Some(Arc::new(depth));
                        self.portrait_blur = true;
                    }
                } else {
                    self.last_depth = None;
                }
            }
            Command::PortraitBlur(on) => {
                self.portrait_blur = on && self.depth.is_some();
            }
            Command::Exposure(setting) => {
                self.send(&Request::Exposure(setting), &[]);
            }
            Command::Resolution(resolution) => {
                if self.resolution != resolution {
                    self.resolution = resolution;
                    if self.shown && self.session.is_some() {
                        self.open_wanted();
                    }
                }
            }
            Command::Filter(filter) => {
                self.filter = filter;
            }
        }
    }

    fn record_start(&mut self) -> Result<(), String> {
        if self.recording.is_some() {
            return Err("already recording".into());
        }
        let path = capture_path("VID", "mp4").ok_or_else(|| "no home folder".to_string())?;
        let folder = path.parent().ok_or_else(|| "no video folder".to_string())?;
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
        let partial = path.with_extension("mp4.partial");
        let output = std::fs::File::create(&partial).map_err(|error| format!("saving the video: {error}"))?;
        let request = Request::Record {
            codec: braun::proto::VideoCodec::H264,
            width: 0,
            height: 0,
            fps: 0,
            bitrate_kbps: 0,
        };
        if !self.send(&request, &[output.as_fd()]) {
            let _ = std::fs::remove_file(&partial);
            return Err("the camera service stopped".into());
        }
        drop(output);
        self.recording = Some(Recording { path, partial, active: false });
        Ok(())
    }

    fn portrait(&mut self) {
        if self.portrait_busy {
            return;
        }
        // portraitd stops braun while it drives both sensors; close our
        // session first so braun is not left with a client waiting on a dead
        // socket, and reconnect once the depth map is back.
        if let Some(session) = self.session.take() {
            let _ = session.send(&Request::Close, &[]);
        }
        self.open = None;
        self.portrait_busy = true;
        let Some(path) = capture_path("DEPTH", "raw") else {
            self.portrait_busy = false;
            let _ = self.events.send_blocking(Event::DepthFailed("no home folder".into()));
            return;
        };
        self.last_depth = Some(path.clone());
        let events = self.events.clone();
        std::thread::Builder::new()
            .name("portrait".into())
            .spawn(move || {
                let event = match depth_sidecar(&path) {
                    Ok(()) => Event::DepthSaved(path),
                    Err(error) => Event::DepthFailed(error),
                };
                let _ = events.send_blocking(event);
            })
            .map(drop)
            .unwrap_or_else(|error| {
                self.portrait_busy = false;
                let _ = self.events.send_blocking(Event::DepthFailed(format!("portrait: {error}")));
            });
    }

    /// Opens the photo's files and asks braun for it. While
    /// `~/Pictures/Camera/raw` exists, each photo also keeps the raw frame
    /// the preview showed when the shutter was pressed, with how it was
    /// exposed and rendered, beside the name of the photo: `<name>.raw`
    /// (packed RAW10 as the sensor sends it) and `<name>.txt`.
    fn shoot(&mut self) -> std::io::Result<()> {
        let at = Instant::now();
        let path = capture_path("IMG", "jpg").ok_or_else(|| std::io::Error::other("no home folder"))?;
        let folder = path.parent().expect("a photo's folder").to_path_buf();
        std::fs::create_dir_all(&folder)?;
        let partial = path.with_extension("jpg.partial");
        let jpeg = std::fs::File::create(&partial)?;
        let mut files = vec![jpeg];
        let raw = folder.join("raw");
        if raw.is_dir() {
            let stem = path.file_stem().unwrap_or_default();
            files.push(std::fs::File::create(raw.join(stem).with_extension("raw"))?);
            files.push(std::fs::File::create(raw.join(stem).with_extension("txt"))?);
        }
        let shot = self.next_shot;
        self.next_shot += 1;
        let fds: Vec<_> = files.iter().map(|file| file.as_fd()).collect();
        if !self.send(&Request::Shoot(shot, None), &fds) {
            let _ = std::fs::remove_file(&partial);
            return Err(std::io::Error::other("the camera service stopped"));
        }
        self.shots.insert(
            shot,
            Shot {
                path,
                partial,
                at,
                captured: false,
            },
        );
        Ok(())
    }

    fn replies(&mut self) {
        loop {
            let depth = if self.portrait_blur {
                self.depth.clone()
            } else {
                None
            };
            let Some(session) = &mut self.session else {
                return;
            };
            let reply = match session.next(false) {
                Ok(Some(reply)) => reply,
                Ok(None) => return,
                Err(_) => return self.lost("the camera service stopped".into()),
            };
            match reply {
                Reply::Opened { width, height, lens, .. } => {
                    let _ = self.events.send_blocking(Event::Opened {
                        id: self.open.clone().unwrap_or_default(),
                        aspect: height as f32 / width.max(1) as f32,
                        lens,
                    });
                }
                Reply::Frame { slot, width, height, .. } => {
                    // The window takes one preview at a time; skip copying
                    // frames it has no time for yet.
                    if self.events.is_full() {
                        self.send(&Request::Release(slot), &[]);
                        continue;
                    }
                    let blur_depth = depth.clone();
                    let pixels = session.frame(slot, width, height).map(|src| {
                        let mut buf = self.recycle.try_recv().unwrap_or_default();
                        buf.clear();
                        buf.extend_from_slice(src);
                        if let Some(depth) = &blur_depth {
                            portrait_blur(&mut buf, width as usize, height as usize, depth);
                        }
                        buf
                    });
                    self.send(&Request::Release(slot), &[]);
                    let Some(image) = pixels.and_then(|pixels| RgbaImage::from_raw(width, height, pixels)) else {
                        continue;
                    };
                    let _ = self.events.try_send(Event::Preview(Arc::new(RenderImage::new([Frame::new(image)]))));
                }
                Reply::Captured(shot) => {
                    if let Some(shot) = self.shots.get_mut(&shot) {
                        shot.captured = true;
                    }
                    let _ = self.events.send_blocking(Event::Captured);
                }
                Reply::Saved(shot) => {
                    let Some(shot) = self.shots.remove(&shot) else {
                        continue;
                    };
                    if let Some(filter) = self.filter.clone() {
                        let events = self.events.clone();
                        let _ = std::thread::Builder::new()
                            .name("camera-filter".into())
                            .spawn(move || {
                                let result = crate::filters::apply_file(&shot.partial, &filter)
                                    .and_then(|()| std::fs::rename(&shot.partial, &shot.path).map_err(|error| error.to_string()));
                                let event = match result {
                                    Ok(()) => Event::Saved(shot.path, shot.at),
                                    Err(error) => {
                                        let _ = std::fs::remove_file(&shot.partial);
                                        Event::PhotoFailed(format!("applying filter: {error}"))
                                    }
                                };
                                let _ = events.send_blocking(event);
                            });
                    } else {
                        let event = match std::fs::rename(&shot.partial, &shot.path) {
                            Ok(()) => Event::Saved(shot.path, shot.at),
                            Err(error) => Event::PhotoFailed(format!("saving the photo: {error}")),
                        };
                        let _ = self.events.send_blocking(event);
                    }
                }
                Reply::Failed(0, error) => {
                    // The bursts not yet in went with the camera.
                    self.fail_shots(|shot| !shot.captured, &error);
                    self.open = None;
                    self.failed(error);
                }
                Reply::Failed(shot, error) => {
                    if let Some(shot) = self.shots.remove(&shot) {
                        let _ = std::fs::remove_file(&shot.partial);
                        let _ = self.events.send_blocking(Event::PhotoFailed(error));
                    }
                }
                Reply::Recording { width, height, fps, .. } => {
                    if let Some(rec) = &mut self.recording {
                        rec.active = true;
                    }
                    let _ = self.events.send_blocking(Event::Recording { width, height, fps });
                }
                Reply::Recorded { frames, bytes } => {
                    let Some(rec) = self.recording.take() else {
                        continue;
                    };
                    let event = match std::fs::rename(&rec.partial, &rec.path) {
                        Ok(()) => Event::RecordSaved(rec.path, frames, bytes),
                        Err(error) => Event::RecordFailed(format!("saving the video: {error}")),
                    };
                    let _ = self.events.send_blocking(event);
                }
                Reply::RecordFailed(error) => {
                    if let Some(rec) = self.recording.take() {
                        let _ = std::fs::remove_file(&rec.partial);
                    }
                    let _ = self.events.send_blocking(Event::RecordFailed(error));
                }
            }
        }
    }

    fn fail_recording(&mut self, error: &str) {
        if let Some(rec) = self.recording.take() {
            let _ = std::fs::remove_file(&rec.partial);
            let _ = self.events.send_blocking(Event::RecordFailed(error.into()));
        }
    }

    fn fail_shots(&mut self, which: impl Fn(&Shot) -> bool, error: &str) {
        let failed: Vec<u32> = self.shots.iter().filter(|(_, shot)| which(shot)).map(|(&id, _)| id).collect();
        for id in failed {
            if let Some(shot) = self.shots.remove(&id) {
                let _ = std::fs::remove_file(&shot.partial);
                let _ = self.events.send_blocking(Event::PhotoFailed(format!("saving the photo: {error}")));
            }
        }
    }

    /// braun went away: every photo with it.
    fn lost(&mut self, error: String) {
        self.session = None;
        self.open = None;
        self.fail_shots(|_| true, &error);
        self.fail_recording(&error);
        self.failed(error);
    }

    fn failed(&mut self, error: String) {
        let _ = self.events.send_blocking(Event::Failed(error));
        self.stalled = true;
    }
}

/// `~/Pictures/Camera/<PREFIX>_<date>_<time>.<ext>`, in local time.
fn capture_path(prefix: &str, ext: &str) -> Option<PathBuf> {
    let folder = crate::library::folder()?;
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    // SAFETY: localtime_r fills `tm` from `now`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    let name = format!(
        "{prefix}_{:04}{:02}{:02}_{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let mut path = folder.join(format!("{name}.{ext}"));
    let mut index = 1;
    while path.exists() || path.with_extension(format!("{ext}.partial")).exists() {
        path = folder.join(format!("{name}_{index}.{ext}"));
        index += 1;
    }
    Some(path)
}

/// Ask the root portrait sidecar for a 640x480 u16 disparity map and write it
/// to `path`.
fn depth_sidecar(path: &Path) -> Result<(), String> {
    let mut stream = UnixStream::connect("/run/portraitd.sock").map_err(|error| format!("portraitd: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|error| error.to_string())?;
    stream.write_all(b"DEPTH\n").map_err(|error| error.to_string())?;
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).map_err(|error| error.to_string())?;
        if byte[0] == b'\n' {
            break;
        }
        header.push(byte[0]);
        if header.len() > 256 {
            return Err("portraitd: long reply".into());
        }
    }
    let line = String::from_utf8_lossy(&header);
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.first() != Some(&"OK") || parts.len() < 4 {
        return Err(line.into_owned());
    }
    let width: u32 = parts[1].parse().map_err(|_| "portraitd: bad width".to_string())?;
    let height: u32 = parts[2].parse().map_err(|_| "portraitd: bad height".to_string())?;
    let bytes: usize = parts[3].parse().map_err(|_| "portraitd: bad size".to_string())?;
    if width != 640 || height != 480 || bytes != 640 * 480 * 2 {
        return Err(format!("portraitd: unexpected map {width}x{height} {bytes}B"));
    }
    let mut data = vec![0u8; bytes];
    stream.read_exact(&mut data).map_err(|error| error.to_string())?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    let partial = path.with_extension("raw.partial");
    std::fs::write(&partial, &data).map_err(|error| error.to_string())?;
    std::fs::rename(&partial, path).map_err(|error| error.to_string())?;
    Ok(())
}

fn load_depth(path: &Path) -> std::io::Result<DepthMap> {
    let bytes = std::fs::read(path)?;
    let width = 640usize;
    let height = 480usize;
    if bytes.len() < width * height * 2 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "short depth map"));
    }
    let mut data = Vec::with_capacity(width * height);
    let mut hist = [0u32; 64];
    for chunk in bytes.chunks_exact(2).take(width * height) {
        let value = u16::from_le_bytes([chunk[0], chunk[1]]);
        data.push(value);
        hist[((value & 0x3ff) / 16).min(63) as usize] += 1;
    }
    let total: u32 = hist.iter().sum();
    let target = total * 85 / 100;
    let mut acc = 0u32;
    let mut p85 = 0.0f32;
    for (d, &count) in hist.iter().enumerate() {
        acc += count;
        if acc >= target {
            p85 = d as f32 + 1.0;
            break;
        }
    }
    let hi = p85.max(2.0);
    let lo = (hi * 0.55).min(hi - 0.25);
    Ok(DepthMap {
        width,
        height,
        data,
        lo,
        hi,
    })
}

/// Blur the preview background using the sidecar disparity map: near pixels
/// (high disparity) stay sharp, far pixels are blended with a box blur.
fn portrait_blur(buf: &mut [u8], width: usize, height: usize, depth: &DepthMap) {
    if width < 2 || height < 2 || buf.len() < width * height * 4 {
        return;
    }
    let radius = (width.max(height) / 72).clamp(4, 32);
    let mut blurred = vec![0u8; width * height * 4];
    box_blur_bgra(buf, &mut blurred, width, height, radius);
    let dw = depth.width as f32;
    let dh = depth.height as f32;
    let landscape = width > height;
    for y in 0..height {
        for x in 0..width {
            let (dx, dy) = if landscape {
                (
                    x as f32 * dw / width as f32,
                    y as f32 * dh / height as f32,
                )
            } else {
                // braun rotates the landscape sensor frame 90 degrees clockwise.
                (
                    y as f32 * dw / height as f32,
                    (width as f32 - 1.0 - x as f32) * dh / width as f32,
                )
            };
            let ix = (dx as isize).clamp(0, depth.width as isize - 1) as usize;
            let iy = (dy as isize).clamp(0, depth.height as isize - 1) as usize;
            let value = depth.data[iy * depth.width + ix] & 0x3ff;
            let disp = value as f32 / 16.0;
            let mut a = ((disp - depth.lo) / (depth.hi - depth.lo).max(0.001)).clamp(0.0, 1.0);
            a = a * a * (3.0 - 2.0 * a);
            let at = (y * width + x) * 4;
            for channel in 0..3 {
                let sharp = buf[at + channel] as f32;
                let soft = blurred[at + channel] as f32;
                buf[at + channel] = (sharp * a + soft * (1.0 - a) + 0.5) as u8;
            }
            buf[at + 3] = 255;
        }
    }
}

fn box_blur_bgra(src: &[u8], dst: &mut [u8], width: usize, height: usize, radius: usize) {
    let mut tmp = vec![0u8; src.len()];
    // Horizontal pass.
    for y in 0..height {
        let row = y * width;
        let mut left = 0usize;
        let mut right = 0usize;
        let mut sum = [0u32; 4];
        for x in 0..width {
            let want_right = (x + radius + 1).min(width);
            while right < want_right {
                let at = (row + right) * 4;
                for c in 0..4 {
                    sum[c] += src[at + c] as u32;
                }
                right += 1;
            }
            let want_left = x.saturating_sub(radius);
            while left < want_left {
                let at = (row + left) * 4;
                for c in 0..4 {
                    sum[c] -= src[at + c] as u32;
                }
                left += 1;
            }
            let count = (right - left).max(1) as u32;
            let at = (row + x) * 4;
            for c in 0..4 {
                tmp[at + c] = (sum[c] / count) as u8;
            }
        }
    }
    // Vertical pass.
    for x in 0..width {
        let mut top = 0usize;
        let mut bottom = 0usize;
        let mut sum = [0u32; 4];
        for y in 0..height {
            let want_bottom = (y + radius + 1).min(height);
            while bottom < want_bottom {
                let at = (bottom * width + x) * 4;
                for c in 0..4 {
                    sum[c] += tmp[at + c] as u32;
                }
                bottom += 1;
            }
            let want_top = y.saturating_sub(radius);
            while top < want_top {
                let at = (top * width + x) * 4;
                for c in 0..4 {
                    sum[c] -= tmp[at + c] as u32;
                }
                top += 1;
            }
            let count = (bottom - top).max(1) as u32;
            let at = (y * width + x) * 4;
            for c in 0..4 {
                dst[at + c] = (sum[c] / count) as u8;
            }
        }
    }
}

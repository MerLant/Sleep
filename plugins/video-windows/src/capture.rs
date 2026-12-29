//! Screens and windows through Windows.Graphics.Capture, which hands over textures.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sleep_plugin::video::{Kind, Request, Share, Sink, Source};
use sleep_plugin_kit::panel::add_pictures;
use sleep_plugin_kit::sharing::{Encoding, Frames};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFOEXW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetShellWindow, GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PCWSTR, PWSTR, factory};

use crate::encoder::{Captured, Encoder, Frame};
use crate::gpu::{Gpu, text};
use crate::preview;

/// Textures the system draws into. We hold up to four: one in the encoder, one
/// waiting for it, the last one shown, and one whose time has not come.
const SURFACES: i32 = 6;
/// How often a source that sends nothing is checked for whether it still exists.
const CHECK: Duration = Duration::from_millis(500);
pub const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

// ---- what there is ----

struct Monitor {
    handle: HMONITOR,
    /// Like `\\.\DISPLAY1`.
    device: String,
    primary: bool,
    size: (u32, u32),
}

/// A text that ends with a zero, or at the end.
pub fn string(wide: &[u16]) -> String {
    let end = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn add(handle: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the vector below.
        unsafe { (*(list.0 as *mut Vec<HMONITOR>)).push(handle) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = vec![];
    // SAFETY: `add` is used during the call only.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut handles as isize)) };
    let mut list: Vec<_> = handles.into_iter().filter_map(monitor).collect();
    list.sort_by(|a, b| b.primary.cmp(&a.primary).then_with(|| a.device.cmp(&b.device)));
    list
}

fn monitor(handle: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: structures that know their size.
    unsafe {
        GetMonitorInfoW(handle, (&raw mut info).cast()).ok().ok()?;
        // The true size; that of the rectangle depends on the scale.
        EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).ok().ok()?;
    }
    Some(Monitor {
        handle,
        device: string(&info.szDevice),
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        size: (mode.dmPelsWidth, mode.dmPelsHeight),
    })
}

fn handles() -> Vec<HWND> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the vector below.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
        true.into()
    }
    let mut handles: Vec<HWND> = vec![];
    // SAFETY: `add` is used during the call only.
    let _ = unsafe { EnumWindows(Some(add), LPARAM(&raw mut handles as isize)) };
    handles
}

fn windows() -> Vec<(HWND, String)> {
    // SAFETY: a plain call.
    let shown = handles().into_iter().filter(|w| unsafe { !IsIconic(*w).as_bool() });
    let mut list: Vec<_> = shown.filter_map(|w| Some((w, title(w)?))).collect();
    list.sort_by(|a, b| a.1.cmp(&b.1));
    list
}

/// Processes that a user would call programs, as they have windows. These may be
/// minimised.
pub fn processes_with_windows() -> Vec<u32> {
    handles().into_iter().filter(|w| title(*w).is_some()).map(process).collect()
}

/// The one with the taskbar and the desktop.
pub fn shell_process() -> u32 {
    // SAFETY: a plain call.
    process(unsafe { GetShellWindow() })
}

/// Zero if the window is gone.
fn process(window: HWND) -> u32 {
    let mut process = 0;
    // SAFETY: a plain call.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    process
}

/// `None` for what a user would not call a window.
fn title(window: HWND) -> Option<String> {
    let mut title = [0; 512];
    // SAFETY: plain calls; the window may be gone, then they fail.
    unsafe {
        if !IsWindowVisible(window).as_bool() || window == GetShellWindow() {
            return None;
        }
        if GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        // Apps that sleep in the background, and windows on other desktops.
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
        if cloaked != 0 {
            return None;
        }
        GetWindowTextW(window, &mut title);
    }
    let title = string(&title);
    if title.trim().is_empty() {
        return None;
    }
    Some(match program(window) {
        Some(program) if !title.to_lowercase().contains(&program.to_lowercase()) => format!("{program}: {title}"),
        _ => title,
    })
}

/// Name of the program a window belongs to: `chrome` for `chrome.exe`.
fn program(window: HWND) -> Option<String> {
    let (mut path, mut length) = ([0; 1024], 1024);
    // SAFETY: `path` has room for `length` characters.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process(window)).ok()?;
        let named = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        let _ = CloseHandle(handle);
        named.ok()?;
    }
    let path = string(&path);
    Some(std::path::Path::new(&path).file_stem()?.to_string_lossy().into_owned())
}

pub fn sources() -> Result<Vec<Source>, String> {
    let screens = monitors().into_iter().enumerate().map(|(n, m)| {
        let title = format!("Экран {} ({}×{})", n + 1, m.size.0, m.size.1);
        let source = Source { id: format!("display:{}", m.device), title, kind: Kind::Screen, picture: None };
        (source, Target::Screen(m.handle))
    });
    let windows = windows().into_iter().map(|(w, title)| {
        let (id, kind) = (format!("window:{}", w.0 as usize), Kind::Window(program(w)));
        (Source { id, title, kind, picture: None }, Target::Window(w))
    });
    let (mut sources, targets): (Vec<_>, Vec<_>) = screens.chain(windows).unzip();
    let (tx, pictures) = channel();
    // Apart, as a driver that hangs must not hold up the list.
    let _ = std::thread::Builder::new().name("previews".into()).spawn(move || {
        if let Err(e) = preview::take(targets, &tx) {
            eprintln!("no previews: {}", text(e));
        }
    });
    add_pictures(&mut sources, &pictures);
    Ok(sources)
}

#[derive(Clone, Copy)]
pub enum Target {
    Screen(HMONITOR),
    Window(HWND),
}

// SAFETY: handles are numbers that mean the same on every thread.
unsafe impl Send for Target {}

impl Target {
    fn find(id: &str) -> Result<Self, String> {
        match id.split_once(':') {
            Some(("display", device)) => {
                let screen = monitors().into_iter().find(|m| m.device == device).ok_or("экран отключён")?;
                Ok(Self::Screen(screen.handle))
            }
            Some(("window", number)) => {
                let number: usize = number.parse().map_err(|_| "неизвестный источник")?;
                let window = Self::Window(HWND(number as *mut _));
                if window.exists() { Ok(window) } else { Err("окно закрыто".into()) }
            }
            _ => Err("неизвестный источник".into()),
        }
    }

    fn exists(self) -> bool {
        match self {
            Self::Screen(screen) => monitor(screen).is_some(),
            // SAFETY: made for handles that may be stale.
            Self::Window(window) => unsafe { IsWindow(Some(window)) }.as_bool(),
        }
    }

    pub fn item(self) -> windows::core::Result<GraphicsCaptureItem> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: fails for a handle that is stale.
        unsafe {
            match self {
                Self::Screen(screen) => interop.CreateForMonitor(screen),
                Self::Window(window) => interop.CreateForWindow(window),
            }
        }
    }
}

// ---- capturing ----

enum Signal {
    Frame,
    Stop,
}

struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    signals: Sender<Signal>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.signals.send(Signal::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub fn start(request: Request, bitrate: u32, sink: Sink) -> Result<Box<dyn Share>, String> {
    let gpu = Gpu::open().map_err(text)?;
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("нужна Windows 10 версии 1903 или новее".into());
    }
    let target = Target::find(&request.source)?;
    let encoder = gpu.clone();
    let (encoding, frames) = Encoding::start(&request, bitrate, sink.clone(), move |config, packets| {
        Encoder::new(encoder.clone(), config, packets)
    })?;
    let capture = capture(target, &gpu, &request, sink, frames).map_err(text)?;
    Ok(Box::new(encoding.fed_by(capture)))
}

/// The same device, as the capture wants to see it.
pub fn device(gpu: &Gpu) -> windows::core::Result<IDirect3DDevice> {
    let device: IDXGIDevice = gpu.device.cast()?;
    // SAFETY: a live device.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device)? }.cast()
}

fn capture(
    target: Target,
    gpu: &Gpu,
    request: &Request,
    sink: Sink,
    frames: Frames<Frame>,
) -> windows::core::Result<Capture> {
    // A little less than a frame: at exactly one, a refresh of the screen that
    // comes a moment early is skipped.
    let interval = Duration::from_secs(10) / (request.fps.clamp(1, 240) * 11);
    let item = target.item()?;
    let size = item.Size()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device(gpu)?, FORMAT, SURFACES, size)?;
    let (signals, inbox) = channel();
    let arrived = signals.clone();
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        let _ = arrived.send(Signal::Frame);
        Ok(())
    }))?;
    let session = pool.CreateCaptureSession(&item)?;
    // Since Windows 11: no yellow frame around what is shown.
    let _ = session.SetIsBorderRequired(false);
    // Since Windows 11 24H2; the thread takes care of it, too. Units of 100 ns.
    let _ = session.SetMinUpdateInterval(TimeSpan { Duration: (interval.as_nanos() / 100) as i64 });
    let feed = Feed { target, gpu: gpu.clone(), pool: pool.clone(), size, interval, sink, frames };
    let thread = std::thread::Builder::new().name("capture".into()).spawn(move || feed.run(&inbox))?;
    let capture = Capture { session, pool, signals, thread: Some(thread) };
    capture.session.StartCapture()?;
    Ok(capture)
}

/// Passes frames on, no more than were asked for.
struct Feed {
    target: Target,
    gpu: Gpu,
    pool: Direct3D11CaptureFramePool,
    /// Of the textures.
    size: SizeInt32,
    interval: Duration,
    sink: Sink,
    frames: Frames<Frame>,
}

impl Feed {
    fn run(mut self, signals: &Receiver<Signal>) {
        // The newest frame whose time has not come: it may be the last one for long.
        let mut waiting = None;
        let mut due = Instant::now();
        loop {
            let patience = if waiting.is_some() { due.saturating_duration_since(Instant::now()) } else { CHECK };
            match signals.recv_timeout(patience) {
                Ok(Signal::Frame) => match self.newest() {
                    Ok(newest) => waiting = newest.or(waiting),
                    Err(e) => return self.sink.ended(&text(e)),
                },
                Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) if waiting.is_none() && !self.target.exists() => {
                    return self.sink.ended("источник закрыт");
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if now >= due
                && let Some(frame) = waiting.take()
            {
                let size = frame.size;
                self.frames.send(frame, size);
                due = now + self.interval;
            }
        }
    }

    fn newest(&mut self) -> windows::core::Result<Option<Frame>> {
        let mut newest = None;
        // An error means that there is none left.
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            let content = frame.ContentSize()?;
            if content.Width <= 0 || content.Height <= 0 {
                continue;
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            // Until the textures have grown with a window, a part of it is missing.
            let size = (content.Width.min(self.size.Width) as u32, content.Height.min(self.size.Height) as u32);
            // SAFETY: a live object that has such an interface.
            let texture = unsafe { access.GetInterface()? };
            newest = Some(Frame { texture, size, _owner: Some(Arc::new(Captured(frame))) });
            if content != self.size {
                self.size = content;
                self.pool.Recreate(&device(&self.gpu)?, FORMAT, SURFACES, content)?;
            }
        }
        Ok(newest)
    }
}

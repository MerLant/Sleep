//! Shows decoded pictures: a window for the client to put into its own, and a
//! thread that draws in it. The pictures never leave the memory of the card.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use sleep_plugin_kit::clock::Clock;
use sleep_plugin_kit::watching::Pictures;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::IMFSample;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, Result, w};

use crate::gpu::{Colours, Converter, Gpu, some, text};

/// Asks the window to go, from any thread: only its own one can destroy it.
const GO: u32 = WM_APP;
/// More pictures than this waiting means that the clock is wrong, or the card busy.
const QUEUE: usize = 3;

pub struct Picture {
    pub gpu: Gpu,
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    pub size: (u32, u32),
    /// Of the stream, in nanoseconds.
    pub time: i64,
    /// Keeps the decoder from drawing into the texture.
    pub _sample: IMFSample,
}

// SAFETY: samples and textures are not bound to a thread, and nobody changes them.
unsafe impl Send for Picture {}

enum Message {
    Show(Picture),
    /// In pixels.
    Resize(u32, u32),
    Close,
}

pub struct View {
    window: HWND,
    messages: Sender<Message>,
}

// SAFETY: a handle is a number that means the same on every thread.
unsafe impl Send for View {}

impl View {
    /// Main thread only.
    pub fn open(pictures: Pictures) -> Result<Self> {
        let (messages, inbox) = channel();
        let window = create(messages.clone())?;
        let canvas = Canvas { window, size: (1, 1), chain: None, converter: None };
        // Not waited for when the view closes, which may happen on the main
        // thread: drawing can depend on that one.
        std::thread::Builder::new().name("video-draw".into()).spawn(move || draw(canvas, &inbox, &pictures))?;
        Ok(Self { window, messages })
    }

    pub fn handle(&self) -> *mut c_void {
        self.window.0
    }

    pub fn show(&self, picture: Picture) {
        let _ = self.messages.send(Message::Show(picture));
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = self.messages.send(Message::Close);
    }
}

// ---- the window ----

/// Hidden, and without a place; the client gives it one.
fn create(messages: Sender<Message>) -> Result<HWND> {
    static CLASS: OnceLock<()> = OnceLock::new();
    // SAFETY: valid arguments. The class is never removed, as plugins are never
    // unloaded. The window owns the sender until it is destroyed.
    unsafe {
        let module = GetModuleHandleW(None)?.into();
        CLASS.get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                lpszClassName: w!("SleepVideo"),
                ..Default::default()
            };
            RegisterClassW(&class);
        });
        // It has nothing but what is drawn on the card.
        let style = WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE;
        let window =
            CreateWindowExW(style, w!("SleepVideo"), w!(""), WS_POPUP, 0, 0, 1, 1, None, None, Some(module), None)?;
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(Box::new(messages)) as isize);
        Ok(window)
    }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the window's own data, on its thread: null, or the sender from
    // `create`, which is taken away before it is freed.
    unsafe {
        let messages = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Sender<Message>;
        match message {
            WM_SIZE if !messages.is_null() => {
                let (width, height) = (l.0 as u32 & 0xffff, l.0 as u32 >> 16);
                let _ = (*messages).send(Message::Resize(width, height));
            }
            // The client's window has the buttons, menus and keys.
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            GO => {
                let _ = DestroyWindow(window);
                return LRESULT(0);
            }
            WM_NCDESTROY if !messages.is_null() => {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                drop(Box::from_raw(messages));
            }
            _ => {}
        }
        DefWindowProcW(window, message, w, l)
    }
}

// ---- drawing ----

fn draw(mut canvas: Canvas, messages: &Receiver<Message>, pictures: &Pictures) {
    let start = Instant::now();
    let now = || start.elapsed().as_nanos() as i64;
    let mut clock = Clock::default();
    let mut waiting: VecDeque<(i64, Picture)> = VecDeque::new();
    // Kept for when the window changes its size.
    let mut shown: Option<Picture> = None;
    let mut size = (0, 0);
    loop {
        let patience =
            waiting.front().map_or(Duration::MAX, |(due, _)| Duration::from_nanos((due - now()).max(0) as u64));
        // Everything that is there already: only the last size counts.
        let mut next = messages.recv_timeout(patience);
        let mut resized = false;
        loop {
            match next {
                Ok(Message::Show(picture)) => {
                    let now = now();
                    waiting.push_back((clock.due(picture.time, now).unwrap_or(now), picture));
                }
                Ok(Message::Resize(width, height)) => {
                    canvas.size = (width.max(1), height.max(1));
                    resized = true;
                }
                Ok(Message::Close) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
            next = messages.try_recv().map_err(|_| RecvTimeoutError::Timeout);
        }
        let mut fresh = None;
        while waiting.len() > QUEUE || waiting.front().is_some_and(|(due, _)| *due <= now()) {
            fresh = waiting.pop_front().map(|(_, picture)| picture);
        }
        if fresh.is_none() && !resized {
            continue;
        }
        shown = fresh.or(shown);
        // What fails now may work with the next picture, and a new device.
        match canvas.show(shown.as_ref()) {
            Ok(()) => {
                if let Some(picture) = &shown
                    && size != picture.size
                {
                    size = picture.size;
                    pictures.drawn(size.0, size.1);
                }
            }
            Err(e) => {
                eprintln!("video view: {}", text(e));
                canvas.forget();
            }
        }
    }
}

struct Canvas {
    window: HWND,
    /// Of the window.
    size: (u32, u32),
    chain: Option<Chain>,
    converter: Option<Fitting>,
}

/// Converts pictures of the first size for a window of the second.
type Fitting = (Converter, (u32, u32), (u32, u32));

// SAFETY: as for `View`.
unsafe impl Send for Canvas {}

/// What the system shows in the window.
struct Chain {
    gpu: Gpu,
    swap: IDXGISwapChain1,
    size: (u32, u32),
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.forget();
        // SAFETY: fails harmlessly if the client's window has taken it along.
        let _ = unsafe { PostMessageW(Some(self.window), GO, WPARAM(0), LPARAM(0)) };
    }
}

impl Canvas {
    /// A window can have only one swap chain, and an old one is gone only after
    /// the card has been told.
    fn forget(&mut self) {
        self.converter = None;
        if let Some(chain) = self.chain.take() {
            let context = chain.gpu.context.clone();
            drop(chain);
            // SAFETY: a live object.
            unsafe {
                context.ClearState();
                context.Flush();
            }
        }
    }

    /// Black without a picture.
    fn show(&mut self, picture: Option<&Picture>) -> Result<()> {
        if let (Some(chain), Some(picture)) = (&self.chain, picture)
            && chain.gpu.device != picture.gpu.device
        {
            self.forget();
        }
        let size = self.size;
        let chain = match &mut self.chain {
            Some(chain) => chain,
            slot => {
                let gpu = picture.map_or_else(Gpu::open, |p| Ok(p.gpu.clone()))?;
                slot.insert(Chain { swap: swap_chain(&gpu, self.window, size)?, gpu, size })
            }
        };
        // SAFETY: live objects; no buffer is in use while they are resized.
        unsafe {
            if chain.size != size {
                chain.swap.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                chain.size = size;
            }
            let buffer: ID3D11Texture2D = chain.swap.GetBuffer(0)?;
            if let Some(picture) = picture {
                let converter = match &mut self.converter {
                    Some((converter, from, to)) if (*from, *to) == (picture.size, size) => converter,
                    slot => {
                        let direction = (Colours::Yuv, Colours::Rgb);
                        let converter = Converter::new(&chain.gpu, picture.size, size, direction)?;
                        &mut slot.insert((converter, picture.size, size)).0
                    }
                };
                let place = Some(place(picture.size, size));
                converter.convert(&picture.texture, picture.slice, picture.size, &buffer, 0, place)?;
            } else {
                let mut target: Option<ID3D11RenderTargetView> = None;
                chain.gpu.device.CreateRenderTargetView(&buffer, None, Some(&mut target))?;
                chain.gpu.context.ClearRenderTargetView(&some(target)?, &[0.0, 0.0, 0.0, 1.0]);
            }
            // At once: the clock has waited for the right moment.
            chain.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

fn swap_chain(gpu: &Gpu, window: HWND, size: (u32, u32)) -> Result<IDXGISwapChain1> {
    let description = DXGI_SWAP_CHAIN_DESC1 {
        Width: size.0,
        Height: size.1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        ..Default::default()
    };
    // SAFETY: live objects and a valid description.
    unsafe {
        let factory: IDXGIFactory2 = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let swap = factory.CreateSwapChainForHwnd(&gpu.device, window, &description, None, None)?;
        // Otherwise it listens to the keys of the client's window.
        factory.MakeWindowAssociation(window, DXGI_MWA_NO_WINDOW_CHANGES)?;
        Ok(swap)
    }
}

/// Where a picture goes in a window: as large as possible, in the middle.
fn place(picture: (u32, u32), window: (u32, u32)) -> RECT {
    let [pw, ph, ww, wh] = [picture.0, picture.1, window.0, window.1].map(|v| u64::from(v.max(1)));
    let (width, height) = if pw * wh > ph * ww { (ww, (ph * ww / pw).max(1)) } else { ((pw * wh / ph).max(1), wh) };
    let (left, top) = ((ww - width) / 2, (wh - height) / 2);
    RECT { left: left as i32, top: top as i32, right: (left + width) as i32, bottom: (top + height) as i32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_proportions() {
        let at = |picture, window| {
            let RECT { left, top, right, bottom } = place(picture, window);
            (left, top, right, bottom)
        };
        assert_eq!(at((1920, 1080), (960, 540)), (0, 0, 960, 540));
        assert_eq!(at((1920, 1080), (960, 740)), (0, 100, 960, 640));
        assert_eq!(at((1000, 1000), (1920, 1080)), (420, 0, 1500, 1080));
        assert_eq!(at((1920, 1080), (1, 1)), (0, 0, 1, 1));
    }
}

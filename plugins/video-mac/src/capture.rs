//! ScreenCaptureKit. Frames are IOSurfaces at the size that will be sent, in NV12
//! with the BT.601 matrix, and the encoder reads them as they are: neither the CPU
//! nor a second GPU pass touches the pixels.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFDictionary, CFRetained, CGRect};
use objc2_core_graphics::{
    CGDataProvider, CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayMode, CGImage, CGMainDisplayID,
    CGRectMakeWithDictionaryRepresentation, kCGColorSpaceSRGB,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSString};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCDisplay, SCFrameStatus, SCScreenshotManager, SCShareableContent,
    SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoContentScale,
    SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use sleep_plugin::ui::Image;
use sleep_plugin::video::{Kind, PREVIEW, Request, Share, Sink, Source};
use sleep_plugin_kit::panel::{add_pictures, option};
use sleep_plugin_kit::sharing::{Encoding, Frames, fit};

use crate::CURSOR;
use crate::codec::{Encoder, Frame};

/// The permission prompt may be on the screen meanwhile.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Surfaces the system draws into. We hold up to three: one in the
/// encoder, one waiting for it, and the last one shown.
const SURFACES: isize = 6;

/// Hands an object from a completion handler to the thread that waits for it.
struct Handover<T>(T);
// SAFETY: used for immutable ScreenCaptureKit objects only.
unsafe impl<T> Send for Handover<T> {}

fn describe(error: *mut NSError) -> String {
    // SAFETY: completion handlers get null or a live error.
    unsafe { error.as_ref() }.map_or_else(|| "неизвестная ошибка".into(), |e| e.localizedDescription().to_string())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Windows {
    OnScreen,
    All,
}

/// Screens, windows, and the programs that have such windows.
pub fn content(windows: Windows) -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = channel();
    let done = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: null or a live object, retained here.
        let content = unsafe { Retained::retain(content) }.map(Handover).ok_or_else(|| describe(error));
        let _ = tx.send(content);
    });
    // SAFETY: the block may run on any thread.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            windows == Windows::OnScreen,
            &done,
        );
    }
    let content = rx.recv_timeout(LIST_TIMEOUT).map_err(|_| "система не ответила".to_owned())?;
    content.map(|c| c.0)
}

/// Pixels per point.
fn scale(display: CGDirectDisplayID) -> f64 {
    let mode = CGDisplayCopyDisplayMode(display);
    let (points, pixels) = (CGDisplayMode::width(mode.as_deref()), CGDisplayMode::pixel_width(mode.as_deref()));
    if points == 0 || pixels == 0 { 1.0 } else { pixels as f64 / points as f64 }
}

pub fn sources() -> Result<Vec<Source>, String> {
    let content = content(Windows::OnScreen)?;
    // With what is needed to take a picture of them.
    let mut list = vec![];
    // SAFETY: getters on live objects.
    unsafe {
        for (n, display) in content.displays().iter().enumerate() {
            let (filter, size) = whole(&display);
            let source = Source {
                id: format!("display:{}", display.displayID()),
                title: format!("Экран {} ({:.0}×{:.0})", n + 1, size.0, size.1),
                kind: Kind::Screen,
                picture: None,
            };
            list.push((source, filter, size));
        }
        let mut windows = vec![];
        for window in content.windows().iter() {
            let title = window.title().map(|t| t.to_string()).unwrap_or_default();
            let app = window.owningApplication().map(|a| a.applicationName().to_string()).unwrap_or_default();
            // Menu bar items and overlays are "windows", too.
            if window.windowLayer() != 0 || title.trim().is_empty() || app.trim().is_empty() {
                continue;
            }
            let title = if app == title { app.clone() } else { format!("{app}: {title}") };
            let (id, kind) = (format!("window:{}", window.windowID()), Kind::Window(Some(app)));
            let (filter, size) = alone(&window);
            windows.push((Source { id, title, kind, picture: None }, filter, size));
        }
        windows.sort_by(|a, b| a.0.title.cmp(&b.0.title));
        list.append(&mut windows);
    }
    let (tx, pictures) = channel();
    for (i, (_, filter, size)) in list.iter().enumerate() {
        photograph(filter, *size, i, tx.clone());
    }
    drop(tx);
    let mut sources: Vec<_> = list.into_iter().map(|(source, ..)| source).collect();
    add_pictures(&mut sources, &pictures);
    Ok(sources)
}

/// Takes a small picture, and sends it with this number. All are taken at once.
fn photograph(filter: &SCContentFilter, (width, height): (f64, f64), number: usize, to: Sender<(usize, Image)>) {
    // Since macOS 14.
    if AnyClass::get(c"SCScreenshotManager").is_none() {
        return;
    }
    let (width, height) = fit(width.round() as u32, height.round() as u32, PREVIEW.0, PREVIEW.1);
    let done = RcBlock::new(move |image: *mut CGImage, _: *mut NSError| {
        // SAFETY: null, or an image that lives as long as the call.
        if let Some(image) = unsafe { image.as_ref() }.and_then(pixels) {
            let _ = to.send((number, image));
        }
    });
    // SAFETY: setters with valid values; the block may run on any thread.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(width as usize);
        c.setHeight(height as usize);
        c.setScalesToFit(true);
        c.setPixelFormat(kCVPixelFormatType_32BGRA);
        c.setColorSpaceName(kCGColorSpaceSRGB);
        c.setShowsCursor(false);
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(filter, &c, Some(&done));
    }
}

/// A copy. The system promises BGRA.
fn pixels(image: &CGImage) -> Option<Image> {
    let image = Some(image);
    let (width, height) = (CGImage::width(image), CGImage::height(image));
    let (row, stride) = (width * 4, CGImage::bytes_per_row(image));
    let data = CGDataProvider::data(CGImage::data_provider(image).as_deref())?.to_vec();
    if row == 0 || height == 0 || stride < row || CGImage::bits_per_pixel(image) != 32 {
        return None;
    }
    // The last row may come without its gap.
    let rows: Vec<u8> = data.chunks(stride).take(height).filter_map(|r| r.get(..row)).flatten().copied().collect();
    let picture = Image::Pixels { width: width as u32, height: height as u32, data: rows.into() };
    (data.len() >= stride * (height - 1) + row).then_some(picture)
}

/// The filter for a screen, and its size in pixels.
fn whole(display: &SCDisplay) -> (Retained<SCContentFilter>, (f64, f64)) {
    // SAFETY: calls on live objects.
    unsafe {
        let new = SCContentFilter::alloc();
        let filter = SCContentFilter::initWithDisplay_excludingWindows(new, display, &NSArray::new());
        let scale = scale(display.displayID());
        (filter, (display.width() as f64 * scale, display.height() as f64 * scale))
    }
}

/// The filter for a window, and its size in pixels.
fn alone(window: &SCWindow) -> (Retained<SCContentFilter>, (f64, f64)) {
    // SAFETY: calls on live objects.
    unsafe {
        let filter = SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), window);
        // A guess: the frames tell the scale of the screen it is on.
        let (size, scale) = (window.frame().size, scale(CGMainDisplayID()));
        (filter, (size.width * scale, size.height * scale))
    }
}

/// The filter for a source, and the size of its content in pixels.
fn find(id: &str) -> Result<(Retained<SCContentFilter>, (f64, f64)), String> {
    let (kind, number) = id.split_once(':').ok_or("неизвестный источник")?;
    let number: u32 = number.parse().map_err(|_| "неизвестный источник")?;
    // A window that is shown already may be on another desktop now.
    let content = content(Windows::All)?;
    // SAFETY: calls on live objects.
    unsafe {
        if kind == "display" {
            let display = content.displays().iter().find(|d| d.displayID() == number).ok_or("экран отключён")?;
            Ok(whole(&display))
        } else {
            let window = content.windows().iter().find(|w| w.windowID() == number).ok_or("окно закрыто")?;
            Ok(alone(&window))
        }
    }
}

fn configuration((width, height): (u32, u32), request: &Request) -> Retained<SCStreamConfiguration> {
    // SAFETY: setters with valid values; the last one exists since macOS 14.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(width as usize);
        c.setHeight(height as usize);
        c.setScalesToFit(true);
        // A little less than a frame: at exactly one, a refresh of the screen
        // that comes a moment early is skipped.
        c.setMinimumFrameInterval(CMTime::new(10, request.fps.clamp(1, 240) as i32 * 11));
        c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        c.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_601_4);
        // Viewers take the picture for sRGB, while most Macs have P3 screens.
        c.setColorSpaceName(kCGColorSpaceSRGB);
        c.setShowsCursor(option(&request.options, &CURSOR) != 0.0);
        c.setQueueDepth(SURFACES);
        if c.respondsToSelector(sel!(setCaptureResolution:)) {
            c.setCaptureResolution(SCCaptureResolutionType::Best);
        }
        c
    }
}

struct Output {
    request: Request,
    sink: Sink,
    frames: Frames<Frame>,
    /// The size the stream is set to.
    size: Mutex<(u32, u32)>,
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[ivars = Output]
    struct Receiver;

    unsafe impl NSObjectProtocol for Receiver {}

    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.ivars().receive(stream, sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            self.ivars().sink.ended(&error.localizedDescription().to_string());
        }
    }
);

impl Receiver {
    fn new(output: Output) -> Retained<Self> {
        let this = Self::alloc().set_ivars(output);
        // SAFETY: NSObject's plain initialiser.
        unsafe { msg_send![super(this), init] }
    }
}

struct Info {
    complete: bool,
    /// Size of the captured content in pixels.
    content: Option<(f64, f64)>,
}

fn info(sample: &CMSampleBuffer) -> Option<Info> {
    // SAFETY: ScreenCaptureKit documents the attachments as an array with one
    // dictionary, and the types of its values.
    unsafe {
        let array = sample.sample_attachments_array(false)?;
        let array: &NSArray<NSDictionary<NSString, AnyObject>> = &*CFRetained::as_ptr(&array).as_ptr().cast();
        let info = array.firstObject()?;
        let number = |key: &NSString| info.objectForKey(key)?.downcast::<NSNumber>().ok().map(|n| n.as_f64());
        let status = info.objectForKey(SCStreamFrameInfoStatus)?.downcast::<NSNumber>().ok()?;
        let content = || {
            let rect = info.objectForKey(SCStreamFrameInfoContentRect)?;
            let mut content = CGRect::default();
            let rect: *const CFDictionary = Retained::as_ptr(&rect).cast();
            if !CGRectMakeWithDictionaryRepresentation(rect.as_ref(), &mut content) {
                return None;
            }
            // The rectangle is in points of the output, scaled down to fit.
            let pixels = number(SCStreamFrameInfoScaleFactor)? / number(SCStreamFrameInfoContentScale)?;
            let size = (content.size.width * pixels, content.size.height * pixels);
            (size.0.is_finite() && size.1.is_finite() && size.0 >= 1.0 && size.1 >= 1.0).then_some(size)
        };
        Some(Info { complete: status.integerValue() == SCFrameStatus::Complete.0, content: content() })
    }
}

impl Output {
    fn fit(&self, (width, height): (f64, f64)) -> (u32, u32) {
        fit(width.round() as u32, height.round() as u32, self.request.max_width, self.request.max_height)
    }

    fn receive(&self, stream: &SCStream, sample: &CMSampleBuffer) {
        // Frames without news have no picture.
        let Some(info) = info(sample).filter(|i| i.complete) else { return };
        // SAFETY: a getter on a live sample.
        let Some(picture) = (unsafe { sample.image_buffer() }) else { return };
        if let Some(content) = info.content {
            self.follow(stream, content);
        }
        let size = (CVPixelBufferGetWidth(&picture) as u32, CVPixelBufferGetHeight(&picture) as u32);
        self.frames.send(Frame(picture), size);
    }

    /// Adapts the stream to a window that was resized or moved to a screen
    /// with another scale.
    fn follow(&self, stream: &SCStream, content: (f64, f64)) {
        let wanted = self.fit(content);
        let mut size = self.size.lock().unwrap_or_else(PoisonError::into_inner);
        // The content's size is calculated back from a scaled one.
        if wanted.0.abs_diff(size.0) <= 2 && wanted.1.abs_diff(size.1) <= 2 {
            return;
        }
        *size = wanted;
        // SAFETY: a live stream and a valid configuration.
        unsafe { stream.updateConfiguration_completionHandler(&configuration(wanted, &self.request), None) }
    }
}

/// A running stream with its delegate, which it does not keep alive.
pub struct Capture<R> {
    stream: Retained<SCStream>,
    _receiver: Retained<R>,
}

// SAFETY: SCStream may be used from any thread, and the receiver is only
// touched by the stream.
unsafe impl<R> Send for Capture<R> {}

impl<R> Capture<R> {
    pub fn start(stream: Retained<SCStream>, receiver: Retained<R>) -> Result<Self, String> {
        let capture = Self { stream, _receiver: receiver };
        let (tx, started) = channel();
        // SAFETY: the block may run on any thread.
        unsafe { capture.stream.startCaptureWithCompletionHandler(Some(&completion(tx))) };
        started.recv_timeout(START_TIMEOUT).map_err(|_| "система не ответила".to_owned())??;
        Ok(capture)
    }
}

fn completion(done: Sender<Result<(), String>>) -> RcBlock<dyn Fn(*mut NSError)> {
    RcBlock::new(move |error: *mut NSError| {
        let _ = done.send(if error.is_null() { Ok(()) } else { Err(describe(error)) });
    })
}

pub fn start(request: Request, bitrate: u32, sink: Sink) -> Result<Box<dyn Share>, String> {
    let (filter, content) = find(&request.source)?;
    let (encoding, frames) = Encoding::start(&request, bitrate, sink.clone(), Encoder::new)?;
    let output = Output { request, sink, frames, size: Mutex::default() };
    let size = output.fit(content);
    let configuration = configuration(size, &output.request);
    *output.size.lock().unwrap_or_else(PoisonError::into_inner) = size;
    let receiver = Receiver::new(output);
    let queue = DispatchQueue::new("sleep.capture", None);
    // SAFETY: live objects; the receiver may be called on any queue.
    let stream = unsafe {
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration,
            Some(ProtocolObject::from_ref(&*receiver)),
        );
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*receiver),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| e.localizedDescription().to_string())?;
        stream
    };
    Ok(Box::new(encoding.fed_by(Capture::start(stream, receiver)?)))
}

impl<R> Drop for Capture<R> {
    fn drop(&mut self) {
        let (tx, stopped) = channel();
        // SAFETY: as for the start. Fails if the stream has ended by itself.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&completion(tx))) };
        let _ = stopped.recv_timeout(START_TIMEOUT);
    }
}

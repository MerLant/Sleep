//! ScreenCaptureKit. Frames are IOSurfaces at the size that will be sent. An
//! encoder that takes pixel buffers gets them in NV12 with the BT.601 matrix,
//! and reads them as they are: neither the CPU nor a second GPU pass touches the
//! pixels. For a software encoder they are BGRA, and mapped into memory.

use std::any::Any;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFDictionary, CFRetained, CGRect};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID,
    CGRectMakeWithDictionaryRepresentation, kCGColorSpaceSRGB,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSString};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoContentScale, SCStreamFrameInfoScaleFactor,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use sleep_plugin::screen::{BGRA, Frame, PIXEL_BUFFER, Request, Sink, Source, fit};

/// The permission prompt may be on the screen meanwhile.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Surfaces the system draws into. The client holds up to three: one in the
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

fn content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = channel();
    let done = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: null or a live object, retained here.
        let content = unsafe { Retained::retain(content) }.map(Handover).ok_or_else(|| describe(error));
        let _ = tx.send(content);
    });
    // SAFETY: the block may run on any thread.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &done,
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
    let content = content()?;
    let mut list = vec![];
    // SAFETY: getters on live objects.
    unsafe {
        for (n, display) in content.displays().iter().enumerate() {
            let scale = scale(display.displayID());
            let (width, height) = (display.width() as f64 * scale, display.height() as f64 * scale);
            list.push(Source {
                id: format!("display:{}", display.displayID()),
                title: format!("Экран {} ({width:.0}×{height:.0})", n + 1),
            });
        }
        let mut windows = vec![];
        for window in content.windows().iter() {
            let title = window.title().map(|t| t.to_string()).unwrap_or_default();
            let app = window.owningApplication().map(|a| a.applicationName().to_string()).unwrap_or_default();
            // Menu bar items and overlays are "windows", too.
            if window.windowLayer() != 0 || title.trim().is_empty() || app.trim().is_empty() {
                continue;
            }
            let title = if app == title { app } else { format!("{app}: {title}") };
            windows.push(Source { id: format!("window:{}", window.windowID()), title });
        }
        windows.sort_by(|a, b| a.title.cmp(&b.title));
        list.append(&mut windows);
    }
    Ok(list)
}

/// The filter for a source, and the size of its content in pixels.
fn find(id: &str) -> Result<(Retained<SCContentFilter>, (f64, f64)), String> {
    let (kind, number) = id.split_once(':').ok_or("неизвестный источник")?;
    let number: u32 = number.parse().map_err(|_| "неизвестный источник")?;
    let content = content()?;
    // SAFETY: calls on live objects.
    unsafe {
        if kind == "display" {
            let display = content.displays().iter().find(|d| d.displayID() == number).ok_or("экран отключён")?;
            let filter =
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new());
            let scale = scale(number);
            Ok((filter, (display.width() as f64 * scale, display.height() as f64 * scale)))
        } else {
            let window = content.windows().iter().find(|w| w.windowID() == number).ok_or("окно закрыто")?;
            let filter = SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window);
            // A guess: the frames tell the scale of the screen it is on.
            let (size, scale) = (window.frame().size, scale(CGMainDisplayID()));
            Ok((filter, (size.width * scale, size.height * scale)))
        }
    }
}

fn configuration((width, height): (u32, u32), fps: u32, format: u32) -> Retained<SCStreamConfiguration> {
    // SAFETY: setters with valid values; the last one exists since macOS 14.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(width as usize);
        c.setHeight(height as usize);
        c.setScalesToFit(true);
        // A little less than a frame: at exactly one, a refresh of the screen
        // that comes a moment early is skipped.
        c.setMinimumFrameInterval(CMTime::new(10, fps.clamp(1, 240) as i32 * 11));
        if format == PIXEL_BUFFER {
            c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            c.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_601_4);
        } else {
            c.setPixelFormat(kCVPixelFormatType_32BGRA);
        }
        // Viewers take the picture for sRGB, while most Macs have P3 screens.
        c.setColorSpaceName(kCGColorSpaceSRGB);
        c.setShowsCursor(true);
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
    /// The kind of frames the client gets.
    format: u32,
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

fn native(picture: CFRetained<CVPixelBuffer>) -> Frame {
    unsafe extern "C" fn release(owner: *mut c_void) {
        if let Some(owner) = NonNull::new(owner) {
            // SAFETY: the reference given away below, released once.
            drop(unsafe { CFRetained::<CVPixelBuffer>::from_raw(owner.cast()) });
        }
    }
    let (width, height) = (CVPixelBufferGetWidth(&picture) as u32, CVPixelBufferGetHeight(&picture) as u32);
    let owner: *mut c_void = CFRetained::into_raw(picture).as_ptr().cast();
    Frame { kind: PIXEL_BUFFER, width, height, stride: 0, data: owner, owner, release: Some(release) }
}

/// The pixels of a BGRA picture, which stays locked until it is released.
fn mapped(picture: CFRetained<CVPixelBuffer>) -> Option<Frame> {
    unsafe extern "C" fn release(owner: *mut c_void) {
        if let Some(owner) = NonNull::new(owner) {
            // SAFETY: the reference given away below, released and unlocked once.
            unsafe {
                let picture = CFRetained::<CVPixelBuffer>::from_raw(owner.cast());
                CVPixelBufferUnlockBaseAddress(&picture, CVPixelBufferLockFlags::ReadOnly);
            }
        }
    }
    // SAFETY: a live buffer; unlocked on release.
    if unsafe { CVPixelBufferLockBaseAddress(&picture, CVPixelBufferLockFlags::ReadOnly) } != 0 {
        return None;
    }
    let (width, height) = (CVPixelBufferGetWidth(&picture) as u32, CVPixelBufferGetHeight(&picture) as u32);
    let (data, stride) = (CVPixelBufferGetBaseAddress(&picture), CVPixelBufferGetBytesPerRow(&picture) as u32);
    let owner = CFRetained::into_raw(picture).as_ptr().cast();
    Some(Frame { kind: BGRA, width, height, stride, data, owner, release: Some(release) })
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
        let frame = if self.format == PIXEL_BUFFER { Some(native(picture)) } else { mapped(picture) };
        if let Some(frame) = frame {
            self.sink.frame(frame);
        }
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
        unsafe {
            stream.updateConfiguration_completionHandler(&configuration(wanted, self.request.fps, self.format), None)
        }
    }
}

struct Capture {
    stream: Retained<SCStream>,
    /// The stream does not keep its delegate alive.
    _receiver: Retained<Receiver>,
}

// SAFETY: SCStream may be used from any thread, and the receiver is only
// touched by the stream.
unsafe impl Send for Capture {}

fn completion(done: Sender<Result<(), String>>) -> RcBlock<dyn Fn(*mut NSError)> {
    RcBlock::new(move |error: *mut NSError| {
        let _ = done.send(if error.is_null() { Ok(()) } else { Err(describe(error)) });
    })
}

pub fn start(request: Request, sink: Sink) -> Result<Box<dyn Any + Send>, String> {
    let format = request.choose(&[PIXEL_BUFFER, BGRA])?;
    let (filter, content) = find(&request.source)?;
    let output = Output { request, sink, format, size: Mutex::default() };
    let size = output.fit(content);
    let configuration = configuration(size, output.request.fps, format);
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
    let capture = Capture { stream, _receiver: receiver };
    let (tx, started) = channel();
    // SAFETY: the block may run on any thread.
    unsafe { capture.stream.startCaptureWithCompletionHandler(Some(&completion(tx))) };
    started.recv_timeout(START_TIMEOUT).map_err(|_| "система не ответила".to_owned())??;
    Ok(Box::new(capture))
}

impl Drop for Capture {
    fn drop(&mut self) {
        let (tx, stopped) = channel();
        // SAFETY: as for the start. Fails if the stream has ended by itself.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&completion(tx))) };
        let _ = stopped.recv_timeout(START_TIMEOUT);
    }
}

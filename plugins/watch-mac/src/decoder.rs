//! The decoder of VideoToolbox, and the way of its pictures into the view, or into memory.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeRoundingMethod,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid,
};
use objc2_core_video::{
    CVAttachmentMode, CVImageBuffer, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVImageBufferCGColorSpaceKey,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_sRGB,
    kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use sleep_video_common::annexb::{NAL_PPS, NAL_SPS, nal_type, nals};
use sleep_watch_common::watching::{self, Pictures};

use crate::toolbox::{check, converter, created};
use crate::view::{Layer, View};

const CLOCK: i32 = 90_000;

struct Session {
    inner: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: waits for running callbacks, then prevents new ones.
        unsafe {
            self.inner.wait_for_asynchronous_frames();
            self.inner.invalidate();
        }
    }
}

pub struct Viewer {
    /// Dropped first: it draws in the view.
    decoder: Decoder,
    view: Option<View>,
}

impl Viewer {
    /// Main thread only.
    pub fn new(native: bool, pictures: Pictures) -> Result<Self, String> {
        let view = native.then(View::new);
        Ok(Self { decoder: Decoder::new(view.as_ref().map(View::layer), pictures)?, view })
    }
}

impl watching::Viewer for Viewer {
    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String> {
        self.decoder.decode(data, time)
    }

    fn view(&self) -> *mut c_void {
        self.view.as_ref().map_or(ptr::null_mut(), View::platform_view)
    }
}

struct Decoder {
    session: Option<Session>,
    /// Shared with the C callback; freed in `drop` after invalidation.
    output: *mut Mutex<Output>,
}

// SAFETY: VideoToolbox sessions may be used from any thread, and `&mut self`
// serialises our calls.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Draws in the layer, or else sends pictures in memory.
    fn new(layer: Option<Layer>, pictures: Pictures) -> Result<Self, String> {
        let target = match layer {
            Some(layer) => Target::View(layer, (0, 0)),
            None => Target::Memory(converter()?),
        };
        Ok(Self { session: None, output: Box::into_raw(Box::new(Mutex::new(Output { pictures, target }))) })
    }

    fn open(&self, sps: &[u8], pps: &[u8]) -> Result<Session, String> {
        if sps.len() < 4 || pps.is_empty() {
            return Err("parameter sets".into());
        }
        // SAFETY: plain FFI with pointers valid for each call; `output`
        // outlives the session (see `Drop for Decoder`).
        unsafe {
            let mut sets = [NonNull::from(&sps[0]), NonNull::from(&pps[0])];
            let mut sizes = [sps.len(), pps.len()];
            let mut raw: *const CMFormatDescription = ptr::null();
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                2,
                NonNull::from(&mut sets[0]),
                NonNull::from(&mut sizes[0]),
                4,
                NonNull::from(&mut raw),
            );
            check("FormatDescriptionCreateFromH264ParameterSets", status)?;
            let format = created("FormatDescriptionCreate", raw.cast_mut())?;

            let pixel_format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
            let surface = CFDictionary::<CFString, CFType>::empty();
            // IOSurface backing: the screen shows the decoder's own memory.
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferIOSurfacePropertiesKey],
                &[pixel_format.as_ref(), surface.as_ref()],
            );
            let callback = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(decoded),
                decompressionOutputRefCon: self.output.cast(),
            };
            let mut raw = ptr::null_mut();
            let status = VTDecompressionSession::create(
                None,
                &format,
                None,
                Some(attributes.as_opaque()),
                &callback,
                NonNull::from(&mut raw),
            );
            check("VTDecompressionSessionCreate", status)?;
            let inner = created("VTDecompressionSessionCreate", raw)?;
            VTSessionSetProperty(
                inner.as_ref(),
                kVTDecompressionPropertyKey_RealTime,
                Some(CFBoolean::new(true).as_ref()),
            );
            Ok(Session { inner, format, sps: sps.into(), pps: pps.into() })
        }
    }

    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String> {
        let (mut sps, mut pps) = (None, None);
        let mut body = Vec::with_capacity(data.len() + 16);
        for nal in nals(data) {
            match nal_type(nal) {
                NAL_SPS => sps = Some(nal),
                NAL_PPS => pps = Some(nal),
                1..=6 => {
                    body.extend((nal.len() as u32).to_be_bytes());
                    body.extend_from_slice(nal);
                }
                _ => {}
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && self.session.as_ref().is_none_or(|s| s.sps != sps || s.pps != pps)
        {
            // Release the old hardware session before asking for a new one.
            self.session = None;
            self.session = Some(self.open(sps, pps)?);
        }
        if body.is_empty() {
            return Ok(());
        }
        let session = self.session.as_ref().ok_or("no keyframe yet")?;
        let result = submit(session, &body, time);
        if result.is_err() {
            self.session = None;
        }
        result
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.session = None;
        // SAFETY: the session is gone, so no callback can use the pointer.
        drop(unsafe { Box::from_raw(self.output) });
    }
}

fn submit(session: &Session, body: &[u8], time: u64) -> Result<(), String> {
    // SAFETY: the block buffer allocates its own memory and the frame is copied
    // into it, so nothing refers to `body` after the call.
    unsafe {
        let mut raw = ptr::null_mut();
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            body.len(),
            None,
            ptr::null(),
            0,
            body.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut raw),
        );
        check("CMBlockBufferCreate", status)?;
        let block = created("CMBlockBufferCreate", raw)?;
        let source = NonNull::from(body).cast();
        check("CMBlockBufferReplaceDataBytes", CMBlockBuffer::replace_data_bytes(source, &block, 0, body.len()))?;

        let timing = CMSampleTimingInfo {
            duration: kCMTimeInvalid,
            presentationTimeStamp: CMTime::new(time as i64, CLOCK),
            decodeTimeStamp: kCMTimeInvalid,
        };
        let size = body.len();
        let mut raw = ptr::null_mut();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(&session.format),
            1,
            1,
            &timing,
            1,
            &size,
            NonNull::from(&mut raw),
        );
        check("CMSampleBufferCreateReady", status)?;
        let sample = created("CMSampleBufferCreateReady", raw)?;
        let status = session.inner.decode_frame(
            &sample,
            VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression,
            ptr::null_mut(),
            ptr::null_mut(),
        );
        check("VTDecompressionSessionDecodeFrame", status)
    }
}

unsafe extern "C-unwind" fn decoded(
    context: *mut c_void,
    _frame: *mut c_void,
    _status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    time: CMTime,
    _duration: CMTime,
) {
    // Null after an error; the next frames tell whether it lasts.
    let Some(image) = NonNull::new(image) else { return };
    // SAFETY: the image is live during the callback and retained for later;
    // `context` outlives the session.
    let (output, picture) = unsafe { (&*context.cast::<Mutex<Output>>(), CFRetained::retain(image)) };
    // SAFETY: a pure function.
    let time = unsafe { time.convert_scale(1_000_000_000, CMTimeRoundingMethod::Default) };
    output.lock().unwrap_or_else(PoisonError::into_inner).show(&picture, time.value);
}

/// Where decoded pictures go.
struct Output {
    pictures: Pictures,
    target: Target,
}

enum Target {
    /// The size is that of the last picture.
    View(Layer, (u32, u32)),
    Memory(CFRetained<VTPixelTransferSession>),
}

// SAFETY: a transfer session may be used from any thread, one at a time.
unsafe impl Send for Output {}

impl Output {
    fn show(&mut self, picture: &CVPixelBuffer, time: i64) {
        describe(picture);
        // What fails now may work with the next picture.
        match &mut self.target {
            Target::View(layer, shown) => {
                if layer.show(picture, time).is_ok() {
                    let size = (CVPixelBufferGetWidth(picture) as u32, CVPixelBufferGetHeight(picture) as u32);
                    if std::mem::replace(shown, size) != size {
                        self.pictures.drawn(size.0, size.1);
                    }
                }
            }
            Target::Memory(converter) => {
                if let Some(picture) = to_bgra(converter, picture) {
                    send(&self.pictures, &picture);
                }
            }
        }
    }
}

/// Says what the interface promises about the colours: the stream itself may
/// not, and the system would guess. Those of a screen are sRGB. The decoder's
/// guess, a whole colour space, would count for more than the rest.
fn describe(picture: &CVPixelBuffer) {
    // SAFETY: constant symbols and a live buffer that is ours.
    unsafe {
        picture.remove_attachment(kCVImageBufferCGColorSpaceKey);
        for (key, value) in [
            (kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4),
            (kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2),
            (kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_sRGB),
        ] {
            picture.set_attachment(key, value.as_ref(), CVAttachmentMode::ShouldPropagate);
        }
    }
}

fn to_bgra(converter: &VTPixelTransferSession, picture: &CVPixelBuffer) -> Option<CFRetained<CVPixelBuffer>> {
    let (width, height) = (CVPixelBufferGetWidth(picture), CVPixelBufferGetHeight(picture));
    // SAFETY: plain FFI; a successful create returns a +1 reference.
    unsafe {
        let surface = CFDictionary::<CFString, CFType>::empty();
        let attributes =
            CFDictionary::<CFString, CFType>::from_slices(&[kCVPixelBufferIOSurfacePropertiesKey], &[surface.as_ref()]);
        let mut raw = ptr::null_mut();
        let attributes = Some(attributes.as_opaque());
        CVPixelBufferCreate(None, width, height, kCVPixelFormatType_32BGRA, attributes, NonNull::from(&mut raw));
        let pixels = CFRetained::from_raw(NonNull::new(raw)?);
        if converter.transfer_image(picture, &pixels) != 0 {
            return None;
        }
        Some(pixels)
    }
}

fn send(pictures: &Pictures, picture: &CVPixelBuffer) {
    let (width, height) = (CVPixelBufferGetWidth(picture) as u32, CVPixelBufferGetHeight(picture) as u32);
    // SAFETY: a live buffer, whose rows are valid while it is locked.
    unsafe {
        if CVPixelBufferLockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return;
        }
        let (data, stride) = (CVPixelBufferGetBaseAddress(picture), CVPixelBufferGetBytesPerRow(picture));
        if !data.is_null() {
            let pixels = std::slice::from_raw_parts(data.cast(), stride * height as usize);
            pictures.send(width, height, stride as u32, pixels);
        }
        CVPixelBufferUnlockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly);
    }
}

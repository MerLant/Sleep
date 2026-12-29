//! VideoToolbox: the encoder, and the decoder with its way into memory.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFGetTypeID, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeRoundingMethod,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVAttachmentMode, CVImageBuffer, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferCreateWithBytes,
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetTypeID, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferPool, CVPixelBufferUnlockBaseAddress, kCVImageBufferCGColorSpaceKey,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_sRGB,
    kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use sleep_plugin::codec::{self, EncoderConfig, Packets, Pictures};
use sleep_plugin::screen::{BGRA, Frame, PIXEL_BUFFER};

use crate::annexb::{NAL_IDR, NAL_PPS, NAL_SPS, START_CODE, nal_type, nals};
use crate::view::{Layer, View};

const CLOCK: i32 = 90_000;

fn check(call: &'static str, status: i32) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("{call} failed with status {status}")) }
}

/// Takes ownership of an object returned through a "Create" out-parameter.
///
/// # Safety
/// `raw` must be null or a pointer carrying a +1 reference count.
unsafe fn created<T: objc2_core_foundation::Type>(call: &'static str, raw: *mut T) -> Result<CFRetained<T>, String> {
    let raw = NonNull::new(raw).ok_or_else(|| format!("{call} returned nothing"))?;
    // SAFETY: guaranteed by the caller.
    Ok(unsafe { CFRetained::from_raw(raw) })
}

// ---- encoder ----

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    config: EncoderConfig,
    /// Scales to the output size and converts BGRA to NV12 on the GPU. Left to
    /// itself the encoder ignores the requested colour matrix for input that
    /// needs no scaling.
    converter: CFRetained<VTPixelTransferSession>,
    /// Shared with the C callback; freed in `drop` after invalidation.
    packets: *mut Packets,
}

// SAFETY: VideoToolbox sessions may be used from any thread, `&mut self`
// serialises our calls, and `Packets` may be used from any thread, too.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(config: EncoderConfig, packets: Packets) -> Result<Self, String> {
        let packets: *mut Packets = Box::into_raw(Box::new(packets));
        // SAFETY: plain FFI; every pointer is valid for the duration of the call.
        let result = unsafe {
            // Rate control made for live calls. It tops out near 400 Mpixel/s on
            // an M4 (48 fps at 4K), so 4K60 uses the regular one, which reaches
            // 62 fps at the same per-frame latency.
            let pixel_rate = u64::from(config.width) * u64::from(config.height) * u64::from(config.fps);
            let low_latency: &CFType = CFBoolean::new(pixel_rate <= 300_000_000).as_ref();
            let spec = CFDictionary::<CFString, CFType>::from_slices(
                &[kVTVideoEncoderSpecification_EnableLowLatencyRateControl],
                &[low_latency],
            );
            // Makes the session's buffer pool produce what the converter fills.
            let source = CFDictionary::<CFString, CFType>::from_slices(
                &[kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferIOSurfacePropertiesKey],
                &[
                    CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32).as_ref(),
                    CFDictionary::<CFString, CFType>::empty().as_ref(),
                ],
            );
            let mut raw = ptr::null_mut();
            let status = VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                kCMVideoCodecType_H264,
                Some(spec.as_opaque()),
                Some(source.as_opaque()),
                None,
                Some(encoded),
                packets.cast(),
                NonNull::from(&mut raw),
            );
            check("VTCompressionSessionCreate", status).and_then(|()| created("VTCompressionSessionCreate", raw))
        };
        let session = match result {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: no session exists, so nothing else holds the pointer.
                drop(unsafe { Box::from_raw(packets) });
                return Err(e);
            }
        };
        let converter = match converter() {
            Ok(c) => c,
            Err(e) => {
                // SAFETY: nothing was encoded, so no callback can be running.
                unsafe {
                    session.invalidate();
                    drop(Box::from_raw(packets));
                }
                return Err(e);
            }
        };
        let mut encoder = Self { session, config, converter, packets };
        // SAFETY: reading constant CFString symbols exported by the framework.
        unsafe {
            encoder.set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true).as_ref());
            // B-frames would add latency and are never used in WebRTC.
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false).as_ref());
            // With several, OpenH264 garbles whatever moves.
            encoder.set(kVTCompressionPropertyKey_ReferenceBufferCount, CFNumber::new_i32(1).as_ref());
            encoder
                .set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedHigh_AutoLevel.as_ref());
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, CFNumber::new_i32(config.fps as i32).as_ref());
            // Viewers ask for keyframes; periodic ones only cost bitrate.
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(i32::MAX).as_ref());
            encoder.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref());
        }
        codec::Encoder::set_bitrate(&mut encoder, config.bitrate);
        Ok(encoder)
    }

    /// Which properties an encoder accepts varies by machine; none is vital.
    fn set(&self, key: &CFString, value: &CFType) {
        // SAFETY: a compression session is a `VTSession`; key and value are live.
        unsafe { VTSessionSetProperty(self.session.as_ref(), key, Some(value)) };
    }

    fn convert(&self, source: &CVPixelBuffer) -> Result<CFRetained<CVPixelBuffer>, String> {
        // SAFETY: plain FFI; a successful create returns a +1 reference.
        unsafe {
            let pool = self.session.pixel_buffer_pool().ok_or("encoder has no buffers")?;
            let mut raw = ptr::null_mut();
            let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut raw));
            check("CVPixelBufferPoolCreatePixelBuffer", status)?;
            let converted: CFRetained<CVPixelBuffer> = created("CVPixelBufferPoolCreatePixelBuffer", raw)?;
            check("VTPixelTransferSessionTransferImage", self.converter.transfer_image(source, &converted))?;
            Ok(converted)
        }
    }
}

impl codec::Encoder for Encoder {
    /// A picture that already is what the encoder works on is neither copied
    /// nor converted.
    fn encode(&mut self, frame: Frame, time: u64, keyframe: bool) -> Result<(), String> {
        let source = match frame.kind {
            PIXEL_BUFFER => retain(&frame)?,
            BGRA => wrap(frame)?,
            _ => return Err("unexpected format".into()),
        };
        let picture = if is_ready(&source, &self.config) { source } else { self.convert(&source)? };
        let options = keyframe.then(|| {
            let yes: &CFType = CFBoolean::new(true).as_ref();
            // SAFETY: reading a constant symbol.
            CFDictionary::<CFString, CFType>::from_slices(&[unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }], &[yes])
        });
        // SAFETY: the session retains everything it needs beyond the call.
        let status = unsafe {
            self.session.encode_frame(
                &picture,
                CMTime::new(time as i64, CLOCK),
                kCMTimeInvalid,
                options.as_ref().map(|o| o.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        check("VTCompressionSessionEncodeFrame", status)
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        // SAFETY: reading a constant symbol.
        let key = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        self.set(key, CFNumber::new_i32(bitrate.min(i32::MAX as u32) as i32).as_ref());
    }
}

/// Whether an encoder can take it as it is, without a copy.
pub fn is_ready(picture: &CVPixelBuffer, config: &EncoderConfig) -> bool {
    // SAFETY: a getter on a live buffer, and constant symbols.
    let (matrix, wanted): (_, &CFType) = unsafe {
        let matrix = picture.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut());
        (matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref())
    };
    let size = (CVPixelBufferGetWidth(picture), CVPixelBufferGetHeight(picture));
    CVPixelBufferGetPixelFormatType(picture) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        && size == (config.width as usize, config.height as usize)
        && matrix.is_some_and(|m| *m == *wanted)
}

/// The interface lets whoever retains a pixel buffer read it, even after the
/// frame is released.
fn retain(frame: &Frame) -> Result<CFRetained<CVPixelBuffer>, String> {
    let object = NonNull::new(frame.data.cast_mut()).ok_or("no data")?.cast::<CFType>();
    // SAFETY: the interface promises a live Core Foundation object.
    unsafe {
        if CFGetTypeID(Some(object.as_ref())) != CVPixelBufferGetTypeID() {
            return Err("not a pixel buffer".into());
        }
        Ok(CFRetained::retain(object.cast()))
    }
}

/// A pixel buffer that owns the frame, and only reads its pixels.
pub fn wrap(frame: Frame) -> Result<CFRetained<CVPixelBuffer>, String> {
    let Frame { width, height, stride, data, .. } = frame;
    let base = NonNull::new(data.cast_mut()).ok_or("no data")?;
    let owner: *mut Frame = Box::into_raw(Box::new(frame));
    let mut raw = ptr::null_mut();
    // SAFETY: the interface promises stride × height bytes, and `owner` keeps
    // them alive until `release_pixels`.
    unsafe {
        let status = CVPixelBufferCreateWithBytes(
            None,
            width as usize,
            height as usize,
            kCVPixelFormatType_32BGRA,
            base,
            stride as usize,
            Some(release_pixels),
            owner.cast(),
            None,
            NonNull::from(&mut raw),
        );
        if status != 0 {
            // On failure the release callback is not called.
            drop(Box::from_raw(owner));
        }
        check("CVPixelBufferCreateWithBytes", status)?;
        created("CVPixelBufferCreateWithBytes", raw)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: completing and invalidating guarantees no callback runs
        // afterwards, so the callback state can be freed.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            self.converter.invalidate();
            drop(Box::from_raw(self.packets));
        }
    }
}

pub fn converter() -> Result<CFRetained<VTPixelTransferSession>, String> {
    // SAFETY: plain FFI; the session is live when its properties are set.
    unsafe {
        let mut raw = ptr::null_mut();
        check("VTPixelTransferSessionCreate", VTPixelTransferSession::create(None, NonNull::from(&mut raw)))?;
        let session = created("VTPixelTransferSessionCreate", raw)?;
        let status = VTSessionSetProperty(
            session.as_ref(),
            kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
            Some(kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref()),
        );
        check("DestinationYCbCrMatrix", status)?;
        VTSessionSetProperty(
            session.as_ref(),
            kVTPixelTransferPropertyKey_RealTime,
            Some(CFBoolean::new(true).as_ref()),
        );
        Ok(session)
    }
}

unsafe extern "C-unwind" fn release_pixels(owner: *mut c_void, _base: *const c_void) {
    // SAFETY: `owner` is the box leaked in `wrap`, released exactly once.
    drop(unsafe { Box::from_raw(owner.cast::<Frame>()) });
}

unsafe extern "C-unwind" fn encoded(
    context: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 {
        return;
    }
    // SAFETY: VideoToolbox passes null for a dropped frame, else a live sample.
    let Some(sample) = (unsafe { sample.as_ref() }) else { return };
    if let Ok((time, keyframe, data)) = packet(sample) {
        // SAFETY: `context` is the `Packets` box, freed only after the session
        // is invalidated.
        unsafe { &*context.cast::<Packets>() }.send(time, keyframe, &data);
    }
}

/// Length-prefixed sample → Annex B with in-band parameter sets.
fn packet(sample: &CMSampleBuffer) -> Result<(u64, bool, Vec<u8>), String> {
    // SAFETY: getters on a live sample buffer; copies stay within the length
    // reported by the block buffer.
    unsafe {
        let block = sample.data_buffer().ok_or("no data")?;
        let length = block.data_length();
        let mut body = vec![0u8; length];
        if let Some(dst) = NonNull::new(body.as_mut_ptr())
            && length > 0
        {
            check("CMBlockBufferCopyDataBytes", block.copy_data_bytes(0, length, dst.cast()))?;
        }

        // Four-byte lengths and start codes have the same size: swap in place.
        let mut at = 0;
        let mut keyframe = false;
        while at + 4 <= length {
            let size = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
            body[at..at + 4].copy_from_slice(&START_CODE);
            keyframe |= nal_type(&body[at + 4..]) == NAL_IDR;
            at += 4 + size;
        }
        if at != length {
            return Err("NAL lengths".into());
        }

        let mut data = vec![];
        if keyframe {
            let format = sample.format_description().ok_or("no format")?;
            for index in 0..2 {
                let (mut set, mut size) = (ptr::null(), 0);
                let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &format,
                    index,
                    &mut set,
                    &mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                check("GetH264ParameterSetAtIndex", status)?;
                data.extend(START_CODE);
                data.extend_from_slice(std::slice::from_raw_parts(set, size));
            }
        }
        data.extend_from_slice(&body);
        let time = sample.presentation_time_stamp().value.max(0) as u64;
        Ok((time, keyframe, data))
    }
}

// ---- decoder ----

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

pub struct Decoder {
    session: Option<Session>,
    /// Shared with the C callback; freed in `drop` after invalidation.
    output: *mut Mutex<Output>,
}

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Draws in the view, or else sends pictures in memory.
    pub fn new(view: Option<&dyn codec::View>, pictures: Pictures) -> Result<Self, String> {
        let target = match view {
            Some(view) => Target::View(View::of(view)?, (0, 0)),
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
}

impl codec::Decoder for Decoder {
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
                if let Some(frame) = to_bgra(converter, picture) {
                    self.pictures.send(frame);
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

fn to_bgra(converter: &VTPixelTransferSession, picture: &CVPixelBuffer) -> Option<Frame> {
    let (width, height) = (CVPixelBufferGetWidth(picture), CVPixelBufferGetHeight(picture));
    // SAFETY: plain FFI; a successful create returns a +1 reference.
    let pixels = unsafe {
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
        pixels
    };
    mapped(pixels)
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

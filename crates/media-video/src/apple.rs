//! VideoToolbox backend. All `unsafe` of this crate is in this file.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Mutex;

use objc2_core_foundation::{CFBoolean, CFDictionary, CFGetTypeID, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferCreateWithBytes, CVPixelBufferGetHeight,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetTypeID, CVPixelBufferGetWidth, CVPixelBufferPool,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use tracing::{debug, warn};

use crate::annexb::{NAL_IDR, NAL_PPS, NAL_SPS, START_CODE, nal_type, nals};
use crate::{BgraFrame, EncoderConfig, Frame, Packet, Pixels, VideoError};

const CLOCK: i32 = 90_000;

fn check(call: &'static str, status: i32) -> Result<(), VideoError> {
    if status == 0 { Ok(()) } else { Err(VideoError::Os { call, status }) }
}

/// Takes ownership of an object returned through a "Create" out-parameter.
///
/// # Safety
/// `raw` must be null or a pointer carrying a +1 reference count.
unsafe fn created<T: objc2_core_foundation::Type>(
    call: &'static str,
    raw: *mut T,
) -> Result<CFRetained<T>, VideoError> {
    let raw = NonNull::new(raw).ok_or(VideoError::Os { call, status: 0 })?;
    // SAFETY: guaranteed by the caller.
    Ok(unsafe { CFRetained::from_raw(raw) })
}

// ---- encoder ----

type OnPacket = Mutex<Box<dyn FnMut(Packet) + Send>>;

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    config: EncoderConfig,
    /// Scales to the output size and converts BGRA to NV12 on the GPU. Left to
    /// itself the encoder ignores the requested colour matrix for input that
    /// needs no scaling.
    converter: CFRetained<VTPixelTransferSession>,
    /// Shared with the C callback; freed in `drop` after invalidation.
    on_packet: *mut OnPacket,
}

// SAFETY: VideoToolbox sessions may be used from any thread, `&mut self`
// serialises our calls, and the callback state is behind a mutex.
unsafe impl Send for Encoder {}

impl Encoder {
    /// `on_packet` runs on a VideoToolbox thread.
    pub fn new(config: EncoderConfig, on_packet: impl FnMut(Packet) + Send + 'static) -> Result<Self, VideoError> {
        let on_packet: *mut OnPacket = Box::into_raw(Box::new(Mutex::new(Box::new(on_packet))));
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
                on_packet.cast(),
                NonNull::from(&mut raw),
            );
            check("VTCompressionSessionCreate", status).and_then(|()| created("VTCompressionSessionCreate", raw))
        };
        let session = match result {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: no session exists, so nothing else holds the pointer.
                drop(unsafe { Box::from_raw(on_packet) });
                return Err(e);
            }
        };
        let converter = match converter() {
            Ok(c) => c,
            Err(e) => {
                // SAFETY: nothing was encoded, so no callback can be running.
                unsafe {
                    session.invalidate();
                    drop(Box::from_raw(on_packet));
                }
                return Err(e);
            }
        };
        let mut encoder = Self { session, config, converter, on_packet };
        // SAFETY: reading constant CFString symbols exported by the framework.
        unsafe {
            encoder.set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true).as_ref());
            // B-frames would add latency and are never used in WebRTC.
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false).as_ref());
            encoder
                .set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedHigh_AutoLevel.as_ref());
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, CFNumber::new_i32(config.fps as i32).as_ref());
            // Viewers ask for keyframes; periodic ones only cost bitrate.
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(i32::MAX).as_ref());
            encoder.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref());
        }
        encoder.set_bitrate(config.bitrate);
        Ok(encoder)
    }

    /// Which properties an encoder accepts varies by machine; none is vital.
    fn set(&self, key: &CFString, value: &CFType) {
        // SAFETY: a compression session is a `VTSession`; key and value are live.
        let status = unsafe { VTSessionSetProperty(self.session.as_ref(), key, Some(value)) };
        if status != 0 {
            debug!("encoder property {key} refused: {status}");
        }
    }

    pub fn set_bitrate(&mut self, bitrate: u32) {
        // SAFETY: reading a constant symbol.
        let key = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        self.set(key, CFNumber::new_i32(bitrate.min(i32::MAX as u32) as i32).as_ref());
    }

    /// Queues a frame; the packet arrives through the callback. A picture that
    /// already is what the encoder works on is neither copied nor converted.
    pub fn encode(&mut self, frame: impl Into<Frame>, time: u64, keyframe: bool) -> Result<(), VideoError> {
        let picture = match frame.into() {
            Frame::Native(picture) if picture.is_ready_for(&self.config) => picture.0,
            Frame::Native(picture) => self.convert(&picture.0)?,
            Frame::Bgra(frame) => {
                let buffer = wrap(frame)?;
                self.convert(&buffer)?
            }
        };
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

    fn convert(&self, source: &CVPixelBuffer) -> Result<CFRetained<CVPixelBuffer>, VideoError> {
        // SAFETY: plain FFI; a successful create returns a +1 reference.
        unsafe {
            let pool = self.session.pixel_buffer_pool().ok_or(VideoError::BadFrame("encoder has no buffers"))?;
            let mut raw = ptr::null_mut();
            let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut raw));
            check("CVPixelBufferPoolCreatePixelBuffer", status)?;
            let converted: CFRetained<CVPixelBuffer> = created("CVPixelBufferPoolCreatePixelBuffer", raw)?;
            check("VTPixelTransferSessionTransferImage", self.converter.transfer_image(source, &converted))?;
            Ok(converted)
        }
    }
}

/// A pixel buffer that shares ownership of the pixels, and only reads them.
fn wrap(frame: BgraFrame) -> Result<CFRetained<CVPixelBuffer>, VideoError> {
    frame.check()?;
    let BgraFrame { width, height, stride, data } = frame;
    let base = (*data).as_ref().as_ptr() as *mut c_void;
    let base = NonNull::new(base).ok_or(VideoError::BadFrame("empty"))?;
    let owner: *mut Pixels = Box::into_raw(Box::new(data));
    let mut raw = ptr::null_mut();
    // SAFETY: `check` proved the memory covers stride × height, and `owner`
    // keeps it alive until `release_pixels`.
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
            drop(Box::from_raw(self.on_packet));
        }
    }
}

fn converter() -> Result<CFRetained<VTPixelTransferSession>, VideoError> {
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
    drop(unsafe { Box::from_raw(owner.cast::<Pixels>()) });
}

unsafe extern "C-unwind" fn encoded(
    context: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 {
        warn!("encoder: status {status}");
        return;
    }
    // SAFETY: VideoToolbox passes null for a dropped frame, else a live sample.
    let Some(sample) = (unsafe { sample.as_ref() }) else { return };
    match packet(sample) {
        Ok(p) => {
            // SAFETY: `context` is the `OnPacket` box, freed only after the
            // session is invalidated.
            let on_packet = unsafe { &*context.cast::<OnPacket>() };
            if let Ok(mut f) = on_packet.lock() {
                f(p);
            }
        }
        Err(e) => warn!("encoder output: {e}"),
    }
}

/// Length-prefixed sample → Annex B with in-band parameter sets.
fn packet(sample: &CMSampleBuffer) -> Result<Packet, VideoError> {
    // SAFETY: getters on a live sample buffer; copies stay within the length
    // reported by the block buffer.
    unsafe {
        let block = sample.data_buffer().ok_or(VideoError::BadFrame("no data"))?;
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
            return Err(VideoError::BadFrame("NAL lengths"));
        }

        let mut data = vec![];
        if keyframe {
            let format = sample.format_description().ok_or(VideoError::BadFrame("no format"))?;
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
        Ok(Packet { time, keyframe, data: data.into() })
    }
}

// ---- decoder ----

/// A picture in GPU-shareable memory: a decoded one, in NV12, or a captured one.
#[derive(Clone)]
pub struct Picture(CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffers are reference counted atomically, and nobody writes
// to a picture once it is made.
unsafe impl Send for Picture {}
unsafe impl Sync for Picture {}

impl Picture {
    pub fn width(&self) -> u32 {
        CVPixelBufferGetWidth(&self.0) as u32
    }
    pub fn height(&self) -> u32 {
        CVPixelBufferGetHeight(&self.0) as u32
    }
    /// Shares a `CVPixelBufferRef`; `None` if it is something else.
    ///
    /// # Safety
    /// `buffer` must be a live Core Foundation object, and nobody may write to
    /// the pixels while the picture exists.
    pub unsafe fn retain(buffer: *const c_void) -> Option<Self> {
        let object = NonNull::new(buffer.cast_mut())?.cast::<CFType>();
        // SAFETY: guaranteed by the caller.
        unsafe {
            (CFGetTypeID(Some(object.as_ref())) == CVPixelBufferGetTypeID())
                .then(|| Self(CFRetained::retain(object.cast())))
        }
    }

    /// Whether an encoder can take it as it is.
    pub(crate) fn is_ready_for(&self, config: &EncoderConfig) -> bool {
        // SAFETY: a getter on a live buffer, and constant symbols.
        let (matrix, wanted): (_, &CFType) = unsafe {
            let matrix = self.0.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut());
            (matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref())
        };
        CVPixelBufferGetPixelFormatType(&self.0) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            && (self.width(), self.height()) == (config.width, config.height)
            && matrix.is_some_and(|m| *m == *wanted)
    }

    /// NV12 with the BT.601 matrix, like a captured picture.
    #[cfg(test)]
    pub fn from_bgra(frame: &BgraFrame, width: u32, height: u32) -> Result<Self, VideoError> {
        let encoder = Encoder::new(EncoderConfig { width, height, fps: 30, bitrate: 1_000_000 }, |_| {})?;
        let buffer = wrap(frame.clone())?;
        Ok(Self(encoder.convert(&buffer)?))
    }

    /// For GPUI's `surface` element.
    pub fn pixel_buffer(&self) -> CFRetained<CVPixelBuffer> {
        self.0.clone()
    }

    /// The colour GPUI's shader would produce.
    #[cfg(test)]
    pub fn rgb_at(&self, x: u32, y: u32) -> [u8; 3] {
        use objc2_core_video::*;
        let (x, y) = (x as usize, y as usize);
        // SAFETY: the buffer is locked while its two planes are read in bounds.
        let (l, cb, cr) = unsafe {
            CVPixelBufferLockBaseAddress(&self.0, CVPixelBufferLockFlags::ReadOnly);
            let at = |plane: usize, row: usize, column: usize| {
                let base = CVPixelBufferGetBaseAddressOfPlane(&self.0, plane).cast::<u8>();
                f32::from(*base.add(row * CVPixelBufferGetBytesPerRowOfPlane(&self.0, plane) + column))
            };
            let v = (at(0, y, x), at(1, y / 2, x / 2 * 2), at(1, y / 2, x / 2 * 2 + 1));
            CVPixelBufferUnlockBaseAddress(&self.0, CVPixelBufferLockFlags::ReadOnly);
            v
        };
        let (cb, cr) = (cb - 128.0, cr - 128.0);
        [l + 1.402 * cr, l - 0.3441 * cb - 0.7141 * cr, l + 1.772 * cb].map(|v| v.clamp(0.0, 255.0) as u8)
    }
}

type OnPicture = Mutex<Box<dyn FnMut(Picture) + Send>>;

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
    on_picture: *mut OnPicture,
}

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// `on_picture` runs on a VideoToolbox thread.
    pub fn new(on_picture: impl FnMut(Picture) + Send + 'static) -> Self {
        Self { session: None, on_picture: Box::into_raw(Box::new(Mutex::new(Box::new(on_picture)))) }
    }

    /// Decodes one access unit. After an error, resume with a keyframe.
    pub fn decode(&mut self, data: &[u8], time: u64) -> Result<(), VideoError> {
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
        let session = self.session.as_ref().ok_or(VideoError::BadFrame("no keyframe yet"))?;
        let result = submit(session, &body, time);
        if result.is_err() {
            self.session = None;
        }
        result
    }

    fn open(&self, sps: &[u8], pps: &[u8]) -> Result<Session, VideoError> {
        if sps.len() < 4 || pps.is_empty() {
            return Err(VideoError::BadFrame("parameter sets"));
        }
        // SAFETY: plain FFI with pointers valid for each call; `on_picture`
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

            let pixel_format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
            let surface = CFDictionary::<CFString, CFType>::empty();
            // IOSurface backing + Metal compatibility = GPUI samples the
            // decoder's own memory.
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                    kCVPixelBufferMetalCompatibilityKey,
                ],
                &[pixel_format.as_ref(), surface.as_ref(), CFBoolean::new(true).as_ref()],
            );
            let callback = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(decoded),
                decompressionOutputRefCon: self.on_picture.cast(),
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

impl Drop for Decoder {
    fn drop(&mut self) {
        self.session = None;
        // SAFETY: the session is gone, so no callback can use the pointer.
        drop(unsafe { Box::from_raw(self.on_picture) });
    }
}

fn submit(session: &Session, body: &[u8], time: u64) -> Result<(), VideoError> {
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
    status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _time: CMTime,
    _duration: CMTime,
) {
    let Some(image) = NonNull::new(image) else {
        debug!("decoder: status {status}");
        return;
    };
    // SAFETY: the image is live during the callback and retained for later;
    // `context` outlives the session.
    unsafe {
        let picture = Picture(CFRetained::retain(image));
        if let Ok(mut f) = (*context.cast::<OnPicture>()).lock() {
            f(picture);
        }
    }
}

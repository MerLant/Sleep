//! The encoder of VideoToolbox.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferPool,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use sleep_video_common::annexb::{NAL_IDR, START_CODE, nal_type};
use sleep_video_common::encoding::{self, EncoderConfig, OnPacket};

use crate::toolbox::{check, converter, created};

const CLOCK: i32 = 90_000;

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    config: EncoderConfig,
    /// Scales to the output size and converts to NV12 on the GPU. Left to
    /// itself the encoder ignores the requested colour matrix for input that
    /// needs no scaling.
    converter: CFRetained<VTPixelTransferSession>,
    /// Shared with the C callback; freed in `drop` after invalidation.
    packets: *mut OnPacket,
}

impl Encoder {
    pub fn new(config: EncoderConfig, packets: OnPacket) -> Result<Self, String> {
        let packets: *mut OnPacket = Box::into_raw(Box::new(packets));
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
            // Viewers ask for keyframes; periodic ones only cost bitrate.
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(i32::MAX).as_ref());
            encoder.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref());
        }
        encoding::Encoder::set_rate(&mut encoder, config.bitrate, config.fps);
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

/// A captured picture. Clones share it.
#[derive(Clone)]
pub struct Frame(pub CFRetained<CVPixelBuffer>);

// SAFETY: a pixel buffer may be used from any thread, and nobody changes this one.
unsafe impl Send for Frame {}

impl encoding::Encoder for Encoder {
    type Frame = Frame;

    /// A picture that already is what the encoder works on is neither copied
    /// nor converted.
    fn encode(&mut self, Frame(source): &Frame, time: u64, keyframe: bool) -> Result<(), String> {
        let picture = if is_ready(source, &self.config) { source.clone() } else { self.convert(source)? };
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

    fn set_rate(&mut self, bitrate: u32, fps: u32) {
        // SAFETY: reading constant symbols.
        let keys = unsafe { [kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_AverageBitRate] };
        for (key, value) in keys.into_iter().zip([fps, bitrate]) {
            self.set(key, CFNumber::new_i32(value.min(i32::MAX as u32) as i32).as_ref());
        }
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
        // SAFETY: `context` is the `OnPacket` box, freed only after the session
        // is invalidated.
        (unsafe { &*context.cast::<OnPacket>() })(time, keyframe, &data);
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

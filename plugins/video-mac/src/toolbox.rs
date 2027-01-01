//! What the encoder and the decoder of a Mac have in common. The plugin that watches has it
//! from here as well.

use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFBoolean, CFRetained};
use objc2_core_video::kCVImageBufferYCbCrMatrix_ITU_R_601_4;
use objc2_video_toolbox::*;

pub fn check(call: &'static str, status: i32) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("{call} failed with status {status}")) }
}

/// Takes ownership of an object returned through a "Create" out-parameter.
///
/// # Safety
/// `raw` must be null or a pointer carrying a +1 reference count.
pub unsafe fn created<T: objc2_core_foundation::Type>(
    call: &'static str,
    raw: *mut T,
) -> Result<CFRetained<T>, String> {
    let raw = NonNull::new(raw).ok_or_else(|| format!("{call} returned nothing"))?;
    // SAFETY: guaranteed by the caller.
    Ok(unsafe { CFRetained::from_raw(raw) })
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

//! Shows decoded pictures: an `NSView` with an `AVSampleBufferDisplayLayer`,
//! which takes them from GPU memory, scales them and converts the colours.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use dispatch2::DispatchQueue;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_core_foundation::{CFBoolean, CFMutableDictionary, CFRetained};
use objc2_core_graphics::CGColor;
use objc2_core_media::{
    CMClock, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeRoundingMethod,
    CMVideoFormatDescriptionCreateForImageBuffer, kCMSampleAttachmentKey_DisplayImmediately, kCMTimeInvalid,
};
use objc2_core_video::CVPixelBuffer;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use sleep_watch_common::clock::Clock;

const SECOND: i64 = 1_000_000_000;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

struct Objects {
    view: Retained<AnyObject>,
    layer: Retained<AnyObject>,
}

// SAFETY: the view is only touched on the main thread: created there, and
// released there by `Drop for View`. The layer takes pictures from any thread.
unsafe impl Send for Objects {}

/// `None` only while it is dropped.
pub struct View(Option<Objects>);

impl View {
    /// Main thread only.
    pub fn new() -> Self {
        // SAFETY: plain AppKit calls with the documented types.
        unsafe {
            let layer: Retained<AnyObject> = msg_send![class!(AVSampleBufferDisplayLayer), new];
            // Where the picture does not reach; clear by itself.
            let black = CGColor::new_generic_gray(0.0, 1.0);
            let _: () = msg_send![&*layer, setBackgroundColor: &*black];
            let view: Allocated<AnyObject> = msg_send![class!(NSView), alloc];
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
            let view: Retained<AnyObject> = msg_send![view, initWithFrame: frame];
            let _: () = msg_send![&*view, setLayer: &*layer];
            let _: () = msg_send![&*view, setWantsLayer: true];
            Self(Some(Objects { view, layer }))
        }
    }

    /// For a decoder, which the view has to outlive.
    pub fn layer(&self) -> Layer {
        let objects = self.0.as_ref().expect("not dropped yet");
        Layer { layer: objects.layer.clone(), clock: Clock::default() }
    }

    pub fn platform_view(&self) -> *mut c_void {
        self.0.as_ref().map_or(ptr::null_mut(), |o| Retained::as_ptr(&o.view).cast_mut().cast())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let objects = self.0.take();
        DispatchQueue::main().exec_async(move || drop(objects));
    }
}

/// Where one decoder draws.
pub struct Layer {
    layer: Retained<AnyObject>,
    clock: Clock,
}

// SAFETY: as for `Objects`; the view outlives the decoder.
unsafe impl Send for Layer {}

impl Layer {
    /// `time` is that of the stream, in nanoseconds.
    pub fn show(&mut self, picture: &CVPixelBuffer, time: i64) -> Result<(), String> {
        // SAFETY: valid arguments; "Create" functions return a +1 reference.
        autoreleasepool(|_| unsafe {
            let now = CMClock::host_time_clock().time().convert_scale(SECOND as i32, CMTimeRoundingMethod::Default);
            let due = self.clock.due(time, now.value);

            let mut format = ptr::null();
            let status = CMVideoFormatDescriptionCreateForImageBuffer(None, picture, NonNull::from(&mut format));
            let format = NonNull::new(format.cast_mut()).ok_or_else(|| format!("format: {status}"))?;
            let format = CFRetained::from_raw(format);
            let mut timing = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: CMTime::new(due.unwrap_or(now.value), SECOND as i32),
                decodeTimeStamp: kCMTimeInvalid,
            };
            let mut sample = ptr::null_mut();
            let status = CMSampleBuffer::create_ready_with_image_buffer(
                None,
                picture,
                &format,
                NonNull::from(&mut timing),
                NonNull::from(&mut sample),
            );
            let sample = NonNull::new(sample).ok_or_else(|| format!("sample: {status}"))?;
            let sample = CFRetained::from_raw(sample);
            if due.is_none() {
                let attachments = sample.sample_attachments_array(true).ok_or("no attachments")?;
                let first = attachments.value_at_index(0).cast::<CFMutableDictionary>();
                CFMutableDictionary::set_value(
                    first.as_ref(),
                    ptr::from_ref(kCMSampleAttachmentKey_DisplayImmediately).cast(),
                    ptr::from_ref(CFBoolean::new(true)).cast(),
                );
            }
            const FAILED: isize = 2;
            let status: isize = msg_send![&*self.layer, status];
            if status == FAILED {
                let _: () = msg_send![&*self.layer, flush];
            }
            let sample: *const CMSampleBuffer = &*sample;
            let _: () = msg_send![&*self.layer, enqueueSampleBuffer: sample];
            Ok(())
        })
    }
}

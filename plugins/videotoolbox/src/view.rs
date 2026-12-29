//! Shows decoded pictures: an `NSView` with an `AVSampleBufferDisplayLayer`,
//! which takes them from GPU memory, scales them and converts the colours.

use std::any::Any;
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
use sleep_plugin::codec;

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
unsafe impl Sync for Objects {}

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

    /// For a decoder. The view has to stay open for longer than it is used.
    pub fn of(view: &dyn codec::View) -> Result<Layer, String> {
        let view = (view as &dyn Any).downcast_ref::<Self>().and_then(|v| v.0.as_ref());
        Ok(Layer { layer: view.ok_or("чужое представление")?.layer.clone(), clock: Clock::default() })
    }
}

impl codec::View for View {
    fn platform_view(&self) -> *mut c_void {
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

/// Decides when a picture is shown. If it were shown as it arrives, one that
/// comes close to a refresh of the screen would now make it and now miss it.
#[derive(Default)]
struct Clock {
    last: Option<Shown>,
}

struct Shown {
    time: i64,
    due: i64,
    /// Between the clock of the stream and ours, for a picture that was not
    /// held up on its way.
    offset: i64,
}

impl Clock {
    /// Hides what decoding and the network add to the time a picture takes.
    const DELAY: i64 = 25_000_000;

    /// All in nanoseconds. `None` for a picture that is late already.
    fn due(&mut self, time: i64, now: i64) -> Option<i64> {
        let arrived = now - time;
        let offset = match &self.last {
            // The quickest one counts, but not forever: the way may have become
            // longer, and the clocks differ a little.
            Some(last) if time > last.time => arrived.min(last.offset + (time - last.time) / 100),
            // The first one, or a stream that has started anew.
            _ => arrived,
        };
        let mut due = time + offset + Self::DELAY;
        if let Some(last) = &self.last {
            // In the order of the stream, whatever the offset does.
            due = due.max(last.due + 1);
        }
        self.last = Some(Shown { time, due, offset });
        (due > now).then_some(due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = SECOND / 60;

    #[test]
    fn jitter_is_hidden() {
        let mut clock = Clock::default();
        let jitter = [0, 9, 3, 14, 1, 20, 6, 0, 17, 2].map(|ms| ms * 1_000_000);
        let due: Vec<_> = (0..600)
            .map(|n| clock.due(n * FRAME, 5 * SECOND + n * FRAME + jitter[n as usize % 10]).expect("in time"))
            .collect();
        for pair in due.windows(2) {
            assert!((pair[1] - pair[0] - FRAME).abs() < 2_000_000, "{}", pair[1] - pair[0]);
        }
    }

    #[test]
    fn late_pictures_are_shown_at_once_and_a_longer_way_is_learnt() {
        let mut clock = Clock::default();
        assert_eq!(clock.due(0, SECOND), Some(SECOND + Clock::DELAY));
        assert_eq!(clock.due(FRAME, SECOND + FRAME + 60_000_000), None);
        // From now on everything takes 60 ms longer.
        let on_time = |n: i64| clock.due(n * FRAME, SECOND + n * FRAME + 60_000_000).is_some();
        let late = (2..1200).map(on_time).filter(|on_time| !on_time).count();
        assert!((60..300).contains(&late), "{late}");
    }

    #[test]
    fn a_stream_may_pause_or_start_anew() {
        let mut clock = Clock::default();
        clock.due(1000 * SECOND, 5 * SECOND);
        // Still for a minute.
        assert_eq!(clock.due(1060 * SECOND, 65 * SECOND), Some(65 * SECOND + Clock::DELAY));
        assert_eq!(clock.due(0, 66 * SECOND), Some(66 * SECOND + Clock::DELAY));
        assert_eq!(clock.due(FRAME, 66 * SECOND + FRAME), Some(66 * SECOND + FRAME + Clock::DELAY));
    }
}

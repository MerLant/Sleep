//! The sound of programs through ScreenCaptureKit, in a stream of its own: what
//! is shown and what is heard need not belong together.

use std::ptr::{NonNull, null_mut};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, class, define_class, msg_send};
use objc2_core_audio_types::AudioBuffer;
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSURL};
use objc2_screen_capture_kit::{
    SCContentFilter, SCRunningApplication, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType,
};
use sleep_audio_common::SAMPLE_RATE;
use sleep_video_audio::Sink;
use sleep_video_common::programs::{App, Listen};

use crate::capture::{Capture, Windows, content};

/// Whether it is what a user calls a program: it has an icon in the Dock. The
/// system lists dozens of helpers, too.
fn is_program(pid: i32) -> bool {
    /// `NSApplicationActivationPolicyRegular`.
    const REGULAR: isize = 0;
    // SAFETY: documented to be callable from any thread; the result may be nil.
    unsafe {
        let app: Option<Retained<AnyObject>> =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        app.is_some_and(|app| {
            let policy: isize = msg_send![&app, activationPolicy];
            policy == REGULAR
        })
    }
}

/// The file name of the program a process runs.
fn executable(pid: i32) -> Option<String> {
    // SAFETY: as above; both results may be nil.
    unsafe {
        let app: Option<Retained<AnyObject>> =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        let url: Option<Retained<NSURL>> = msg_send![&app?, executableURL];
        url?.lastPathComponent().map(|n| n.to_string())
    }
}

/// Whether it is this client, or another one that runs beside it: that one plays
/// the voices of a channel, too.
fn is_us(pid: i32) -> bool {
    let ours = || std::env::current_exe().ok()?.file_name().map(|n| n.to_string_lossy().into_owned());
    pid as u32 == std::process::id() || executable(pid).is_some_and(|name| Some(name) == ours())
}

pub fn apps() -> Result<Vec<App>, String> {
    // Music plays in minimised windows as well.
    let content = content(Windows::All)?;
    // SAFETY: getters on live objects.
    let apps = unsafe { content.applications() };
    let mut list: Vec<App> = apps
        .iter()
        .map(|a| unsafe { (a.processID(), a.applicationName().to_string()) })
        .filter(|(pid, name)| !name.trim().is_empty() && !is_us(*pid) && is_program(*pid))
        // One that runs twice is one to the user, who could not tell them apart.
        .map(|(_, name)| App { id: name.clone(), name })
        .collect();
    list.sort_by_cached_key(|a| (a.name.to_lowercase(), a.name.clone()));
    list.dedup();
    Ok(list)
}

fn filter(listen: &Listen) -> Result<Retained<SCContentFilter>, String> {
    let content = content(Windows::All)?;
    // SAFETY: calls on live objects.
    unsafe {
        // Any will do: programs are heard wherever their windows are.
        let display = content.displays().firstObject().ok_or("no display")?;
        let new = SCContentFilter::alloc();
        let Listen::App(wanted) = listen else {
            // The configuration leaves out this process, but not our others.
            let ours: Vec<_> = content.applications().iter().filter(|a| is_us(a.processID())).collect();
            return Ok(SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                new,
                &display,
                &NSArray::from_retained_slice(&ours),
                &NSArray::new(),
            ));
        };
        let is_wanted = |a: &Retained<SCRunningApplication>| a.applicationName().to_string() == *wanted;
        let apps: Vec<_> = content.applications().iter().filter(is_wanted).collect();
        if apps.is_empty() {
            return Err("application closed".into());
        }
        Ok(SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
            new,
            &display,
            &NSArray::from_retained_slice(&apps),
            &NSArray::new(),
        ))
    }
}

fn configuration() -> Retained<SCStreamConfiguration> {
    // SAFETY: setters with valid values.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setCapturesAudio(true);
        c.setSampleRate(SAMPLE_RATE as isize);
        c.setChannelCount(2);
        c.setExcludesCurrentProcessAudio(true);
        // There is no stream without a picture, so it is tiny and rare.
        c.setWidth(2);
        c.setHeight(2);
        c.setMinimumFrameInterval(CMTime::new(10, 1));
        c
    }
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[ivars = Sink]
    struct Receiver;

    unsafe impl NSObjectProtocol for Receiver {}

    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Audio
                && let Some(samples) = samples(sample)
            {
                self.ivars().samples(samples);
            }
        }
    }

    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            self.ivars().ended(&error.localizedDescription().to_string());
        }
    }
);

/// `AudioBufferList` with room for two channels.
#[repr(C)]
struct Buffers {
    count: u32,
    buffers: [AudioBuffer; 2],
}

/// Left and right in turn. The system keeps them apart.
fn samples(sample: &CMSampleBuffer) -> Option<Vec<f32>> {
    let none = AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: null_mut() };
    let mut list = Buffers { count: 0, buffers: [none, none] };
    let mut owner: *mut CMBlockBuffer = null_mut();
    // SAFETY: `list` has the size we say. `owner` is returned retained and keeps the
    // samples alive until the end of the function. They are 32-bit floats.
    unsafe {
        let status = sample.audio_buffer_list_with_retained_block_buffer(
            null_mut(),
            (&raw mut list).cast(),
            size_of::<Buffers>(),
            None,
            None,
            0,
            &mut owner,
        );
        let _owner = CFRetained::from_raw(NonNull::new(owner)?);
        if status != 0 {
            return None;
        }
        let channel = |b: &AudioBuffer| {
            let data = NonNull::new(b.mData.cast::<f32>())?;
            Some(std::slice::from_raw_parts(data.as_ptr(), b.mDataByteSize as usize / size_of::<f32>()))
        };
        let first = channel(&list.buffers[0])?;
        match (list.count, list.buffers[0].mNumberChannels) {
            (1, 2) => Some(first.to_vec()),
            (1, 1) => Some(first.iter().flat_map(|s| [*s; 2]).collect()),
            (2, 1) => Some(first.iter().zip(channel(&list.buffers[1])?).flat_map(|(l, r)| [*l, *r]).collect()),
            _ => None,
        }
    }
}

pub fn start(listen: Listen, sink: Sink) -> Result<Box<dyn Send>, String> {
    let filter = filter(&listen)?;
    let receiver = Receiver::alloc().set_ivars(sink);
    // SAFETY: NSObject's plain initialiser.
    let receiver: Retained<Receiver> = unsafe { msg_send![super(receiver), init] };
    let queue = DispatchQueue::new("sleep.sound", None);
    // SAFETY: live objects; the receiver may be called on any queue.
    let stream = unsafe {
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration(),
            Some(ProtocolObject::from_ref(&*receiver)),
        );
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*receiver),
                SCStreamOutputType::Audio,
                Some(&queue),
            )
            .map_err(|e| e.localizedDescription().to_string())?;
        stream
    };
    Ok(Box::new(Capture::start(stream, receiver)?))
}

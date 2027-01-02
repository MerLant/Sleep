//! The sound of programs: WASAPI can listen to one process with its children, or
//! to everything but these. A program that runs several times is captured as often, and
//! mixed.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use sleep_audio_common::SAMPLE_RATE;
use sleep_video_audio::Sink;
use sleep_video_common::programs::{App, Listen};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    DEVICE_STATE_ACTIVE, IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eRender,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, Ref, implement};

use crate::capture::{processes_with_windows, shell_process, string};
use crate::gpu::text;
use crate::mix::{Queue, mix};
use crate::processes::{Process, programs, roots, started};

const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How often captured sound is collected.
const POLL: Duration = Duration::from_millis(10);
/// What the system keeps for us in the meantime, in units of 100 ns: 200 ms.
const BUFFER: i64 = 2_000_000;

// ---- what there is ----

fn processes() -> windows::core::Result<Vec<Process>> {
    let mut list = vec![];
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: a structure that knows its size.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more.is_ok() {
            let file = string(&entry.szExeFile);
            let name = file.strip_suffix(".exe").unwrap_or(&file).to_owned();
            list.push(Process { id: entry.th32ProcessID, parent: entry.th32ParentProcessID, name });
            more = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    Ok(list)
}

pub fn within(names: &[String]) -> Vec<String> {
    processes().map(|p| started(&p, names)).unwrap_or_default()
}

/// COM on this thread, for as long as it is held.
struct Com;

impl Com {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: undone once, on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map(|()| Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: see above.
        unsafe { CoUninitialize() };
    }
}

/// Processes that have opened any speakers, sounding or not.
fn players() -> windows::core::Result<Vec<u32>> {
    let _com = Com::new()?;
    // SAFETY: calls on live objects.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let speakers = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut list = vec![];
        for n in 0..speakers.GetCount()? {
            let manager: IAudioSessionManager2 = speakers.Item(n)?.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            let process = |n| sessions.GetSession(n)?.cast::<IAudioSessionControl2>()?.GetProcessId();
            // Zero stands for the sounds of the system itself.
            list.extend((0..sessions.GetCount()?).filter_map(|n| process(n).ok()).filter(|id| *id != 0));
        }
        Ok(list)
    }
}

pub fn apps() -> Result<Vec<App>, String> {
    let mut candidates = processes_with_windows();
    // On a thread of its own, as this one may use COM in another way. Without
    // speakers there are none.
    let players = std::thread::spawn(players).join().map_err(|_| "plugin panicked")?;
    candidates.extend(players.unwrap_or_default());
    let names = programs(&processes().map_err(text)?, &candidates, std::process::id(), shell_process());
    Ok(names.into_iter().map(|name| App { id: name.clone(), name }).collect())
}

// ---- capturing ----

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// The sound of a process and its children, or of all others.
struct Source {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl Source {
    fn open(process: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<Self, String> {
        let client = Self::activate(process, mode)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: 2,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        // SAFETY: calls on live objects, with a valid format.
        unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None).map_err(text)?;
            let capture = client.GetService().map_err(text)?;
            client.Start().map_err(text)?;
            Ok(Self { client, capture })
        }
    }

    fn activate(process: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient, String> {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: process,
                    ProcessLoopbackMode: mode,
                },
            },
        };
        let blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: (&raw mut params).cast() };
        // Never dropped: that would free `params`, which is on the stack.
        let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    Anonymous: PROPVARIANT_0_0_0 { blob },
                    ..Default::default()
                }),
            },
        });
        let (tx, done) = channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        // SAFETY: the parameters live until the end of the function. The result is
        // read after the operation is over.
        unsafe {
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&raw const *variant),
                &handler,
            )
            .map_err(|e| format!("Windows 10 version 2004 or newer is required: {}", text(e)))?;
            if done.recv_timeout(ACTIVATION_TIMEOUT).is_err() {
                // It may still read them.
                std::mem::forget(Box::new(params));
                return Err("system did not respond".into());
            }
            let (mut result, mut client) = (Default::default(), None::<IUnknown>);
            operation.GetActivateResult(&mut result, &mut client).map_err(text)?;
            result.ok().map_err(text)?;
            client.ok_or("system did not respond")?.cast().map_err(text)
        }
    }

    /// Moves what has been captured to the end of `samples`.
    fn collect(&self, samples: &mut Vec<f32>) -> windows::core::Result<()> {
        // SAFETY: the system hands out a buffer with that many frames of the format
        // we asked for, until it is released.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let count = frames as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    samples.resize(samples.len() + count, 0.0);
                } else {
                    samples.extend_from_slice(std::slice::from_raw_parts(data.cast::<f32>(), count));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: a live object.
        let _ = unsafe { self.client.Stop() };
    }
}

fn open(listen: &Listen) -> Result<Vec<Source>, String> {
    let Listen::App(name) = listen else {
        return Ok(vec![Source::open(std::process::id(), PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?]);
    };
    let roots = roots(&processes().map_err(text)?, std::slice::from_ref(name));
    if roots.is_empty() {
        return Err("application closed".into());
    }
    roots.into_iter().map(|id| Source::open(id, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)).collect()
}

fn run(sources: &[Source], sink: &Sink, stop: &Receiver<()>) -> windows::core::Result<()> {
    let mut queues: Vec<Queue> = sources.iter().map(|_| Queue::default()).collect();
    while stop.recv_timeout(POLL) == Err(RecvTimeoutError::Timeout) {
        for (source, queue) in sources.iter().zip(&mut queues) {
            let before = queue.samples.len();
            source.collect(&mut queue.samples)?;
            queue.idle = if queue.samples.len() > before { 0 } else { queue.idle.saturating_add(1) };
        }
        sink.samples(mix(&mut queues));
    }
    Ok(())
}

struct Capture {
    /// Dropped to stop the thread.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start(listen: Listen, sink: Sink) -> Result<Box<dyn Send>, String> {
    let ((stop, stopped), (tx, opened)) = (channel(), channel());
    let thread = std::thread::Builder::new().name("sound".into()).spawn(move || {
        let com = Com::new().map_err(text);
        let sources = match com.as_ref().map_err(Clone::clone).and_then(|_| open(&listen)) {
            Ok(sources) => sources,
            Err(e) => return drop(tx.send(Err(e))),
        };
        let _ = tx.send(Ok(()));
        if let Err(e) = run(&sources, &sink, &stopped) {
            sink.ended(&text(e));
        }
        // Before COM goes.
        drop(sources);
    });
    let capture = Capture { stop: Some(stop), thread: Some(thread.map_err(|e| e.to_string())?) };
    opened.recv().map_err(|_| "plugin panicked".to_owned())??;
    Ok(Box::new(capture))
}

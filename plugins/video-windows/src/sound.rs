//! The sound of programs: WASAPI can listen to one process with its children, or
//! to everything but these. A program that runs several times is captured as often, and
//! mixed.

use std::any::Any;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use sleep_plugin::sound::SAMPLE_RATE;
use sleep_plugin_kit::programs::{App, Listen, Sink};
use sleep_plugin_kit::soft_clip;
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

const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How often captured sound is collected.
const POLL: Duration = Duration::from_millis(10);
/// What the system keeps for us in the meantime, in units of 100 ns: 200 ms.
const BUFFER: i64 = 2_000_000;

// ---- what there is ----

#[derive(Debug, Clone, PartialEq)]
struct Process {
    id: u32,
    parent: u32,
    /// `chrome` for `chrome.exe`.
    name: String,
}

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

/// A process and those that have started it, as far as they still run.
fn line(processes: &[Process], id: u32) -> Vec<&Process> {
    let mut line: Vec<&Process> = vec![];
    let mut next = id;
    while let Some(process) = processes.iter().find(|p| p.id == next) {
        // Numbers are used again, so this may be a circle.
        if line.contains(&process) {
            break;
        }
        line.push(process);
        next = process.parent;
    }
    line
}

/// Programs among these processes that can be captured without us. A process is
/// heard with all that it has started, which for the shell is nearly everything.
fn programs(processes: &[Process], candidates: &[u32], us: u32, shell: u32) -> Vec<String> {
    let ours: Vec<&str> = line(processes, us).iter().map(|p| p.name.as_str()).collect();
    let shell = processes.iter().find(|p| p.id == shell).map(|p| p.name.as_str());
    let mut names: Vec<String> = processes
        .iter()
        .filter(|p| candidates.contains(&p.id))
        .map(|p| p.name.as_str())
        // The frame around apps from the store; these have processes of their own.
        .filter(|n| !ours.contains(n) && shell != Some(n) && *n != "ApplicationFrameHost")
        .map(str::to_owned)
        .collect();
    names.sort_by_cached_key(|n| (n.to_lowercase(), n.clone()));
    names.dedup();
    names
}

/// The topmost processes of these programs. None is below another one, or it would
/// be heard twice.
fn roots(processes: &[Process], names: &[String]) -> Vec<u32> {
    let wanted = |p: &Process| names.contains(&p.name);
    let above = |p: &Process| line(processes, p.id).into_iter().skip(1).any(wanted);
    processes.iter().filter(|p| wanted(p) && !above(p)).map(|p| p.id).collect()
}

/// Those of these programs that others of them have started, every time they run.
fn started(processes: &[Process], names: &[String]) -> Vec<String> {
    let roots = roots(processes, names);
    let apart = |name: &String| processes.iter().any(|p| p.name == *name && roots.contains(&p.id));
    let runs = |name: &String| processes.iter().any(|p| p.name == *name);
    names.iter().filter(|n| runs(n) && !apart(n)).cloned().collect()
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
    let players = std::thread::spawn(players).join().map_err(|_| "паника в плагине")?;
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
            .map_err(|e| format!("нужна Windows 10 версии 2004 или новее: {}", text(e)))?;
            if done.recv_timeout(ACTIVATION_TIMEOUT).is_err() {
                // It may still read them.
                std::mem::forget(Box::new(params));
                return Err("система не ответила".into());
            }
            let (mut result, mut client) = (Default::default(), None::<IUnknown>);
            operation.GetActivateResult(&mut result, &mut client).map_err(text)?;
            result.ok().map_err(text)?;
            client.ok_or("система не ответила")?.cast().map_err(text)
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

/// What one source has brought and is not mixed yet.
#[derive(Default)]
struct Queue {
    samples: Vec<f32>,
    /// Polls that have brought nothing.
    idle: u32,
}

/// All that can be mixed now. A source that is a little late is waited for; one
/// that is silent is not.
fn mix(queues: &mut [Queue]) -> Vec<f32> {
    const PATIENCE: u32 = 4;
    let ready = queues.iter().filter(|q| !q.samples.is_empty() || q.idle < PATIENCE).map(|q| q.samples.len()).min();
    let mut mixed = vec![0.0; ready.unwrap_or(0)];
    for queue in &mut *queues {
        let n = queue.samples.len().min(mixed.len());
        mixed.iter_mut().zip(queue.samples.drain(..n)).for_each(|(m, s)| *m += s);
    }
    if queues.len() > 1 {
        mixed.iter_mut().for_each(|s| *s = soft_clip(*s));
    }
    mixed
}

fn open(listen: &Listen) -> Result<Vec<Source>, String> {
    let Listen::App(name) = listen else {
        return Ok(vec![Source::open(std::process::id(), PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?]);
    };
    let roots = roots(&processes().map_err(text)?, std::slice::from_ref(name));
    if roots.is_empty() {
        return Err("программа закрыта".into());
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

pub fn start(listen: Listen, sink: Sink) -> Result<Box<dyn Any + Send>, String> {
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
    opened.recv().map_err(|_| "паника в плагине".to_owned())??;
    Ok(Box::new(capture))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(id: u32, parent: u32, name: &str) -> Process {
        Process { id, parent, name: name.into() }
    }

    /// `steam` has started `game`, and the shell all others.
    fn some() -> Vec<Process> {
        vec![
            process(1, 0, "explorer"),
            process(2, 1, "chrome"),
            process(3, 2, "chrome"),
            process(4, 1, "steam"),
            process(5, 4, "game"),
            process(6, 1, "terminal"),
            process(7, 6, "sleep"),
            // Its parent is gone, and the number belongs to a child now.
            process(8, 9, "odd"),
            process(9, 8, "odd"),
        ]
    }

    #[test]
    fn programs_that_contain_us_are_left_out() {
        assert_eq!(programs(&some(), &[1, 2, 3, 5, 6, 7], 7, 1), ["chrome", "game"]);
        // Started by something else than the shell.
        assert_eq!(programs(&some(), &[1, 2], 4, 1), ["chrome"]);
    }

    #[test]
    fn nothing_is_heard_twice() {
        let roots = |names: &[&str]| roots(&some(), &names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(roots(&["chrome"]), [2]);
        assert_eq!(roots(&["game", "steam"]), [4]);
        assert_eq!(roots(&["chrome", "game"]), [2, 5]);
        assert!(roots(&["gone"]).is_empty());
        let started = |names: &[&str]| started(&some(), &names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(started(&["game", "steam", "chrome", "gone"]), ["game"]);
        assert!(started(&["game", "chrome"]).is_empty());
    }

    #[test]
    fn a_silent_program_does_not_hold_up_another() {
        let mut queues = [Queue { samples: vec![0.25; 4], idle: 0 }, Queue { samples: vec![0.5; 6], idle: 0 }];
        assert_eq!(mix(&mut queues), [0.75; 4]);
        // The first one is late.
        queues[0].idle = 1;
        assert!(mix(&mut queues).is_empty());
        queues[0].idle = 4;
        assert_eq!(mix(&mut queues), [0.5; 2]);
        assert!(mix(&mut queues).is_empty());
    }
}

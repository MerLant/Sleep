//! GigaEdge Enhance (<https://github.com/salute-developers/giga-edge-enhance>)
//! as a plugin: neural noise suppression and loudness normalisation.
//!
//! The vendor's library and model lie next to the plugin and are opened when
//! a node is created. `cargo plugin build gigaedge` fetches and packs them.

pub mod leveller;

pub mod loudness;

use std::collections::VecDeque;
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Mutex;

use libloading::{Library, Symbol};
use sleep_plugin::sound::{Block, CHUNK, Control, Kind, MONO, Node, Param, SAMPLE_RATE};

use crate::leveller::Leveller;

const LIBRARY: &str = if cfg!(target_os = "macos") {
    "lib/libgiga-edge-enhance.dylib"
} else if cfg!(windows) {
    "lib/giga-edge-enhance.dll"
} else {
    "lib/libgiga-edge-enhance.so"
};
const MODEL: &str = "quality48/model.onnx";

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});

const NODES: &[Kind] = &[
    Kind {
        id: "giga_edge",
        name: "GigaEdge Enhance",
        about: "Нейросетевое подавление шума, задержка 36 мс",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        recorded: false,
        create: |directory, _| Ok(Box::new(Denoiser::new(directory)?)),
    },
    Kind {
        id: "loudness",
        name: "Громкость (GigaEdge)",
        about: "Выравнивает громкость голоса",
        inputs: MONO,
        outputs: MONO,
        params: &[Param {
            id: "target",
            name: "Целевая громкость",
            initial: -15.0,
            control: Control::Range { min: -30.0, max: -9.0, step: 1.0, unit: "дБ" },
        }],
        recorded: false,
        create: |directory, _| Ok(Box::new(Loudness::new(directory)?)),
    },
];

type Handle = *mut c_void;
type Init = unsafe extern "C" fn(*const c_char, *mut Handle) -> c_int;
type Free = unsafe extern "C" fn(*mut Handle);
type CreateContext = unsafe extern "C" fn(Handle, *mut Handle, u32, u32) -> c_int;
type DestroyContext = unsafe extern "C" fn(Handle, *mut Handle);
type FrameSize = unsafe extern "C" fn(Handle, *mut u64) -> c_int;
type Denoise = unsafe extern "C" fn(Handle, Handle, *const u8, u64, *mut *mut u8, *mut u64) -> c_int;
type FreeProcess = unsafe extern "C" fn(Handle);
type AddLimiter = unsafe extern "C" fn(Handle) -> c_int;
type Process = unsafe extern "C" fn(Handle, *const u8, u64, *mut *mut u8, *mut u64) -> c_int;

#[cfg(not(windows))]
unsafe extern "C" {
    fn free(p: *mut c_void);
}

/// The library's `malloc` is that of `ucrtbase.dll`. Ours may be another one:
/// it is linked statically in builds for users.
///
/// # Safety
/// `p` must come from the library.
#[cfg(windows)]
unsafe fn free(p: *mut c_void) {
    type Free = unsafe extern "C" fn(*mut c_void);
    static FREE: std::sync::LazyLock<Option<Free>> = std::sync::LazyLock::new(|| {
        // SAFETY: a part of Windows, in memory since the library was opened.
        let runtime = Box::leak(Box::new(unsafe { Library::new("ucrtbase.dll") }.ok()?));
        // SAFETY: the type is that of C's `free`.
        unsafe { function(runtime, "free") }.ok()
    });
    if let Some(free) = *FREE {
        // SAFETY: guaranteed by the caller.
        unsafe { free(p) }
    }
}

/// Opened once and never closed: ONNX Runtime does not support unloading.
fn library(directory: &Path) -> Result<&'static Library, String> {
    static OPEN: Mutex<Option<&'static Library>> = Mutex::new(None);
    let mut open = OPEN.lock().map_err(|_| "library lock")?;
    if let Some(lib) = *open {
        return Ok(lib);
    }
    let lib = open_library(&directory.join(LIBRARY)).map_err(|e| e.to_string())?;
    Ok(open.insert(Box::leak(Box::new(lib))))
}

#[cfg(not(windows))]
fn open_library(path: &Path) -> Result<Library, libloading::Error> {
    // SAFETY: the library's initialisers have no requirements.
    unsafe { Library::new(path) }
}

/// Looks for the libraries it needs next to it first: Windows has an
/// `onnxruntime.dll` of its own, of another version.
#[cfg(windows)]
fn open_library(path: &Path) -> Result<Library, libloading::Error> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library as Windows,
    };
    // The flags want a full path with backslashes.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    // SAFETY: the library's initialisers have no requirements.
    let library =
        unsafe { Windows::load_with_flags(path, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) };
    library.map(Library::from)
}

/// # Safety
/// `T` must be the type of the function in `enhance/c_api.h`.
unsafe fn function<T: Copy>(library: &Library, name: &str) -> Result<T, String> {
    // SAFETY: guaranteed by the caller.
    let f: Symbol<T> = unsafe { library.get(name.as_bytes()) }.map_err(|e| e.to_string())?;
    Ok(*f)
}

/// Positive codes mean that the library is still collecting input.
fn check(what: &str, code: c_int) -> Result<(), String> {
    if code < 0 { Err(format!("{what}: код {code}")) } else { Ok(()) }
}

/// Calls a processing function and appends what it returns to `out`.
fn collect(
    input: &[f32],
    out: &mut VecDeque<f32>,
    call: impl FnOnce(*const u8, u64, *mut *mut u8, *mut u64) -> c_int,
) -> Result<(), String> {
    let (mut data, mut bytes) = (null_mut::<u8>(), 0u64);
    let code = call(input.as_ptr().cast(), size_of_val(input) as u64, &mut data, &mut bytes);
    if !data.is_null() {
        if code >= 0 {
            // SAFETY: on success `data` holds `bytes` bytes of floats from malloc.
            out.extend(unsafe { std::slice::from_raw_parts(data.cast::<f32>(), bytes as usize / size_of::<f32>()) });
        }
        // SAFETY: the API hands over ownership of the buffer.
        unsafe { free(data.cast()) };
    }
    check("обработка", code)
}

/// Neural noise suppression, `quality48`.
struct Denoiser {
    model: Handle,
    context: Handle,
    denoise: Denoise,
    destroy: DestroyContext,
    free: Free,
    /// The model takes whole 16 ms hops; chunks are 10 ms.
    hop: usize,
    input: Vec<f32>,
    output: VecDeque<f32>,
}

// SAFETY: the handles are not tied to a thread, and `&mut self` rules out
// concurrent use.
unsafe impl Send for Denoiser {}

impl Denoiser {
    pub fn new(directory: &Path) -> Result<Self, String> {
        let library = library(directory)?;
        let config = Config::write(&directory.join(MODEL))?;
        // SAFETY: the types match c_api.h, and handles are used as it requires.
        unsafe {
            let init: Init = function(library, "GigaEdgeEnhanceDenoiseInit")?;
            let create: CreateContext = function(library, "GigaEdgeEnhanceDenoiseCreateContext")?;
            let frame: FrameSize = function(library, "GigaEdgeEnhanceDenoiseGetInputFrameSize")?;
            let mut new = Self {
                model: null_mut(),
                context: null_mut(),
                denoise: function(library, "GigaEdgeEnhanceDenoiseProcessChunkFp")?,
                destroy: function(library, "GigaEdgeEnhanceDenoiseDestroyContext")?,
                free: function(library, "GigaEdgeEnhanceDenoiseFree")?,
                hop: 0,
                input: vec![],
                output: VecDeque::new(),
            };
            check("модель", init(config.path.as_ptr(), &mut new.model))?;
            check("контекст", create(new.model, &mut new.context, SAMPLE_RATE, SAMPLE_RATE))?;
            let mut hop = 0;
            check("размер кадра", frame(new.model, &mut hop))?;
            new.hop = hop as usize;
            if new.hop == 0 {
                return Err("пустой размер кадра".into());
            }
            Ok(new)
        }
    }
}

impl Node for Denoiser {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.input.extend_from_slice(&block.inputs[0]);
        while self.input.len() >= self.hop {
            // SAFETY: both handles are alive, and the sizes match the buffers.
            collect(&self.input[..self.hop], &mut self.output, |data, len, out, out_len| unsafe {
                (self.denoise)(self.model, self.context, data, len, out, out_len)
            })?;
            self.input.drain(..self.hop);
        }
        // Silence until the model has a chunk ready. This happens only at the
        // start and settles the delay.
        if self.output.len() >= CHUNK {
            block.outputs[0].iter_mut().zip(self.output.drain(..CHUNK)).for_each(|(s, o)| *s = o);
        }
        Ok(())
    }
}

impl Drop for Denoiser {
    fn drop(&mut self) {
        // SAFETY: the context goes before its model; neither is used again.
        unsafe {
            if !self.context.is_null() {
                (self.destroy)(self.model, &mut self.context);
            }
            if !self.model.is_null() {
                (self.free)(&mut self.model);
            }
        }
    }
}

/// Loudness normalisation followed by the library's limiter.
///
/// Detect speech on the signal that actually reaches this node.
struct Loudness {
    detector: Box<nnnoiseless::DenoiseState<'static>>,
    leveller: Leveller,
    limiter: Limiter,
    output: VecDeque<f32>,
}

impl Loudness {
    pub fn new(directory: &Path) -> Result<Self, String> {
        let limiter = Limiter::new(library(directory)?)?;
        Ok(Self {
            detector: nnnoiseless::DenoiseState::new(),
            leveller: Leveller::default(),
            limiter,
            output: VecDeque::new(),
        })
    }
}

impl Node for Loudness {
    fn configure(&mut self, values: &[f32]) {
        self.leveller.target = values[0];
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let mut samples = block.inputs[0];
        // RNNoise expects 16-bit levels. Keep the original samples for the leveller.
        let input = samples.map(|s| s * 32768.0);
        let speech = self.detector.process_frame(&mut [0.0; CHUNK], &input);
        self.leveller.run(&mut samples, speech);
        // SAFETY: the handle is alive, and the size matches the buffer.
        collect(&samples, &mut self.output, |data, len, out, out_len| unsafe {
            (self.limiter.process)(self.limiter.handle, data, len, out, out_len)
        })?;
        if self.output.len() >= CHUNK {
            block.outputs[0].iter_mut().zip(self.output.drain(..CHUNK)).for_each(|(s, o)| *s = o);
        }
        Ok(())
    }
}

struct Limiter {
    handle: Handle,
    process: Process,
    free: FreeProcess,
}

// SAFETY: as for `Denoiser`.
unsafe impl Send for Limiter {}

impl Limiter {
    fn new(library: &Library) -> Result<Self, String> {
        // SAFETY: the types match c_api.h; an empty config selects the defaults.
        unsafe {
            let init: Init = function(library, "GigaEdgeEnhanceAudioProcessInit")?;
            let add: AddLimiter = function(library, "GigaEdgeEnhanceAudioProcessAddLim")?;
            let mut new = Self {
                handle: null_mut(),
                process: function(library, "GigaEdgeEnhanceAudioProcessChunkFp")?,
                free: function(library, "GigaEdgeEnhanceAudioProcessFree")?,
            };
            check("ограничитель", init(c"".as_ptr(), &mut new.handle))?;
            check("ограничитель", add(new.handle))?;
            Ok(new)
        }
    }
}

impl Drop for Limiter {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: the handle is alive and not used again.
            unsafe { (self.free)(self.handle) }
        }
    }
}

/// The library resolves `model_path` against the working directory, so the
/// config is written anew with an absolute path. Deleted after loading.
struct Config {
    file: PathBuf,
    path: CString,
}

impl Config {
    fn write(model: &Path) -> Result<Self, String> {
        let model = model.canonicalize().map_err(|e| e.to_string())?;
        let unique = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
        let file = std::env::temp_dir().join(format!("sleep-gigaedge-{}-{unique}.yaml", std::process::id()));
        let path = c_path(&file).ok_or_else(|| format!("библиотека не поймёт путь {}", file.display()))?;
        let yaml = format!(
            "model:\n  model_path: '{}'\n\
             feature_params:\n  sampling_freq: 48000\n  frame_size_ms: 32\n  frame_stride_ms: 16\n  window_type: hanning\n\
             inference:\n  gpu: false\n  engine_num_threads: 1\n  model_type: denoiser_discr_web_model\n",
            model.display().to_string().replace('\'', "''")
        );
        std::fs::write(&file, yaml).map_err(|e| e.to_string())?;
        Ok(Self { file, path })
    }
}

#[cfg(not(windows))]
fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.to_str()?).ok()
}

/// The library opens the config by a path in the system's 8-bit encoding, while
/// the user's name in it may be in Cyrillic. The model's path is in UTF-8.
#[cfg(windows)]
fn c_path(path: &Path) -> Option<CString> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Globalization::{CP_ACP, WC_NO_BEST_FIT_CHARS, WideCharToMultiByte};
    use windows::core::{BOOL, PCSTR};

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let mut bytes = vec![0; wide.len() * 4];
    let mut lossy = BOOL(0);
    // SAFETY: the pointer is to a variable that outlives the call.
    let len = unsafe {
        WideCharToMultiByte(CP_ACP, WC_NO_BEST_FIT_CHARS, &wide, Some(&mut bytes), PCSTR::null(), Some(&mut lossy))
    };
    bytes.truncate(usize::try_from(len).ok()?);
    if bytes.is_empty() || lossy.as_bool() { None } else { CString::new(bytes).ok() }
}

impl Drop for Config {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

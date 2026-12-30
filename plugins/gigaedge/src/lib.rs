//! GigaEdge Enhance (<https://github.com/salute-developers/giga-edge-enhance>)
//! as a plugin: neural noise suppression and loudness normalisation.
//!
//! The vendor's library and model lie next to the plugin and are opened when
//! a node is created. `cargo plugin build gigaedge` fetches and packs them.

use std::collections::VecDeque;
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Mutex;

use libloading::{Library, Symbol};
use sleep_plugin::{Block, CHUNK, Control, MONO, Node, Param, Plugin, SAMPLE_RATE, Samples};
use sleep_plugin_kit::loudness::{Weighting, factor, lufs};

const LIBRARY: &str = if cfg!(target_os = "macos") {
    "lib/libgiga-edge-enhance.dylib"
} else if cfg!(windows) {
    "lib/giga-edge-enhance.dll"
} else {
    "lib/libgiga-edge-enhance.so"
};
const MODEL: &str = "quality48/model.onnx";

sleep_plugin::export! {
    nodes: &[
        Plugin {
            id: "giga_edge",
            name: "GigaEdge Enhance",
            about: "Нейросетевое подавление шума, задержка 36 мс",
            inputs: MONO,
            outputs: MONO,
            params: &[],
            create: |directory, _| Ok(Box::new(Denoiser::new(directory)?)),
        },
        Plugin {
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
            create: |directory, _| Ok(Box::new(Loudness::new(directory)?)),
        },
    ],
}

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
pub struct Denoiser {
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
/// The library has a loudness control too, but it is told of speech only by a detector of
/// its own. That one costs up to 1 ms per block on Windows, while the client has
/// searched for speech already. Without it, a quiet voice after a loud one stays quiet.
pub struct Loudness {
    leveller: Leveller,
    limiter: Limiter,
    output: VecDeque<f32>,
}

impl Loudness {
    pub fn new(directory: &Path) -> Result<Self, String> {
        let limiter = Limiter::new(library(directory)?)?;
        Ok(Self { leveller: Leveller::default(), limiter, output: VecDeque::new() })
    }
}

impl Node for Loudness {
    fn configure(&mut self, values: &[f32]) {
        self.leveller.target = values[0];
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let mut samples = block.inputs[0];
        self.leveller.run(&mut samples, block.speech);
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

/// Finds the gain that brings speech to the target.
#[derive(Default)]
struct Leveller {
    target: f32,
    weighting: Weighting,
    /// Power of the last blocks of speech. Pauses do not count, so they keep the gain
    /// and are not raised to the loudness of speech.
    speech: VecDeque<f64>,
    /// Power right now, whatever the sound.
    now: f64,
    gain_db: f32,
}

impl Leveller {
    const SPEECH: f32 = 0.5;
    /// Below this it is a distant voice or a mistake of the detector.
    const FLOOR: f32 = -60.0;
    /// Speech needed before it is trusted: 100 ms.
    const ENOUGH: usize = 10;
    /// Speech it is averaged over: 3 s.
    const MEMORY: usize = 300;
    const MAX_GAIN: f32 = 30.0;
    /// Sudden loudness may exceed the target by this much.
    const HEADROOM: f32 = 6.0;
    /// Largest changes per block, in dB: quick to protect, slower to raise.
    const RISE: f32 = 0.3;
    const FALL: f32 = 4.0;

    /// The gain that this block should have, in dB.
    fn wanted(&mut self, power: f64, speech: f32) -> f32 {
        if speech >= Self::SPEECH && lufs(power) > Self::FLOOR {
            if self.speech.len() == Self::MEMORY {
                self.speech.pop_front();
            }
            self.speech.push_back(power);
        }
        self.now += (power - self.now) * if power > self.now { 0.3 } else { 0.03 };
        let steady = if self.speech.len() < Self::ENOUGH {
            0.0
        } else {
            let mean = self.speech.iter().sum::<f64>() / self.speech.len() as f64;
            (self.target - lufs(mean)).clamp(-Self::MAX_GAIN, Self::MAX_GAIN)
        };
        steady.min(self.target + Self::HEADROOM - lufs(self.now))
    }

    fn run(&mut self, samples: &mut Samples, speech: f32) {
        let power = self.weighting.power(samples);
        let wanted = self.wanted(power, speech);
        let from = factor(self.gain_db);
        self.gain_db += (wanted - self.gain_db).clamp(-Self::FALL, Self::RISE);
        let step = (factor(self.gain_db) - from) / CHUNK as f32;
        for (n, s) in samples.iter_mut().enumerate() {
            *s *= from + step * (n + 1) as f32;
        }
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    /// Feeds blocks of a 997 Hz tone of this level; returns the last level, in dB.
    fn tone(leveller: &mut Leveller, level: f32, speech: f32, blocks: usize) -> f32 {
        let mut peak = 0.0;
        for b in 0..blocks {
            let turn = |n: usize| ((b * CHUNK + n) as f32 * 997.0 / 48_000.0).fract() * std::f32::consts::TAU;
            let mut samples = std::array::from_fn(|n| turn(n).sin() * factor(level));
            leveller.run(&mut samples, speech);
            peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        }
        20.0 * peak.log10()
    }

    #[test]
    fn a_quiet_voice_is_raised_also_after_a_loud_one() {
        let mut leveller = Leveller { target: -15.0, ..Leveller::default() };
        // A tone has 3 dB more at its peaks than in LUFS.
        for level in [-32.0, -6.0, -32.0] {
            let out = tone(&mut leveller, level, 1.0, 500);
            assert!((out + 12.0).abs() < 0.3, "{level} dB -> {out} dB");
        }
    }

    #[test]
    fn pauses_keep_the_gain_and_sudden_loudness_is_caught() {
        let mut leveller = Leveller { target: -15.0, ..Leveller::default() };
        let silence = tone(&mut leveller, -55.0, 0.0, 500);
        assert!((silence + 55.0).abs() < 0.3, "raised to {silence} dB before anybody spoke");
        tone(&mut leveller, -32.0, 1.0, 500);
        let noise = tone(&mut leveller, -55.0, 0.0, 2000);
        assert!((noise + 35.0).abs() < 0.3, "noise went to {noise} dB");
        let clip = tone(&mut leveller, -3.0, 0.0, 10);
        assert!((clip + 6.0).abs() < 1.0, "a clip went to {clip} dB");
    }

    fn loudness() -> Loudness {
        let mut node = Loudness::new(&installed()).unwrap();
        node.configure(&[-15.0]);
        node
    }

    fn installed() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/plugins/gigaedge")
    }

    /// Runs `seconds` of `signal` through `node`; returns the output, the
    /// mean and the longest time per chunk.
    fn run(node: &mut dyn Node, seconds: usize, signal: impl Fn(usize) -> f32) -> (Vec<f32>, Duration, Duration) {
        let (mut out, mut total, mut worst) = (vec![], Duration::ZERO, Duration::ZERO);
        let chunks = seconds * 100;
        for c in 0..chunks {
            let input = [std::array::from_fn(|i| signal(c * CHUNK + i))];
            let mut output = [[0.0; CHUNK]];
            let mut block = Block { inputs: &input, outputs: &mut output, speech: 1.0 };
            let start = Instant::now();
            node.process(&mut block).unwrap();
            let took = start.elapsed();
            total += took;
            worst = worst.max(took);
            out.extend(output[0]);
        }
        (out, total / chunks as u32, worst)
    }

    /// Needs `cargo plugin build gigaedge`:
    /// `cargo test -p sleep-plugin-gigaedge --release -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the GigaEdge library"]
    fn denoiser_removes_noise_in_real_time() {
        // Rumble, like a fan or a street: random steps through a low-pass.
        let (mut seed, mut level) = (1u32, 0.0f32);
        let rumble: Vec<f32> = (0..10 * SAMPLE_RATE)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                level = level * 0.97 + ((seed >> 16) as f32 / 65536.0 - 0.5) * 0.02;
                level
            })
            .collect();
        let mut node = Denoiser::new(&installed()).unwrap();
        let (out, mean, worst) = run(&mut node, 10, |i| rumble[i]);
        let (before, after) = (rms(&rumble), rms(&out[out.len() / 2..]));
        println!("denoiser: {mean:?} per 10 ms, worst {worst:?}, noise {before:.4} -> {after:.6}");
        // The model holds back until it has heard speech, so noise alone drops
        // by some 8 dB; after speech it is far more.
        assert!(after < before / 2.0);
        assert!(mean < Duration::from_millis(3));
    }

    /// The one of Windows would be loaded without a word, and fail later.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs the GigaEdge library"]
    fn the_libraries_come_from_our_folder() {
        use libloading::os::windows::Library as Windows;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::System::LibraryLoader::GetModuleFileNameW;

        let own = installed().join("lib").canonicalize().unwrap();
        library(&installed()).unwrap();
        for name in ["onnxruntime.dll", "msvcp140.dll", "msvcp140_1.dll", "vcruntime140.dll", "vcruntime140_1.dll"] {
            let mut path = [0; 1024];
            let module = Windows::open_already_loaded(name).unwrap().into_raw();
            // SAFETY: the module stays loaded.
            let len = unsafe { GetModuleFileNameW(Some(HMODULE(module as _)), &mut path) } as usize;
            let path = PathBuf::from(String::from_utf16(&path[..len]).unwrap()).canonicalize().unwrap();
            assert_eq!(path.parent(), Some(&*own), "{name}");
        }
    }

    #[test]
    #[ignore = "needs the GigaEdge library"]
    fn loudness_raises_a_quiet_voice() {
        let quiet = |i: usize| {
            let t = i as f32 / 48_000.0;
            (t * 200.0 * std::f32::consts::TAU).sin() * 0.02 * (t * 20.0).sin().abs()
        };
        let mut node = loudness();
        let (out, mean, worst) = run(&mut node, 10, quiet);
        let input: Vec<f32> = (0..out.len()).map(quiet).collect();
        let (before, after) = (rms(&input), rms(&out[out.len() / 2..]));
        println!("loudness: {mean:?} per 10 ms, worst {worst:?}, {before:.4} -> {after:.4}");
        assert!(after > before * 2.0);
        assert!(out.iter().all(|s| s.abs() <= 1.0));
    }

    #[test]
    #[ignore = "needs the GigaEdge library"]
    fn a_new_target_is_quick_and_takes_effect() {
        let tone = |i: usize| (i as f32 * 200.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.1;
        let mut node = loudness();
        let loud = rms(&run(&mut node, 6, tone).0[4 * 48_000..]);
        let start = Instant::now();
        node.configure(&[-27.0]);
        let took = start.elapsed();
        let quiet = rms(&run(&mut node, 6, tone).0[4 * 48_000..]);
        println!("target -15: {loud:.4}, -27: {quiet:.4}, change took {took:?}");
        assert!(quiet < loud / 2.0);
        assert!(took < Duration::from_millis(5));
    }
}

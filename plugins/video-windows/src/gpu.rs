//! The graphics card: Direct3D 11, its converter of sizes and colours, and what
//! Media Foundation needs to use both. The plugin that watches has it from here as well.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample, MF_VERSION, MFCreateDXGIDeviceManager, MFSTARTUP_LITE, MFStartup,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::{Interface, Result};

pub fn text(e: windows::core::Error) -> String {
    format!("{} ({:#010x})", e.message().trim(), e.code().0)
}

/// A call that hands something over through a pointer, and has succeeded.
pub fn some<T>(made: Option<T>) -> Result<T> {
    made.ok_or_else(windows::core::Error::empty)
}

/// Once per process. Threads of ours need no preparation of their own after it.
fn prepare() -> Result<()> {
    static READY: OnceLock<Result<()>> = OnceLock::new();
    // SAFETY: plain calls. They are never undone, as plugins are never unloaded.
    READY
        .get_or_init(|| unsafe {
            CoIncrementMTAUsage()?;
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
        })
        .clone()
}

/// Clones are the same device. Every share and viewer has its own, so that they do
/// not wait for each other.
#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    pub fn open() -> Result<Self> {
        prepare()?;
        let (mut device, mut context) = (None, None);
        // SAFETY: valid pointers.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = some(device)?;
            // The codecs use it on threads of their own.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            Ok(Self { device, context: some(context)? })
        }
    }

    pub fn manager(&self) -> Result<IMFDXGIDeviceManager> {
        let (mut token, mut manager) = (0, None);
        // SAFETY: valid pointers.
        unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = some(manager)?;
            manager.ResetDevice(&self.device, token)?;
            Ok(manager)
        }
    }

    /// `pixels` are rows without gaps, 4 bytes each.
    pub fn texture(
        &self,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        usage: Usage,
        pixels: Option<&[u8]>,
    ) -> Result<ID3D11Texture2D> {
        let (usage, bind, access) = match usage {
            Usage::Target => (D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0),
            Usage::Read => (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32),
        };
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: access,
            MiscFlags: 0,
        };
        let data = pixels.map(|p| {
            assert!(p.len() as u64 >= u64::from(width) * u64::from(height) * 4, "a picture is cut off");
            D3D11_SUBRESOURCE_DATA { pSysMem: p.as_ptr().cast(), SysMemPitch: width * 4, SysMemSlicePitch: 0 }
        });
        let mut texture = None;
        // SAFETY: valid pointers, and enough pixels.
        unsafe {
            let data = data.as_ref().map(std::ptr::from_ref);
            self.device.CreateTexture2D(&description, data, Some(&mut texture))?;
        }
        some(texture)
    }
}

pub enum Usage {
    /// The converter reads and writes it.
    Target,
    /// The CPU reads it.
    Read,
}

/// Scales, and converts between sRGB and the BT.601 matrix in limited range, on
/// the video engine of the card.
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Colours {
    Rgb,
    Yuv,
}

impl Colours {
    fn describe(self) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        // The matrix is bit 2, where 0 means BT.601. The range of YUV is in bits 4
        // and 5, where 1 means 16 to 235; that of RGB is bit 1, 0 for all values.
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: if self == Self::Yuv { 1 << 4 } else { 0 } }
    }
}

impl Converter {
    /// Sizes are hints, except that no texture may be smaller.
    pub fn new(gpu: &Gpu, from: (u32, u32), to: (u32, u32), direction: (Colours, Colours)) -> Result<Self> {
        let device: ID3D11VideoDevice = gpu.device.cast()?;
        let context: ID3D11VideoContext = gpu.context.cast()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            ..Default::default()
        };
        // SAFETY: valid pointers and live objects.
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&content)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // Drivers "improve" videos with it: text and colours would change.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &direction.0.describe());
            context.VideoProcessorSetOutputColorSpace(&processor, &direction.1.describe());
            Ok(Self { device, context, enumerator, processor })
        }
    }

    /// Fills `target`, or only `place` in it with black around, with the top left
    /// `size` of one slice of `source`.
    pub fn convert(
        &self,
        source: &ID3D11Texture2D,
        slice: u32,
        size: (u32, u32),
        target: &ID3D11Texture2D,
        target_slice: u32,
        place: Option<RECT>,
    ) -> Result<()> {
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice },
            },
        };
        let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2DArray: D3D11_TEX2D_ARRAY_VPOV { MipSlice: 0, FirstArraySlice: target_slice, ArraySize: 1 },
            },
        };
        let area = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        let (mut from, mut to) = (None, None);
        // SAFETY: valid pointers and live objects; the view in `stream` is released
        // after its use.
        unsafe {
            self.device.CreateVideoProcessorInputView(source, &self.enumerator, &input, Some(&mut from))?;
            self.device.CreateVideoProcessorOutputView(target, &self.enumerator, &output, Some(&mut to))?;
            self.context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&area));
            let place = place.as_ref().map(std::ptr::from_ref);
            self.context.VideoProcessorSetStreamDestRect(&self.processor, 0, place.is_some(), place);
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(from),
                ..Default::default()
            };
            let done = self.context.VideoProcessorBlt(&self.processor, &some(to)?, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done
        }
    }
}

/// Media Foundation counts in units of 100 ns, streams at 90 kHz.
pub fn to_system(time: u64) -> i64 {
    (time * 1000 / 9) as i64
}

/// The way back, to the same number.
pub fn from_system(time: i64) -> u64 {
    (time.max(0) as u64 * 9).div_ceil(1000)
}

pub fn texture_of(sample: &IMFSample) -> Result<(ID3D11Texture2D, u32)> {
    // SAFETY: the pointer is for an interface of the type that is asked for.
    unsafe {
        let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
        let mut texture = std::ptr::null_mut();
        buffer.GetResource(&ID3D11Texture2D::IID, &mut texture)?;
        Ok((ID3D11Texture2D::from_raw(texture), buffer.GetSubresourceIndex()?))
    }
}

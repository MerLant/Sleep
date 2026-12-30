//! The H.264 decoder of Windows, which works on the graphics card, and the way of
//! its pictures into the view, or into memory.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use sleep_plugin::stream::{self, Pictures};
use sleep_plugin_kit::annexb::{NAL_SPS, nal_type, nals};
use windows::Win32::Graphics::Direct3D11::{D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{Interface, Result};

use crate::encoder::{texture_of, to_system};
use crate::gpu::{Colours, Converter, Gpu, Usage, text};
use crate::view::{Picture, View};

pub struct Viewer {
    exit: Exit,
    /// Checked when the viewer opens, and used by the first decoder.
    gpu: Option<Gpu>,
    decoder: Option<Decoder>,
}

impl Viewer {
    /// Main thread only, if it is to have a view.
    pub fn new(native: bool, pictures: Pictures) -> std::result::Result<Self, String> {
        let gpu = Some(Gpu::open().map_err(text)?);
        let exit = if native { Exit::View(View::open(pictures).map_err(text)?) } else { Exit::Memory(pictures, None) };
        Ok(Self { exit, gpu, decoder: None })
    }

    fn open(&mut self) -> Result<Decoder> {
        // After an error the card may be gone, say because its driver was updated.
        let gpu = self.gpu.take().map_or_else(Gpu::open, Ok)?;
        Decoder::new(gpu)
    }
}

impl stream::Viewer for Viewer {
    fn decode(&mut self, data: &[u8], time: u64) -> std::result::Result<(), String> {
        let decoder = match self.decoder.take() {
            Some(decoder) => decoder,
            None if nals(data).any(|nal| nal_type(nal) == NAL_SPS) => self.open().map_err(text)?,
            None => return Err("no keyframe yet".into()),
        };
        // Kept only if all is well.
        let decoder = self.decoder.insert(decoder);
        let result = decoder.decode(data, time, &mut self.exit);
        if result.is_err() {
            self.decoder = None;
        }
        result.map_err(text)
    }

    fn view(&self) -> *mut c_void {
        match &self.exit {
            Exit::View(view) => view.handle(),
            Exit::Memory(..) => std::ptr::null_mut(),
        }
    }
}

/// Where decoded pictures go.
enum Exit {
    View(View),
    Memory(Pictures, Option<Readback>),
}

/// Pictures that wait in the view, or are on the screen.
const HELD: u32 = 6;

struct Decoder {
    gpu: Gpu,
    transform: IMFTransform,
    /// The size of the pictures, without what the codec adds at the edges.
    size: (u32, u32),
}

/// How pictures of one size get from one decoder into memory.
struct Readback {
    gpu: Gpu,
    size: (u32, u32),
    converter: Converter,
    target: ID3D11Texture2D,
    memory: ID3D11Texture2D,
}

// SAFETY: neither the decoder nor Direct3D is bound to a thread, and `&mut self`
// serialises our calls.
unsafe impl Send for Decoder {}

impl Decoder {
    fn new(gpu: Gpu) -> Result<Self> {
        // SAFETY: plain calls with live objects.
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            // One picture out for every one in.
            transform.cast::<ICodecAPI>()?.SetValue(&CODECAPI_AVLowLatencyMode, &1u32.into())?;
            // The view holds some for a while.
            transform.GetOutputStreamAttributes(0)?.SetUINT32(&MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT, HELD)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager()?.as_raw() as usize)?;
            let coded = MFCreateMediaType()?;
            coded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            coded.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            transform.SetInputType(0, &coded, 0)?;
            let mut decoder = Self { gpu, transform, size: (0, 0) };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        // SAFETY: the area is a plain structure, as large as the buffer.
        unsafe {
            for n in 0.. {
                let output = self.transform.GetOutputAvailableType(0, n)?;
                if output.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &output, 0)?;
                let size = output.GetUINT64(&MF_MT_FRAME_SIZE)?;
                self.size = ((size >> 32) as u32, size as u32);
                let mut area = [0; size_of::<MFVideoArea>()];
                if output.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None).is_ok() {
                    let area: MFVideoArea = std::ptr::read_unaligned(area.as_ptr().cast());
                    self.size = (area.Area.cx as u32, area.Area.cy as u32);
                }
                break;
            }
            Ok(())
        }
    }

    fn decode(&mut self, data: &[u8], time: u64, exit: &mut Exit) -> Result<()> {
        // SAFETY: the buffer has room for `data` while it is locked.
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            to.copy_from_nonoverlapping(data.as_ptr(), data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(to_system(time))?;
            self.transform.ProcessInput(0, &sample, 0)?;
            while let Some(picture) = self.next()? {
                match exit {
                    Exit::View(view) => {
                        let (texture, slice) = texture_of(&picture)?;
                        view.show(Picture {
                            gpu: self.gpu.clone(),
                            texture,
                            slice,
                            size: self.size,
                            time: to_system(time) * 100,
                            _sample: picture,
                        });
                    }
                    Exit::Memory(pictures, readback) => self.send(&picture, pictures, readback)?,
                }
            }
            Ok(())
        }
    }

    fn next(&mut self) -> Result<Option<IMFSample>> {
        loop {
            let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            // SAFETY: on a graphics card the decoder brings its own samples; what it
            // leaves in the structure is ours.
            let (result, sample) = unsafe {
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let [mut output] = output;
                ManuallyDrop::drop(&mut output.pEvents);
                (result, ManuallyDrop::take(&mut output.pSample))
            };
            match result {
                Ok(()) => return Ok(sample),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.choose_output()?,
                Err(e) => return Err(e),
            }
        }
    }

    fn send(&self, picture: &IMFSample, pictures: &Pictures, readback: &mut Option<Readback>) -> Result<()> {
        // SAFETY: the memory has `height` rows while it is mapped.
        unsafe {
            let (texture, slice) = texture_of(picture)?;
            let size = self.size;
            let readback = match readback {
                Some(r) if r.size == size && r.gpu.device == self.gpu.device => r,
                slot => {
                    let bgra = |usage| self.gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, usage, None);
                    let converter = Converter::new(&self.gpu, size, size, (Colours::Yuv, Colours::Rgb))?;
                    let (target, memory) = (bgra(Usage::Target)?, bgra(Usage::Read)?);
                    slot.insert(Readback { gpu: self.gpu.clone(), size, converter, target, memory })
                }
            };
            readback.converter.convert(&texture, slice, size, &readback.target, 0, None)?;
            let context = &self.gpu.context;
            context.CopyResource(&readback.memory, &readback.target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&readback.memory, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let data = std::slice::from_raw_parts(mapped.pData.cast(), mapped.RowPitch as usize * size.1 as usize);
            pictures.send(size.0, size.1, mapped.RowPitch, data);
            context.Unmap(&readback.memory, 0);
            Ok(())
        }
    }
}

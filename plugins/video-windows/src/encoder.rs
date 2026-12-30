//! The H.264 encoder of the graphics card, whoever has made it, through Media
//! Foundation.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use sleep_plugin_kit::annexb::{NAL_IDR, NAL_SPS, nal_type, nals};
use sleep_plugin_kit::encoding::{self, EncoderConfig, OnPacket};
use windows::Graphics::Capture::Direct3D11CaptureFrame;
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, Result};

use crate::gpu::{Colours, Converter, Gpu, some, text};

/// A picture is encoded within milliseconds; after this long something is wrong.
const STUCK: Duration = Duration::from_secs(1);
/// Textures for the encoder: it holds some while it works.
const SURFACES: u32 = 8;

/// Media Foundation counts in units of 100 ns, streams at 90 kHz.
pub fn to_system(time: u64) -> i64 {
    (time * 1000 / 9) as i64
}

fn from_system(time: i64) -> u64 {
    (time.max(0) as u64 * 9).div_ceil(1000)
}

/// Two numbers in one attribute.
pub fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// BGRA in GPU memory. Clones share it.
#[derive(Clone)]
pub struct Frame {
    pub texture: ID3D11Texture2D,
    /// What is used of the texture, from the top left.
    pub size: (u32, u32),
    /// Keeps the system from drawing into the texture meanwhile.
    pub _owner: Option<Arc<Captured>>,
}

/// Goes back to the system when nobody needs it any more.
pub struct Captured(pub Direct3D11CaptureFrame);

impl Drop for Captured {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

pub struct Encoder {
    gpu: Gpu,
    config: EncoderConfig,
    /// For frames whose texture has this size.
    converter: Option<(Converter, (u32, u32))>,
    transform: IMFTransform,
    settings: ICodecAPI,
    surfaces: IMFVideoSampleAllocatorEx,
    /// The encoder has room for one more picture.
    room: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Encoder {
    pub fn new(gpu: Gpu, config: EncoderConfig, packets: OnPacket) -> std::result::Result<Self, String> {
        let transform = find(&gpu)
            .map_err(text)?
            .ok_or("видеокарта не умеет кодировать H.264. Поможет плагин «Экран на процессоре»")?;
        Self::set_up(gpu, config, packets, transform).map_err(text)
    }

    fn set_up(gpu: Gpu, config: EncoderConfig, packets: OnPacket, transform: IMFTransform) -> Result<Self> {
        // SAFETY: plain calls with live objects.
        unsafe {
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let manager = gpu.manager()?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            let coded = video_type(&MFVideoFormat_H264, &config)?;
            coded.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)?;
            coded.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &coded, 0)?;
            let raw = video_type(&MFVideoFormat_NV12, &config)?;
            transform.SetInputType(0, &raw, 0)?;

            let settings: ICodecAPI = transform.cast()?;
            // What an encoder accepts varies; most of it has sensible defaults.
            let set = |key: &GUID, value: VARIANT| drop(settings.SetValue(key, &value));
            set(&CODECAPI_AVLowLatencyMode, true.into());
            set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into());
            set(&CODECAPI_AVEncCommonMeanBitRate, config.bitrate.into());
            // B-frames would add latency and are never used in WebRTC.
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // With several, OpenH264 garbles whatever moves.
            set(&CODECAPI_AVEncVideoMaxNumRefFrame, 1u32.into());
            // Viewers ask for keyframes; periodic ones only cost bitrate.
            set(&CODECAPI_AVEncMPVGOPSize, u32::MAX.into());

            let mut surfaces = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut surfaces)?;
            let surfaces = IMFVideoSampleAllocatorEx::from_raw(surfaces);
            surfaces.SetDirectXManager(&manager)?;
            let mut wanted = None;
            MFCreateAttributes(&mut wanted, 1)?;
            let wanted = some(wanted)?;
            // The converter draws, the encoder reads.
            wanted
                .SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32)?;
            surfaces.InitializeSampleAllocatorEx(2, SURFACES, &wanted, &raw)?;

            let events: IMFMediaEventGenerator = transform.cast()?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let (tx, room) = channel();
            let output = Output { transform: transform.clone(), events, packets };
            let thread = std::thread::Builder::new().name("video-packets".into()).spawn(move || output.run(tx))?;
            Ok(Self { gpu, config, converter: None, transform, settings, surfaces, room, thread: Some(thread) })
        }
    }

    fn submit(&mut self, frame: &Frame, time: u64, keyframe: bool) -> Result<()> {
        // SAFETY: plain calls with live objects.
        unsafe {
            let mut description = Default::default();
            frame.texture.GetDesc(&mut description);
            let whole = (description.Width, description.Height);
            let converter = match &mut self.converter {
                Some((converter, size)) if *size == whole => converter,
                slot => {
                    let to = (self.config.width, self.config.height);
                    let converter = Converter::new(&self.gpu, whole, to, (Colours::Rgb, Colours::Yuv))?;
                    &mut slot.insert((converter, whole)).0
                }
            };
            let sample = self.surfaces.AllocateSample()?;
            let (texture, slice) = texture_of(&sample)?;
            converter.convert(&frame.texture, 0, frame.size, &texture, slice, None)?;
            sample.SetSampleTime(to_system(time))?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.config.fps.max(1)))?;
            if keyframe {
                self.settings.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
            }
            self.transform.ProcessInput(0, &sample, 0)
        }
    }
}

impl encoding::Encoder for Encoder {
    type Frame = Frame;

    fn encode(&mut self, frame: &Frame, time: u64, keyframe: bool) -> std::result::Result<(), String> {
        self.room.recv_timeout(STUCK).map_err(|_| "кодировщик не отвечает")?;
        self.submit(frame, time, keyframe).map_err(text)
    }

    /// The frame rate of a running encoder is fixed, and it shares the bits among as many
    /// frames. When fewer come, each may be as much larger.
    fn set_rate(&mut self, bitrate: u32, fps: u32) {
        let scaled = u64::from(bitrate) * u64::from(self.config.fps) / u64::from(fps.max(1));
        let bitrate = scaled.min(u32::MAX.into()) as u32;
        // SAFETY: a live object.
        if let Err(e) = unsafe { self.settings.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate.into()) } {
            eprintln!("video bitrate: {}", text(e));
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // The last packets still count: while a window is being resized, every
        // encoder has only one. The thread ends after them, and `room` with it.
        // SAFETY: a live object.
        if unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.is_ok() {
            while self.room.recv_timeout(STUCK).is_ok() {}
        }
        // SAFETY: live objects. The shutdown ends the wait for events in any case;
        // without the thread nothing calls back.
        unsafe {
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The encoder of the card the device is on.
///
fn find(gpu: &Gpu) -> Result<Option<IMFTransform>> {
    // SAFETY: valid pointers. The list and its entries belong to us.
    unsafe {
        let adapter = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;
        let mut wanted = None;
        MFCreateAttributes(&mut wanted, 1)?;
        let wanted = some(wanted)?;
        let luid: [u8; 8] = std::mem::transmute(adapter);
        wanted.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)?;
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &wanted,
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(None);
        }
        let found: Vec<Option<IMFActivate>> = (0..count as usize).map(|n| list.add(n).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        found.into_iter().flatten().next().map(|first| first.ActivateObject()).transpose()
    }
}

fn video_type(format: &GUID, config: &EncoderConfig) -> Result<IMFMediaType> {
    // SAFETY: plain calls with live objects.
    unsafe {
        let video = MFCreateMediaType()?;
        video.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        video.SetGUID(&MF_MT_SUBTYPE, format)?;
        video.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.width, config.height))?;
        video.SetUINT64(&MF_MT_FRAME_RATE, pair(config.fps, 1))?;
        video.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        video.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // What the converter makes, for the stream to say so.
        video.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
        video.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(video)
    }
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

fn read(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: the buffer has this many bytes while it is locked.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut size) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut size))?;
        let copy = std::slice::from_raw_parts(data, size as usize).to_vec();
        buffer.Unlock()?;
        Ok(copy)
    }
}

/// Fetches packets on a thread of its own, as soon as they are ready.
struct Output {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    packets: OnPacket,
}

// SAFETY: hardware encoders may be used from any thread, and are made for one that
// gives and one that takes.
unsafe impl Send for Output {}

impl Output {
    /// Until the encoder has nothing left, or is shut down.
    fn run(self, room: Sender<()>) {
        // SAFETY: live objects.
        while let Ok(event) = unsafe { self.events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            // SAFETY: as above.
            let kind = unsafe { event.GetType() }.map_or(0, |t| t as i32);
            if kind == METransformNeedInput.0 {
                let _ = room.send(());
            } else if kind == METransformHaveOutput.0 {
                if let Err(e) = self.fetch() {
                    eprintln!("video encode: {}", text(e));
                }
            } else if kind == METransformDrainComplete.0 {
                return;
            } else if kind == MEError.0 {
                // Without `room`, the next picture reports it.
                return;
            }
        }
    }

    fn fetch(&self) -> Result<()> {
        let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
        let mut status = 0;
        // SAFETY: the encoder brings its own samples; what it leaves in the
        // structure is ours.
        let (result, sample) = unsafe {
            let result = self.transform.ProcessOutput(0, &mut output, &mut status);
            let [mut output] = output;
            ManuallyDrop::drop(&mut output.pEvents);
            (result, ManuallyDrop::take(&mut output.pSample))
        };
        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: plain calls with live objects.
                return unsafe { self.transform.SetOutputType(0, &self.transform.GetOutputAvailableType(0, 0)?, 0) };
            }
            Err(e) => return Err(e),
        }
        let sample = some(sample)?;
        // SAFETY: live objects.
        let (data, time) = unsafe { (read(&sample)?, sample.GetSampleTime()?) };
        let has = |kind| nals(&data).any(|nal| nal_type(nal) == kind);
        let keyframe = has(NAL_IDR);
        let time = from_system(time);
        if keyframe && !has(NAL_SPS) {
            // Some encoders leave the parameter sets to the container.
            (self.packets)(time, true, &[self.parameter_sets()?, data].concat());
        } else {
            (self.packets)(time, keyframe, &data);
        }
        Ok(())
    }

    fn parameter_sets(&self) -> Result<Vec<u8>> {
        // SAFETY: the buffer has the size that was asked for.
        unsafe {
            let format = self.transform.GetOutputCurrentType(0)?;
            let mut sets = vec![0; format.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
            format.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sets, None)?;
            Ok(sets)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_survive_the_other_clock() {
        for time in (0..200_000).chain([90_000 * 3600 * 24 + 1]) {
            assert_eq!(from_system(to_system(time)), time);
        }
    }
}

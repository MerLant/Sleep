//! OpenH264 fallback. Works everywhere; realistic up to about 1080p30.

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder as H264Encoder, EncoderConfig as H264Config, FrameRate, FrameType, RateControlMode, UsageType,
};
use openh264::formats::{YUVBuffer, YUVSource};

use crate::{BgraFrame, EncoderConfig, Frame, Packet, VideoError};

fn codec(e: openh264::Error) -> VideoError {
    VideoError::Codec(e.to_string())
}

pub struct Encoder {
    inner: H264Encoder,
    config: EncoderConfig,
    on_packet: Box<dyn FnMut(Packet) + Send>,
}

fn open(config: &EncoderConfig) -> Result<H264Encoder, VideoError> {
    let settings = H264Config::new()
        .bitrate(BitRate::from_bps(config.bitrate))
        .max_frame_rate(FrameRate::from_hz(config.fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime);
    H264Encoder::with_api_config(OpenH264API::from_source(), settings).map_err(codec)
}

impl Encoder {
    pub fn new(config: EncoderConfig, on_packet: impl FnMut(Packet) + Send + 'static) -> Result<Self, VideoError> {
        Ok(Self { inner: open(&config)?, config, on_packet: Box::new(on_packet) })
    }

    /// Reopens the encoder, so the next frame is a keyframe. Callers should
    /// change the rate in noticeable steps only.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        let config = EncoderConfig { bitrate, ..self.config };
        if let Ok(inner) = open(&config) {
            self.inner = inner;
            self.config = config;
        }
    }

    pub fn encode(&mut self, frame: impl Into<Frame>, time: u64, keyframe: bool) -> Result<(), VideoError> {
        let frame = match frame.into() {
            Frame::Bgra(frame) => frame,
            #[cfg(target_os = "macos")]
            Frame::Native(_) => return Err(VideoError::BadFrame("not in memory")),
        };
        frame.check()?;
        let yuv = to_i420(&frame, self.config.width as usize, self.config.height as usize);
        if keyframe {
            self.inner.force_intra_frame();
        }
        let stream = self.inner.encode(&yuv).map_err(codec)?;
        let data = stream.to_vec();
        // Rate control may skip a frame entirely.
        if !data.is_empty() {
            let keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
            (self.on_packet)(Packet { time, keyframe, data: data.into() });
        }
        Ok(())
    }
}

/// Bilinear scaling and BT.601 limited-range conversion in one pass.
fn to_i420(f: &BgraFrame, width: usize, height: usize) -> YUVBuffer {
    let (sw, sh, stride) = (f.width as usize, f.height as usize, f.stride as usize);
    // 16.16 fixed-point source position of each destination pixel centre.
    let data = (*f.data).as_ref();
    let map = |d: usize, dst: usize, src: usize| -> (usize, usize, u32) {
        let pos = (((2 * d + 1) * src * 32768) / dst).saturating_sub(32768);
        let i = (pos >> 16).min(src - 1);
        (i, (i + 1).min(src - 1), ((pos >> 8) & 0xff) as u32)
    };
    let columns: Vec<_> = (0..width).map(|x| map(x, width, sw)).collect();
    let mut out = vec![0u8; width * height * 3 / 2];
    let (luma, chroma) = out.split_at_mut(width * height);
    let (cb, cr) = chroma.split_at_mut(width * height / 4);
    let mut row = vec![[0i32; 3]; width];
    for y in 0..height {
        let (y0, y1, fy) = map(y, height, sh);
        let (r0, r1) = (&data[y0 * stride..], &data[y1 * stride..]);
        for (px, &(x0, x1, fx)) in row.iter_mut().zip(&columns) {
            for (c, v) in px.iter_mut().enumerate() {
                let lerp = |r: &[u8]| u32::from(r[x0 * 4 + c]) * (256 - fx) + u32::from(r[x1 * 4 + c]) * fx;
                *v = ((lerp(r0) * (256 - fy) + lerp(r1) * fy) >> 16) as i32;
            }
        }
        for (l, [b, g, r]) in luma[y * width..].iter_mut().zip(&row) {
            *l = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
        }
        if y % 2 == 0 {
            for (x, pair) in row.as_chunks::<2>().0.iter().enumerate() {
                let [b, g, r] = [0, 1, 2].map(|c| (pair[0][c] + pair[1][c]) / 2);
                let i = y / 2 * (width / 2) + x;
                cb[i] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
                cr[i] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
            }
        }
    }
    YUVBuffer::from_vec(out, width, height)
}

/// A decoded picture in CPU memory.
#[derive(Clone)]
pub struct Picture {
    width: u32,
    height: u32,
    /// Tightly packed BGRA, the layout GPUI images use.
    pub bgra: std::sync::Arc<Vec<u8>>,
}

impl Picture {
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    #[cfg(test)]
    pub fn rgb_at(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.bgra[i + 2], self.bgra[i + 1], self.bgra[i]]
    }
}

pub struct Decoder {
    inner: Option<openh264::decoder::Decoder>,
    on_picture: Box<dyn FnMut(Picture) + Send>,
}

impl Decoder {
    pub fn new(on_picture: impl FnMut(Picture) + Send + 'static) -> Self {
        Self { inner: None, on_picture: Box::new(on_picture) }
    }

    pub fn decode(&mut self, data: &[u8], _time: u64) -> Result<(), VideoError> {
        let decoder = match &mut self.inner {
            Some(d) => d,
            slot => slot.insert(openh264::decoder::Decoder::new().map_err(codec)?),
        };
        let Some(yuv) = decoder.decode(data).map_err(codec)? else { return Ok(()) };
        let (width, height) = yuv.dimensions();
        let mut pixels = vec![0; width * height * 4];
        yuv.write_rgba8(&mut pixels);
        for p in pixels.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        (self.on_picture)(Picture { width: width as u32, height: height as u32, bgra: pixels.into() });
        Ok(())
    }
}

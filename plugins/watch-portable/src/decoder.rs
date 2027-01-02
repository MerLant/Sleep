//! The decoder of OpenH264, on the CPU.

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use sleep_watch_common::watching::{self, Pictures};

/// Leaves drawing to the client.
pub struct Viewer {
    inner: Decoder,
    pictures: Pictures,
}

impl Viewer {
    pub fn new(pictures: Pictures) -> Result<Self, String> {
        Ok(Self { inner: Decoder::new().map_err(|e| e.to_string())?, pictures })
    }
}

impl watching::Viewer for Viewer {
    fn decode(&mut self, data: &[u8], _time: u64) -> Result<(), String> {
        let Some(yuv) = self.inner.decode(data).map_err(|e| e.to_string())? else { return Ok(()) };
        let (width, height) = yuv.dimensions();
        let mut pixels = vec![0; width * height * 4];
        yuv.write_rgba8(&mut pixels);
        for p in pixels.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        self.pictures.send(width as u32, height as u32, width as u32 * 4, &pixels);
        Ok(())
    }
}

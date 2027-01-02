//! Small pictures of screens and windows, for the user to choose from. They are
//! captured like what is shown, but only one frame of each.

use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use sleep_plugin::ui::Image;
use sleep_video_common::capture::PREVIEW;
use sleep_video_common::encoding::fit;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureSession};
use windows::Win32::Graphics::Direct3D11::{D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::core::{Interface, Result};

use crate::capture::{FORMAT, Target, device};
use crate::encoder::Captured;
use crate::gpu::{Colours, Converter, Gpu, Usage};

/// Captures that run at once: each needs memory of the card for a whole screen.
const AT_ONCE: usize = 8;
/// The first frame comes at once, even if nothing moves.
const PATIENCE: Duration = Duration::from_secs(2);

/// A capture that waits for its first frame.
struct Shot {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    /// Of the textures.
    size: (u32, u32),
}

impl Drop for Shot {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Shot {
    /// `arrived` gets the number when the frame is there.
    fn start(gpu: &Gpu, target: Target, number: usize, arrived: Sender<usize>) -> Result<Self> {
        let item = target.item()?;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device(gpu)?, FORMAT, 1, size)?;
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let _ = arrived.send(number);
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        let shot = Self { session, pool, size: (size.Width.max(1) as u32, size.Height.max(1) as u32) };
        // Older systems cannot do without the frame or the cursor.
        let _ = shot.session.SetIsBorderRequired(false);
        let _ = shot.session.SetIsCursorCaptureEnabled(false);
        shot.session.StartCapture()?;
        Ok(shot)
    }

    fn picture(&self, gpu: &Gpu) -> Result<Image> {
        let frame = Captured(self.pool.TryGetNextFrame()?);
        let access: IDirect3DDxgiInterfaceAccess = frame.0.Surface()?.cast()?;
        // SAFETY: a live object that has such an interface.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        shrink(gpu, &texture, self.size)
    }
}

/// A small copy in memory.
pub fn shrink(gpu: &Gpu, texture: &ID3D11Texture2D, size: (u32, u32)) -> Result<Image> {
    let small = fit(size.0, size.1, PREVIEW.0, PREVIEW.1);
    let bgra = |usage| gpu.texture(small, DXGI_FORMAT_B8G8R8A8_UNORM, usage, None);
    let (target, memory) = (bgra(Usage::Target)?, bgra(Usage::Read)?);
    Converter::new(gpu, size, small, (Colours::Rgb, Colours::Rgb))?.convert(texture, 0, size, &target, 0, None)?;
    let (row, height) = (small.0 as usize * 4, small.1 as usize);
    // SAFETY: the memory has `height` rows while it is mapped.
    let mut data: Vec<u8> = unsafe {
        gpu.context.CopyResource(&memory, &target);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context.Map(&memory, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let stride = mapped.RowPitch as usize;
        let rows = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * height);
        let data = rows.chunks(stride).flat_map(|r| &r[..row]).copied().collect();
        gpu.context.Unmap(&memory, 0);
        data
    };
    data.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
    Ok(Image::Pixels { width: small.0, height: small.1, data: data.into() })
}

/// Sends a picture of each, with its place in the list. Leaves out what the system does
/// not let us see.
pub fn take(targets: Vec<Target>, to: &Sender<(usize, Image)>) -> Result<()> {
    let gpu = Gpu::open()?;
    let (tx, arrived) = channel();
    let mut waiting = targets.into_iter().enumerate();
    let mut shots: Vec<(usize, Shot)> = vec![];
    loop {
        while shots.len() < AT_ONCE
            && let Some((i, target)) = waiting.next()
        {
            shots.extend(Shot::start(&gpu, target, i, tx.clone()).ok().map(|shot| (i, shot)));
        }
        if shots.is_empty() {
            return Ok(());
        }
        let Ok(number) = arrived.recv_timeout(PATIENCE) else { return Ok(()) };
        // A second frame of one that is done.
        let Some(place) = shots.iter().position(|(i, _)| *i == number) else { continue };
        let (_, shot) = shots.swap_remove(place);
        if let Ok(picture) = shot.picture(&gpu)
            && to.send((number, picture)).is_err()
        {
            return Ok(());
        }
    }
}

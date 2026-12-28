//! # Encoder abstraction and selection
//!
//! ## Responsibility
//! Defines the one trait every H.264 backend implements and chooses the backend:
//! hardware MFT first; the software fallback only when no hardware encoder works and
//! the caller allowed it.
//!
//! ## Scope Boundaries
//! - Selection policy only; the backends live in `hardware.rs` and `software.rs`.
//!
//! ## Dependencies
//! `desk-error`, `hardware`, `software` (feature `software-fallback`).

use crate::hardware::HardwareEncoder;
use crate::settings::{EncodedUnit, EncoderSettings};
use desk_error::{DeskError, DeskResult};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

/// A GPU-texture-in, Annex-B-out H.264 encoder.
pub trait VideoEncoder {
    /// Human readable backend name (MFT friendly name or `openh264`).
    fn name(&self) -> &str;

    /// Encodes one BGRA texture. `ts_us` is returned unchanged on the produced unit.
    /// Output may lag by zero or more frames; an empty vector is normal.
    fn encode(
        &mut self,
        frame: &ID3D11Texture2D,
        ts_us: u64,
        force_keyframe: bool,
    ) -> DeskResult<Vec<EncodedUnit>>;

    /// Changes the target bitrate of the running stream (no new keyframe or configuration).
    fn set_bitrate(&mut self, bitrate_bps: u32) -> DeskResult<()>;
}

/// Creates the best available encoder for the GPU that owns `device`.
pub fn create_encoder(
    device: &ID3D11Device,
    adapter_luid: u64,
    vendor_id: u32,
    settings: EncoderSettings,
    allow_software: bool,
) -> DeskResult<Box<dyn VideoEncoder>> {
    match HardwareEncoder::new(device, adapter_luid, vendor_id, settings) {
        Ok(encoder) => Ok(Box::new(encoder)),
        Err(hardware_error) => software_fallback(device, settings, allow_software, hardware_error),
    }
}

#[cfg(feature = "software-fallback")]
fn software_fallback(
    device: &ID3D11Device,
    settings: EncoderSettings,
    allow_software: bool,
    hardware_error: DeskError,
) -> DeskResult<Box<dyn VideoEncoder>> {
    if !allow_software {
        return Err(hardware_error);
    }
    tracing::warn!(error = %hardware_error, "no hardware encoder, using software H.264");
    Ok(Box::new(crate::software::SoftwareEncoder::new(
        device, settings,
    )?))
}

#[cfg(not(feature = "software-fallback"))]
fn software_fallback(
    _device: &ID3D11Device,
    _settings: EncoderSettings,
    allow_software: bool,
    hardware_error: DeskError,
) -> DeskResult<Box<dyn VideoEncoder>> {
    if allow_software {
        tracing::warn!("software fallback requested but the `software-fallback` feature is off");
    }
    Err(hardware_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaler::create_target_texture;
    use desk_capture::{Capturer, MonitorSelector, WinContext};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    const SIZE: (u32, u32) = (1280, 720);
    const FPS: u32 = 30;

    /// Busy pictures (random 8x8 blocks) that need far more than a low target, yet can still be
    /// squeezed into it. Pure per-pixel noise cannot: the encoder has a quality floor.
    fn busy_frames(device: &ID3D11Device) -> DeskResult<Vec<ID3D11Texture2D>> {
        // SAFETY: immediate context of a live device.
        let context = unsafe { device.GetImmediateContext() }
            .context(DeskError::Codec, "GetImmediateContext")?;
        let (width, height) = (SIZE.0 as usize, SIZE.1 as usize);
        let mut seed = 0x2545_f491_u32;
        let mut pixels = vec![0u8; width * height * 4];
        (0..8)
            .map(|_| {
                let blocks: Vec<u8> = (0..width / 8 * height / 8)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        (seed >> 24) as u8
                    })
                    .collect();
                for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                    pixel.fill(blocks[i / width / 8 * (width / 8) + i % width / 8]);
                }
                let texture = create_target_texture(device, SIZE, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                // SAFETY: the buffer covers the whole texture at the given row pitch.
                unsafe {
                    context.UpdateSubresource(
                        &texture,
                        0,
                        None,
                        pixels.as_ptr().cast(),
                        SIZE.0 * 4,
                        0,
                    );
                }
                Ok(texture)
            })
            .collect()
    }

    /// Mbit/s produced over `count` frames, paced like the live stream.
    fn mbit(
        encoder: &mut dyn VideoEncoder,
        frames: &[ID3D11Texture2D],
        next: &mut u64,
        count: u64,
    ) -> DeskResult<f64> {
        let mut bytes = 0usize;
        for _ in 0..count {
            let frame = &frames[(*next % frames.len() as u64) as usize];
            let ts_us = *next * 1_000_000 / u64::from(FPS);
            for unit in encoder.encode(frame, ts_us, *next == 0)? {
                bytes += unit.data.len();
            }
            *next += 1;
            std::thread::sleep(std::time::Duration::from_millis(u64::from(1000 / FPS)));
        }
        Ok(bytes as f64 * 8.0 * f64::from(FPS) / count as f64 / 1e6)
    }

    fn follows_the_bitrate(
        encoder: &mut dyn VideoEncoder,
        device: &ID3D11Device,
    ) -> DeskResult<()> {
        let frames = busy_frames(device)?;
        let mut next = 0;
        mbit(encoder, &frames, &mut next, 30)?;
        let full = mbit(encoder, &frames, &mut next, 60)?;
        encoder.set_bitrate(1_500_000)?;
        mbit(encoder, &frames, &mut next, 30)?;
        let low = mbit(encoder, &frames, &mut next, 60)?;
        encoder.set_bitrate(8_000_000)?;
        mbit(encoder, &frames, &mut next, 30)?;
        let again = mbit(encoder, &frames, &mut next, 60)?;
        tracing::warn!(
            encoder = encoder.name(),
            full,
            low,
            again,
            "bitrate check, Mbit/s"
        );
        assert!(low < full * 0.5, "not lowered: {full:.2} -> {low:.2}");
        assert!(again > low * 1.5, "not raised: {low:.2} -> {again:.2}");
        Ok(())
    }

    /// Needs an interactive desktop, so it only runs with `--ignored`.
    #[test]
    #[ignore = "requires an interactive desktop and a hardware encoder"]
    fn hardware_bitrate_changes_while_running() -> DeskResult<()> {
        let _log = desk_logger::init(&desk_logger::LoggerConfig::default())?;
        let capturer = Capturer::new(MonitorSelector::Primary)?;
        let monitor = capturer.monitor();
        let mut settings = EncoderSettings::for_size(SIZE.0, SIZE.1, FPS);
        settings.bitrate_bps = 8_000_000;
        let mut encoder = HardwareEncoder::new(
            capturer.device(),
            monitor.adapter_luid,
            monitor.vendor_id,
            settings,
        )?;
        follows_the_bitrate(&mut encoder, capturer.device())
    }

    #[cfg(feature = "software-fallback")]
    #[test]
    #[ignore = "requires an interactive desktop session"]
    fn software_bitrate_changes_while_running() -> DeskResult<()> {
        let capturer = Capturer::new(MonitorSelector::Primary)?;
        let mut settings = EncoderSettings::for_size(SIZE.0, SIZE.1, FPS);
        settings.bitrate_bps = 8_000_000;
        let mut encoder = crate::software::SoftwareEncoder::new(capturer.device(), settings)?;
        follows_the_bitrate(&mut encoder, capturer.device())
    }
}

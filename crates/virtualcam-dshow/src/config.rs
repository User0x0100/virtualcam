//! Camera configuration read from the manager's registry records.

use virtualcam_protocol::registry::{BACKEND_DIRECTSHOW, CAMERAS_KEY, HISTORY_KEY, MAX_FRAME_RATES, MAX_PIXEL_FORMATS, decode_frame_rates, decode_pixel_formats, values};
use virtualcam_protocol::{CameraId, FrameRate, PixelFormat, VideoFormat, WireVideoFormat};

use crate::win::{Hive, reg_binary, reg_string, reg_u32};

/// Format advertised when neither a producer, history, nor a default exists.
pub(crate) const FALLBACK_FORMAT: VideoFormat = VideoFormat::new(PixelFormat::Nv12, 640, 480, FrameRate::fps(30));

#[derive(Clone, Debug)]
pub(crate) struct CameraConfig {
    pub(crate) id: CameraId,
    pub(crate) name: String,
    pub(crate) default_format: Option<VideoFormat>,
    /// Registered pixel formats offered beside the current one; empty for
    /// cameras registered before multi-format support.
    pub(crate) pixel_formats: Vec<PixelFormat>,
    /// Registered frame rates offered beside the current one; empty for
    /// cameras registered before multi-rate support.
    pub(crate) frame_rates: Vec<FrameRate>,
}

fn decode_format(bytes: Option<Vec<u8>>) -> Option<VideoFormat> {
    let format = WireVideoFormat::from_bytes(&bytes?).ok()?.decode().ok()?;
    format.validate().ok().map(|_| format)
}

impl CameraConfig {
    /// Loads a DirectShow camera record (per-user first, then machine-wide).
    pub(crate) fn load(id: CameraId) -> Option<Self> {
        if id.is_nil() {
            return None;
        }
        let key = format!("{CAMERAS_KEY}\\{id}");
        [Hive::CurrentUser, Hive::LocalMachine].into_iter().find_map(|hive| {
            (reg_u32(hive, &key, values::BACKEND)? == BACKEND_DIRECTSHOW).then(|| Self {
                id,
                name: reg_string(hive, &key, values::NAME).unwrap_or_else(|| "VirtualCam".to_owned()),
                default_format: decode_format(reg_binary(hive, &key, values::FORMAT, WireVideoFormat::SIZE)),
                pixel_formats: reg_binary(hive, &key, values::PIXEL_FORMATS, MAX_PIXEL_FORMATS * 4).map(|bytes| decode_pixel_formats(&bytes)).unwrap_or_default(),
                frame_rates: reg_binary(hive, &key, values::FRAME_RATES, MAX_FRAME_RATES * 8).map(|bytes| decode_frame_rates(&bytes)).unwrap_or_default(),
            })
        })
    }

    /// Idle advertised format: the registered default (an explicit choice),
    /// else this user's last published format, else NV12 640x480@30.
    pub(crate) fn idle_format(&self) -> VideoFormat {
        self.default_format
            .or_else(|| decode_format(reg_binary(Hive::CurrentUser, &format!("{HISTORY_KEY}\\{}", self.id), values::LAST_FORMAT, WireVideoFormat::SIZE)))
            .unwrap_or(FALLBACK_FORMAT)
    }

    /// Formats offered around `base` (the current format), all at its size:
    /// each pixel format (`base`'s first, then `fallback`'s if given, then the
    /// registered ones) at each frame rate (`base`'s first, then `fallback`'s
    /// if given, then the registered ones), so `base` leads while an explicit
    /// `SetFormat` still lets callers switch back to the underlying format.
    pub(crate) fn offered(&self, base: VideoFormat, fallback: Option<VideoFormat>) -> Vec<VideoFormat> {
        let mut rates = vec![base.frame_rate];
        let mut push_rate = |rate: FrameRate| {
            let interval = rate.interval_100ns();
            if !rates.iter().any(|existing| existing.interval_100ns() == interval) {
                rates.push(rate);
            }
        };
        if let Some(fallback) = fallback {
            push_rate(fallback.frame_rate);
        }
        for rate in &self.frame_rates {
            push_rate(*rate);
        }
        let mut pixels = vec![base.pixel_format];
        if let Some(fallback) = fallback
            && !pixels.contains(&fallback.pixel_format)
        {
            pixels.push(fallback.pixel_format);
        }
        for pixel in &self.pixel_formats {
            if !pixels.contains(pixel) {
                pixels.push(*pixel);
            }
        }
        pixels
            .into_iter()
            .flat_map(|pixel| {
                rates.iter().map(move |rate| {
                    let color = if pixel == base.pixel_format { base.color } else { crate::media_type::inherited_color(pixel, base.height, &base) };
                    VideoFormat::new(pixel, base.width, base.height, *rate).with_color(color)
                })
            })
            .filter(|format| format.validate().is_ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use virtualcam_protocol::ColorSpace;

    use super::*;

    #[test]
    fn offered_formats_preserve_yuv_colorimetry_and_keep_rgb_srgb() {
        let config = CameraConfig {
            id: CameraId::from_u128(0),
            name: "Test".into(),
            default_format: None,
            pixel_formats: vec![PixelFormat::Yuy2, PixelFormat::I420, PixelFormat::P010, PixelFormat::Rgb24, PixelFormat::Bgra32],
            frame_rates: vec![FrameRate::fps(60)],
        };
        let base = VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(30)).with_color(ColorSpace::BT709_FULL);
        let offered = config.offered(base, None);
        let color_of = |pixel| offered.iter().find(|f| f.pixel_format == pixel).expect("offered").color;
        assert_eq!(color_of(PixelFormat::Nv12), ColorSpace::BT709_FULL);
        assert_eq!(color_of(PixelFormat::Yuy2), ColorSpace::BT709_FULL);
        assert_eq!(color_of(PixelFormat::I420), ColorSpace::BT709_FULL);
        assert_eq!(color_of(PixelFormat::P010), ColorSpace::BT2020);
        assert_eq!(color_of(PixelFormat::Rgb24), ColorSpace::SRGB);
        assert_eq!(color_of(PixelFormat::Bgra32), ColorSpace::SRGB);
    }
}

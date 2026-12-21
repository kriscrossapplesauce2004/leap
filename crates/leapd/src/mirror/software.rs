//! The software path: pixels to I420 on the CPU, then OpenH264.

use anyhow::{Context, Result};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode,
    UsageType,
};
use openh264::formats::YUVBuffer;

use super::Transform;

pub struct SoftwareEncoder {
    encoder: Encoder,
    pub width: u32,
    pub height: u32,
}

impl SoftwareEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .profile(Profile::Baseline)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            // Never skip: a skipped frame would leave the viewer on a stale
            // picture until something changes again.
            .adaptive_quantization(false)
            .background_detection(false)
            .skip_frames(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 4))
            .num_threads(2);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("OpenH264 encoder")?;
        Ok(Self {
            encoder,
            width,
            height,
        })
    }

    /// Makes the next frame an IDR.
    pub fn force_key_frame(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// Encodes one I420 picture of this encoder's size.
    pub fn encode(&mut self, yuv: Vec<u8>) -> Result<Vec<u8>> {
        let picture = YUVBuffer::from_vec(yuv, self.width as usize, self.height as usize);
        let stream = self.encoder.encode(&picture)?;
        Ok(stream.to_vec())
    }
}

/// Where native pixels live in memory.
#[derive(Debug, Clone, Copy)]
pub enum PixelOrder {
    /// wl_shm XRGB8888/ARGB8888: bytes B, G, R, X.
    Bgrx,
    /// GL read-back: bytes R, G, B, A.
    Rgbx,
}

/// A converter from native pixels (any transform, scale) to upright I420.
/// Sampling offsets are worked out once per size, so a frame costs one pass
/// of table lookups.
pub struct Converter {
    out_width: usize,
    out_height: usize,
    order: PixelOrder,
    /// Byte offsets of each output column's two sample columns, and each
    /// output row's two sample rows; a sample is `columns[x] + rows[y]`.
    columns: [Vec<isize>; 2],
    rows: [Vec<isize>; 2],
}

impl Converter {
    /// `native` is the buffer's size and stride in its own axes; `y_invert`
    /// when its rows are bottom-up.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        native_width: u32,
        native_height: u32,
        stride: u32,
        transform: Transform,
        y_invert: bool,
        order: PixelOrder,
        out_width: u32,
        out_height: u32,
    ) -> Self {
        let (nw, nh) = (native_width as f64, native_height as f64);
        let (ow, oh) = (out_width as usize, out_height as usize);
        let stride = stride as isize;
        // The native position of a logical point, as (column, row).
        let native = |u: f64, v: f64| -> (f64, f64) {
            let (x, y) = transform.logical_to_native(u, v);
            let row = if y_invert { 1.0 - y } else { y };
            (
                (x * nw).clamp(0.0, nw - 1.0),
                (row * nh).clamp(0.0, nh - 1.0),
            )
        };
        // The map is affine and axis-aligned, so a point's native position
        // is the sum of a column term and a row term.
        let (x0, y0) = native(0.0, 0.0);
        let offset = |(x, y): (f64, f64)| (y.floor() as isize) * stride + (x.floor() as isize) * 4;
        let base = offset((x0, y0));
        let mut columns = [Vec::with_capacity(ow), Vec::with_capacity(ow)];
        let mut rows = [Vec::with_capacity(oh), Vec::with_capacity(oh)];
        for (tap, fraction) in [0.25, 0.75].into_iter().enumerate() {
            for x in 0..ow {
                let u = (x as f64 + fraction) / ow as f64;
                let (nx, ny) = native(u, 0.0);
                columns[tap].push(offset((nx, ny)) - base);
            }
            for y in 0..oh {
                let v = (y as f64 + fraction) / oh as f64;
                let (nx, ny) = native(0.0, v);
                rows[tap].push(offset((nx, ny)));
            }
        }
        Self {
            out_width: ow,
            out_height: oh,
            order,
            columns,
            rows,
        }
    }

    /// Converts `pixels` into a new I420 buffer.
    pub fn convert(&self, pixels: &[u8]) -> Vec<u8> {
        let (w, h) = (self.out_width, self.out_height);
        let mut yuv = vec![0u8; w * h * 3 / 2];
        let (luma, chroma) = yuv.split_at_mut(w * h);
        let (u_plane, v_plane) = chroma.split_at_mut(w * h / 4);
        let (r_at, b_at) = match self.order {
            PixelOrder::Bgrx => (2, 0),
            PixelOrder::Rgbx => (0, 2),
        };
        let last = pixels.len().saturating_sub(4) as isize;
        let sample = |offset: isize| -> (i32, i32, i32) {
            let i = offset.clamp(0, last) as usize;
            (
                pixels[i + r_at] as i32,
                pixels[i + 1] as i32,
                pixels[i + b_at] as i32,
            )
        };
        // BT.709 limited range, as the GPU path and the hardware encoder use.
        for y2 in 0..h / 2 {
            for x2 in 0..w / 2 {
                let (mut rs, mut gs, mut bs) = (0, 0, 0);
                for dy in 0..2 {
                    let y = y2 * 2 + dy;
                    for dx in 0..2 {
                        let x = x2 * 2 + dx;
                        // Two taps per axis: a 2x2 box under each output pixel.
                        let (mut r, mut g, mut b) = (0, 0, 0);
                        for ty in 0..2 {
                            for tx in 0..2 {
                                let (sr, sg, sb) =
                                    sample(self.columns[tx][x] + self.rows[ty][y]);
                                r += sr;
                                g += sg;
                                b += sb;
                            }
                        }
                        let (r, g, b) = (r / 4, g / 4, b / 4);
                        luma[y * w + x] = (16 + ((47 * r + 157 * g + 16 * b) >> 8)) as u8;
                        rs += r;
                        gs += g;
                        bs += b;
                    }
                }
                let (r, g, b) = (rs / 4, gs / 4, bs / 4);
                let i = y2 * (w / 2) + x2;
                u_plane[i] = (128 + ((-26 * r - 87 * g + 112 * b) >> 8)).clamp(0, 255) as u8;
                v_plane[i] = (128 + ((112 * r - 102 * g - 10 * b) >> 8)).clamp(0, 255) as u8;
            }
        }
        yuv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x2 native BGRX image, left half red, right half blue.
    fn image() -> Vec<u8> {
        let mut pixels = Vec::new();
        for _row in 0..2 {
            for column in 0..4 {
                if column < 2 {
                    pixels.extend([0, 0, 255, 0]);
                } else {
                    pixels.extend([255, 0, 0, 0]);
                }
            }
        }
        pixels
    }

    fn v_at(yuv: &[u8], w: usize, h: usize, x2: usize, y2: usize) -> u8 {
        yuv[w * h + w * h / 4 + y2 * (w / 2) + x2]
    }

    #[test]
    fn normal_keeps_red_left() {
        let converter = Converter::new(4, 2, 16, Transform::Normal, false, PixelOrder::Bgrx, 4, 2);
        let yuv = converter.convert(&image());
        // V is high for red, low for blue.
        assert!(v_at(&yuv, 4, 2, 0, 0) > 200);
        assert!(v_at(&yuv, 4, 2, 1, 0) < 128);
    }

    #[test]
    fn rotation_turns_the_picture_upright() {
        // A panel rotated 90: the 4x2 native image shows as 2x4. Logical
        // (u, v) samples native logical_to_native(u, v) = (v, 1 - u): the top
        // of the picture is native column 0 (red).
        let converter =
            Converter::new(4, 2, 16, Transform::Rotate90, false, PixelOrder::Bgrx, 2, 4);
        let yuv = converter.convert(&image());
        assert!(v_at(&yuv, 2, 4, 0, 0) > 200, "top is red");
        assert!(v_at(&yuv, 2, 4, 0, 1) < 128, "bottom is blue");
    }
}

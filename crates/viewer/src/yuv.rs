//! I420 (BT.709, limited range, what leapd encodes) to the BGRA GPUI paints.
//!
//! openh264's own converter assumes BT.601, which tints a 709 stream. Fixed
//! point, rows split across threads: a 1080x2400 frame is 2.6 Mpx and has to
//! be done in a few milliseconds.

use std::thread;

pub struct Planes<'a> {
    pub width: usize,
    pub height: usize,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

// Y' = 1.164(Y-16); R = Y' + 1.793 V'; G = Y' - 0.213 U' - 0.533 V'; B = Y' + 2.112 U'
// in 16.16 fixed point.
const KY: i32 = 76309;
const KRV: i32 = 117489;
const KGU: i32 = 13954;
const KGV: i32 = 34925;
const KBU: i32 = 138438;

#[inline(always)]
fn clamp(value: i32) -> u8 {
    (value >> 16).clamp(0, 255) as u8
}

fn rows(planes: &Planes, first: usize, out: &mut [u8]) {
    let width = planes.width;
    for (index, line) in out.chunks_exact_mut(width * 4).enumerate() {
        let row = first + index;
        let y_row = &planes.y[row * planes.y_stride..][..width];
        let u_row = &planes.u[(row / 2) * planes.uv_stride..][..width.div_ceil(2)];
        let v_row = &planes.v[(row / 2) * planes.uv_stride..][..width.div_ceil(2)];
        for (column, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let y = (y_row[column] as i32 - 16) * KY;
            let u = u_row[column / 2] as i32 - 128;
            let v = v_row[column / 2] as i32 - 128;
            pixel[0] = clamp(y + KBU * u + 32768);
            pixel[1] = clamp(y - KGU * u - KGV * v + 32768);
            pixel[2] = clamp(y + KRV * v + 32768);
            pixel[3] = 255;
        }
    }
}

/// Writes `planes` into `out` (width*height*4 bytes, BGRA).
pub fn to_bgra(planes: &Planes, out: &mut [u8]) {
    let line = planes.width * 4;
    assert_eq!(out.len(), line * planes.height);
    let threads = thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(4);
    // Whole row pairs per thread, so no chroma row straddles two of them.
    let per = (planes.height.div_ceil(threads) + 1) & !1;
    if threads == 1 || per == 0 {
        rows(planes, 0, out);
        return;
    }
    thread::scope(|scope| {
        for (index, chunk) in out.chunks_mut(per * line).enumerate() {
            scope.spawn(move || rows(planes, index * per, chunk));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(y: u8, u: u8, v: u8) -> [u8; 4] {
        let planes = Planes {
            width: 2,
            height: 2,
            y: &[y; 4],
            u: &[u],
            v: &[v],
            y_stride: 2,
            uv_stride: 1,
        };
        let mut out = [0; 16];
        to_bgra(&planes, &mut out);
        [out[0], out[1], out[2], out[3]]
    }

    #[test]
    fn primaries() {
        assert_eq!(convert(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(convert(235, 128, 128), [255, 255, 255, 255]);
        // BT.709 limited red is about (63, 102, 240).
        let [b, g, r, _] = convert(63, 102, 240);
        assert!(r > 250 && g < 5 && b < 5, "{r} {g} {b}");
    }

    #[test]
    fn odd_threads_and_sizes() {
        let (width, height) = (6, 10);
        let y = vec![235; width * height];
        let uv = vec![128; 3 * 5];
        let planes = Planes {
            width,
            height,
            y: &y,
            u: &uv,
            v: &uv,
            y_stride: width,
            uv_stride: 3,
        };
        let mut out = vec![0; width * height * 4];
        to_bgra(&planes, &mut out);
        assert!(out.iter().all(|&byte| byte == 255));
    }
}

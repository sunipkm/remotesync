//! Pictures and their conversions: sizes, the cursor, colours, and H.264's
//! units.

use super::Rect;

/// The output size for an input of `width`×`height` within `max`: the
/// input's aspect kept, never enlarged, even dimensions (4:2:0 needs them).
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = f64::min(
        1.0,
        f64::min(
            f64::from(max_width.max(2)) / f64::from(width.max(1)),
            f64::from(max_height.max(2)) / f64::from(height.max(1)),
        ),
    );
    let even = |v: f64| ((v as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// H.264's units with their lengths in front (4 bytes, as VideoToolbox gives
/// them) as an Annex B stream. A length past the end ends it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn annex_b(units: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    let mut rest = units;
    while let Some((len, more)) = rest.split_first_chunk::<4>() {
        let Some((unit, more)) = more.split_at_checked(u32::from_be_bytes(*len) as usize) else {
            break;
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        rest = more;
    }
    out
}

/// The cursor's picture, where it is on the desktop.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Premultiplied ARGB, one value a pixel, rows top to bottom.
    pub argb: &'a [u32],
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
/// Draws the cursor over a BGRx picture of `rect`.
pub fn draw_cursor(bgrx: &mut [u8], rect: Rect, c: Cursor) {
    let stride = rect.width as usize * 4;
    for (row, line) in c.argb.chunks(c.width.max(1) as usize).enumerate() {
        let y = c.y + row as i32 - rect.y;
        if y < 0 || y >= rect.height as i32 || row >= c.height as usize {
            continue;
        }
        for (col, &px) in line.iter().enumerate() {
            let x = c.x + col as i32 - rect.x;
            if x < 0 || x >= rect.width as i32 {
                continue;
            }
            let a = px >> 24;
            if a == 0 {
                continue;
            }
            let at = y as usize * stride + x as usize * 4;
            let Some(dst) = bgrx.get_mut(at..at + 3) else {
                continue;
            };
            // Premultiplied: source + destination × (1 − alpha).
            for (i, d) in dst.iter_mut().enumerate() {
                let s = (px >> (8 * i as u32)) & 0xFF;
                *d = (s + u32::from(*d) * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

/// BGRx (4 bytes a pixel, no padding) as NV12 (the Y plane, then U and V
/// interleaved at half resolution), scaled to `output` by nearest pixel:
/// BT.709 colours, limited range, as encoders expect for screens.
pub fn bgrx_to_nv12(bgrx: &[u8], input: (u32, u32), output: (u32, u32)) -> Vec<u8> {
    let (iw, ih) = (input.0 as usize, input.1 as usize);
    let (ow, oh) = (
        (output.0 as usize & !1).max(2),
        (output.1 as usize & !1).max(2),
    );
    let cols: Vec<usize> = (0..ow).map(|x| x * iw / ow).collect();
    let rgb = |sx: usize, sy: usize| -> (i32, i32, i32) {
        let at = (sy * iw + sx) * 4;
        match bgrx.get(at..at + 3) {
            Some(&[b, g, r]) => (i32::from(r), i32::from(g), i32::from(b)),
            _ => (0, 0, 0),
        }
    };
    let clamp = |v: i32| v.clamp(0, 255) as u8;
    let mut out = vec![0u8; ow * oh * 3 / 2];
    let (luma, chroma) = out.split_at_mut(ow * oh);
    for (y, row) in luma.chunks_exact_mut(ow).enumerate() {
        let sy = y * ih / oh;
        for (v, &sx) in row.iter_mut().zip(&cols) {
            let (r, g, b) = rgb(sx, sy);
            *v = clamp(16 + ((47 * r + 157 * g + 16 * b + 128) >> 8));
        }
    }
    for (cy, row) in chroma.chunks_exact_mut(ow).enumerate() {
        let (sy0, sy1) = ((cy * 2) * ih / oh, (cy * 2 + 1) * ih / oh);
        let (pairs, _) = row.as_chunks_mut::<2>();
        let (col_pairs, _) = cols.as_chunks::<2>();
        for ([u, v], xs) in pairs.iter_mut().zip(col_pairs) {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for &sx in xs {
                for sy in [sy0, sy1] {
                    let (pr, pg, pb) = rgb(sx, sy);
                    (r, g, b) = (r + pr, g + pg, b + pb);
                }
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            *u = clamp(128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8));
            *v = clamp(128 + ((112 * r - 102 * g - 10 * b + 128) >> 8));
        }
    }
    out
}

/// Draws an NV12 picture (`coded` pixels, of which `shown` from the top left
/// are the picture; BT.709, limited range) into a window's memory (0RGB): as
/// large as fits, black around it, by nearest pixel.
#[cfg(feature = "viewer")]
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn nv12_into(
    nv12: &[u8],
    coded: (u32, u32),
    shown: (u32, u32),
    window: &mut [u32],
    size: (u32, u32),
) {
    let (x0, y0, w, h) = super::viewer::picture_rect(shown, size);
    let pitch = coded.0 as usize;
    let Some((luma, chroma)) = nv12.split_at_checked(pitch * coded.1 as usize) else {
        return;
    };
    // Which picture pixel a window's pixel shows.
    let source = |at: usize, from: f64, len: f64, of: u32| -> Option<usize> {
        let v = (at as f64 + 0.5 - from) / len.max(1.0) * f64::from(of);
        (v >= 0.0 && v < f64::from(of)).then_some(v as usize)
    };
    let cols: Vec<Option<usize>> = (0..size.0 as usize)
        .map(|x| source(x, x0, w, shown.0))
        .collect();
    for (y, row) in window.chunks_exact_mut(size.0.max(1) as usize).enumerate() {
        let lines = source(y, y0, h, shown.1)
            .and_then(|sy| Some((luma.get(sy * pitch..)?, chroma.get(sy / 2 * pitch..)?)));
        let Some((ys, uvs)) = lines else {
            row.fill(0);
            continue;
        };
        for (px, col) in row.iter_mut().zip(&cols) {
            *px = col
                .and_then(|sx| {
                    let uv = uvs.get(sx & !1..(sx & !1) + 2)?;
                    let (l, &[u, v]) = (*ys.get(sx)?, uv.as_array::<2>()?);
                    let (l, u, v) = (
                        298 * (i32::from(l) - 16) + 128,
                        i32::from(u) - 128,
                        i32::from(v) - 128,
                    );
                    let c = |v: i32| (v >> 8).clamp(0, 255) as u32;
                    let (r, g, b) = (c(l + 459 * v), c(l - 55 * u - 136 * v), c(l + 541 * u));
                    Some(r << 16 | g << 8 | b)
                })
                .unwrap_or(0);
        }
    }
}

/// The NAL unit types of an Annex B stream, in order.
pub fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4)
        .filter(|w| w.get(..3) == Some(&[0, 0, 1]))
        .filter_map(|w| w.get(3).map(|b| b & 0x1F))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_fitted_keeping_their_shape() {
        assert_eq!(fit(3440, 1440, 1920, 1080), (1920, 802));
        assert_eq!(fit(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720), "never enlarged");
        assert_eq!(fit(2560, 1600, 1920, 1080), (1728, 1080));
        assert_eq!(fit(2559, 1439, u32::MAX, u32::MAX), (2558, 1438), "even");
    }

    #[test]
    fn the_cursor_is_blended_where_it_is() {
        let rect = Rect {
            x: 100,
            y: 50,
            width: 4,
            height: 3,
        };
        let mut px = vec![0x40u8; 4 * 4 * 3];
        // A 2×2 cursor at (101, 51): opaque red, transparent, half-white,
        // and one off the picture's right edge.
        let argb = [0xFFFF0000, 0x00000000, 0x80808080, 0xFF00FF00];
        draw_cursor(
            &mut px,
            rect,
            Cursor {
                x: 103,
                y: 51,
                width: 2,
                height: 2,
                argb: &argb,
            },
        );
        let at = |x: usize, y: usize| &px[(y * 4 + x) * 4..(y * 4 + x) * 4 + 3];
        assert_eq!(at(3, 1), &[0x00, 0x00, 0xFF], "opaque red, as BGR");
        assert_eq!(at(3, 2), &[0x9F, 0x9F, 0x9F], "half white over grey");
        assert_eq!(at(0, 0), &[0x40, 0x40, 0x40], "untouched");
    }

    #[test]
    fn screens_become_nv12_in_bt709() {
        // 2×2: white, black, pure red, pure blue.
        let bgrx = [255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0];
        let nv12 = bgrx_to_nv12(&bgrx, (2, 2), (2, 2));
        assert_eq!(nv12.len(), 6);
        assert_eq!(
            &nv12[..4],
            &[235, 16, 63, 32],
            "luma: white, black, red, blue"
        );
        // The block's average colour: (127, 63, 127) → U and V.
        assert_eq!(&nv12[4..], &[149, 154]);
        // Scaled down: one quarter the size, still even.
        let big = vec![255u8; 8 * 4 * 4];
        let small = bgrx_to_nv12(&big, (8, 4), (4, 2));
        assert_eq!(small.len(), 4 * 2 * 3 / 2);
        assert!(small[..8].iter().all(|&y| y == 235));
    }

    #[test]
    #[cfg(feature = "viewer")]
    fn nv12_is_drawn_in_the_middle_in_its_colours() {
        // Red over blue, 4×4, decoded with a spare row of blocks below.
        let mut bgrx = [0u8, 0, 255, 0].repeat(4 * 2);
        bgrx.extend([255u8, 0, 0, 0].repeat(4 * 2));
        bgrx.extend([255u8, 255, 255, 0].repeat(4 * 2));
        let nv12 = bgrx_to_nv12(&bgrx, (4, 6), (4, 6));
        let mut window = vec![1u32; 8 * 4];
        nv12_into(&nv12, (4, 6), (4, 4), &mut window, (8, 4));
        let near = |px: u32, want: [i32; 3]| {
            let [b, g, r, _] = px.to_le_bytes();
            for (got, want) in [r, g, b].into_iter().zip(want) {
                assert!((i32::from(got) - want).abs() <= 4, "{px:06x}");
            }
        };
        for (y, colour) in [[255, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 255]]
            .into_iter()
            .enumerate()
        {
            let row = &window[y * 8..y * 8 + 8];
            assert_eq!((row[0], row[1], row[6], row[7]), (0, 0, 0, 0), "{row:x?}");
            near(row[2], colour);
            near(row[5], colour);
        }
    }

    #[test]
    fn units_with_lengths_become_annex_b() {
        let units = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x06];
        let want = [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x06];
        assert_eq!(annex_b(&units), want);
        assert_eq!(annex_b(&[0, 0, 0, 9, 0x65]), [0u8; 0], "cut short");
    }

    #[test]
    fn nal_types_are_found_after_both_start_codes() {
        let au = [0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1];
        assert_eq!(nal_types(&au).collect::<Vec<_>>(), vec![7, 8, 5]);
    }
}

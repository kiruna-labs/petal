//! Row kernels for the CPU colour conversions on the Windows share path:
//! BGRA -> I420 on the sender and I420 -> BGRA in the receiving compositor.
//!
//! The per-pixel functions in [`crate::video_color`] stay the reference. They
//! do their arithmetic in `i64`, which the compiler cannot turn into useful
//! SIMD, and the callers mixed bounds checks and 2x2 bookkeeping into the same
//! loop. The kernels here use `i32` lanes over plain row slices, so LLVM
//! vectorizes them; on x86-64 the same code is also compiled for AVX2 and
//! SSE4.1 and picked at run time, because the baseline target is only SSE2.
//!
//! Results: full-range luma, and red and blue on the way back, are identical to
//! the reference. The other channels use rounded coefficients and may differ by
//! one code value; the tests walk every 24-bit input and bound how often.

use crate::video_color::{ForwardRowCoeffs, InverseRowCoeffs};

/// Fractional bits of the forward coefficients. The largest sum is
/// `255 << 22`, about half of `i32::MAX`.
pub(crate) const FORWARD_SHIFT: u32 = 22;
/// Fractional bits of the inverse coefficients.
pub(crate) const INVERSE_SHIFT: u32 = 16;

macro_rules! dispatch {
    ($(#[$meta:meta])* $name:ident, $body:ident, ($($arg:ident: $ty:ty),* $(,)?)) => {
        $(#[$meta])*
        pub(crate) fn $name($($arg: $ty),*) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                unsafe fn avx2($($arg: $ty),*) {
                    $body($($arg),*)
                }
                #[target_feature(enable = "sse4.1")]
                unsafe fn sse41($($arg: $ty),*) {
                    $body($($arg),*)
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: the CPU feature was just checked.
                    return unsafe { avx2($($arg),*) };
                }
                if std::arch::is_x86_feature_detected!("sse4.1") {
                    // SAFETY: the CPU feature was just checked.
                    return unsafe { sse41($($arg),*) };
                }
            }
            $body($($arg),*)
        }
    };
}

dispatch!(
    /// Convert one BGRA row to luma plus full-resolution chroma bytes.
    /// All four slices describe the same number of pixels.
    bgra_row_to_ycbcr,
    bgra_row_to_ycbcr_impl,
    (bgra: &[u8], y: &mut [u8], cb: &mut [u8], cr: &mut [u8], c: &ForwardRowCoeffs)
);

dispatch!(
    /// Average two rows of full-resolution chroma into one 4:2:0 row,
    /// rounding half up. Pass the same row twice for the last row of an
    /// odd-height frame. `out` holds `ceil(row0.len() / 2)` bytes.
    average_chroma_rows,
    average_chroma_rows_impl,
    (row0: &[u8], row1: &[u8], out: &mut [u8])
);

dispatch!(
    /// Convert one I420 row to BGRA, replicating chroma horizontally.
    i420_row_to_bgra,
    i420_row_to_bgra_impl,
    (y: &[u8], u: &[u8], v: &[u8], bgra: &mut [u8], c: &InverseRowCoeffs)
);

#[inline(always)]
fn bgra_row_to_ycbcr_impl(
    bgra: &[u8],
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    c: &ForwardRowCoeffs,
) {
    const HALF: i32 = 1 << (FORWARD_SHIFT - 1);
    let y_bias = (c.y_off << FORWARD_SHIFT) + HALF;
    let c_bias = (128 << FORWARD_SHIFT) + HALF;
    for (((px, y), cb), cr) in bgra.chunks_exact(4).zip(y).zip(cb).zip(cr) {
        let b = i32::from(px[0]);
        let g = i32::from(px[1]);
        let r = i32::from(px[2]);
        *y = ((c.y[0] * r + c.y[1] * g + c.y[2] * b + y_bias) >> FORWARD_SHIFT).clamp(0, 255) as u8;
        *cb = ((c.cb[0] * r + c.cb[1] * g + c.cb[2] * b + c_bias) >> FORWARD_SHIFT).clamp(0, 255)
            as u8;
        *cr = ((c.cr[0] * r + c.cr[1] * g + c.cr[2] * b + c_bias) >> FORWARD_SHIFT).clamp(0, 255)
            as u8;
    }
}

#[inline(always)]
fn average_chroma_rows_impl(row0: &[u8], row1: &[u8], out: &mut [u8]) {
    let pairs = row0.len() / 2;
    let (out_pairs, out_edge) = out.split_at_mut(pairs);
    for ((a, b), out) in row0
        .chunks_exact(2)
        .zip(row1.chunks_exact(2))
        .zip(out_pairs)
    {
        let sum = u16::from(a[0]) + u16::from(a[1]) + u16::from(b[0]) + u16::from(b[1]);
        *out = ((sum + 2) >> 2) as u8;
    }
    if row0.len() % 2 == 1 {
        let last = row0.len() - 1;
        out_edge[0] = ((u16::from(row0[last]) + u16::from(row1[last]) + 1) >> 1) as u8;
    }
}

#[inline(always)]
fn i420_pair_to_bgra(y: &[u8], u: u8, v: u8, bgra: &mut [u8], c: &InverseRowCoeffs) {
    const HALF: i32 = 1 << (INVERSE_SHIFT - 1);
    let cb = i32::from(u) - 128;
    let cr = i32::from(v) - 128;
    let r_add = c.cr_to_r * cr + HALF;
    let g_add = HALF - c.cr_to_g * cr - c.cb_to_g * cb;
    let b_add = c.cb_to_b * cb + HALF;
    for (px, &y) in bgra.chunks_exact_mut(4).zip(y) {
        let ys = (i32::from(y) - c.y_off) * c.y_scale;
        px[0] = ((ys + b_add) >> INVERSE_SHIFT).clamp(0, 255) as u8;
        px[1] = ((ys + g_add) >> INVERSE_SHIFT).clamp(0, 255) as u8;
        px[2] = ((ys + r_add) >> INVERSE_SHIFT).clamp(0, 255) as u8;
        px[3] = 0xff;
    }
}

#[inline(always)]
fn i420_row_to_bgra_impl(y: &[u8], u: &[u8], v: &[u8], bgra: &mut [u8], c: &InverseRowCoeffs) {
    // Expanding chroma into fixed-size blocks keeps the pixel loop free of
    // `x / 2` indexing, which is what blocks vectorization.
    const BLOCK: usize = 16;
    let whole = y.len() / BLOCK * BLOCK;
    let (y_blocks, y_tail) = y.split_at(whole);
    let (bgra_blocks, bgra_tail) = bgra.split_at_mut(whole * 4);
    let (u_blocks, u_tail) = u.split_at(whole / 2);
    let (v_blocks, v_tail) = v.split_at(whole / 2);
    for (((y, u), v), out) in y_blocks
        .chunks_exact(BLOCK)
        .zip(u_blocks.chunks_exact(BLOCK / 2))
        .zip(v_blocks.chunks_exact(BLOCK / 2))
        .zip(bgra_blocks.chunks_exact_mut(BLOCK * 4))
    {
        const HALF: i32 = 1 << (INVERSE_SHIFT - 1);
        let mut ys = [0i32; BLOCK];
        let mut cb = [0i32; BLOCK];
        let mut cr = [0i32; BLOCK];
        for i in 0..BLOCK {
            ys[i] = (i32::from(y[i]) - c.y_off) * c.y_scale + HALF;
            cb[i] = i32::from(u[i / 2]) - 128;
            cr[i] = i32::from(v[i / 2]) - 128;
        }
        let mut packed = [0u32; BLOCK];
        for i in 0..BLOCK {
            let b = ((ys[i] + c.cb_to_b * cb[i]) >> INVERSE_SHIFT).clamp(0, 255) as u32;
            let g = ((ys[i] - c.cr_to_g * cr[i] - c.cb_to_g * cb[i]) >> INVERSE_SHIFT).clamp(0, 255)
                as u32;
            let r = ((ys[i] + c.cr_to_r * cr[i]) >> INVERSE_SHIFT).clamp(0, 255) as u32;
            packed[i] = b | (g << 8) | (r << 16) | 0xff00_0000;
        }
        for (px, value) in out.chunks_exact_mut(4).zip(packed) {
            px.copy_from_slice(&value.to_le_bytes());
        }
    }
    for (((y, &u), &v), out) in y_tail
        .chunks(2)
        .zip(u_tail)
        .zip(v_tail)
        .zip(bgra_tail.chunks_mut(8))
    {
        i420_pair_to_bgra(y, u, v, out, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_color::{
        forward_row_coeffs, inverse_row_coeffs, rgb_to_ycbcr_8bit, ycbcr_to_rgb_8bit,
        MatrixCoefficients, PixelRange, Rgb8, VideoColorProfile, YCbCr8,
    };

    fn all_profiles() -> [VideoColorProfile; 4] {
        [
            (MatrixCoefficients::Bt601, PixelRange::Video),
            (MatrixCoefficients::Bt601, PixelRange::Full),
            (MatrixCoefficients::Bt709, PixelRange::Video),
            (MatrixCoefficients::Bt709, PixelRange::Full),
        ]
        .map(|(matrix, range)| VideoColorProfile {
            matrix,
            range,
            ..VideoColorProfile::SRGB_BT709_FULL
        })
    }

    /// Every 24-bit colour through the dispatched kernel, against the
    /// reference: never more than one code value away, and rarely that.
    #[test]
    fn forward_kernel_matches_the_reference_for_every_colour() {
        for profile in all_profiles() {
            let c = forward_row_coeffs(profile);
            let mut off_by_one = [0u32; 3];
            let mut bgra = vec![255u8; 256 * 256 * 4];
            let (mut y, mut cb, mut cr) = (vec![0u8; 65_536], vec![0u8; 65_536], vec![0u8; 65_536]);
            for r in 0..=255u8 {
                for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
                    px[0] = i as u8;
                    px[1] = (i >> 8) as u8;
                    px[2] = r;
                }
                bgra_row_to_ycbcr(&bgra, &mut y, &mut cb, &mut cr, &c);
                for i in 0..65_536usize {
                    let want = rgb_to_ycbcr_8bit(
                        Rgb8 {
                            r,
                            g: (i >> 8) as u8,
                            b: i as u8,
                        },
                        profile,
                    );
                    for (n, (got, want)) in [(y[i], want.y), (cb[i], want.cb), (cr[i], want.cr)]
                        .into_iter()
                        .enumerate()
                    {
                        let diff = got.abs_diff(want);
                        assert!(diff <= 1, "{profile:?} r={r} i={i}: {got} vs {want}");
                        off_by_one[n] += u32::from(diff);
                    }
                }
            }
            eprintln!(
                "forward {:?}/{:?}: off by one (Y, Cb, Cr) = {off_by_one:?} of 16777216",
                profile.matrix, profile.range
            );
            if profile.range == PixelRange::Full {
                assert_eq!(off_by_one[0], 0, "full-range luma must be exact");
            }
            assert!(
                off_by_one.iter().all(|&n| n < 16_777),
                "{profile:?}: {off_by_one:?}"
            );
        }
    }

    #[test]
    fn inverse_kernel_matches_the_reference_for_every_input() {
        for profile in all_profiles() {
            let c = inverse_row_coeffs(profile);
            let mut off_by_one = 0u32;
            // One row per (u, v): every luma value twice, so each one meets
            // both positions of a chroma pair.
            let y: Vec<u8> = (0..512usize).map(|x| (x / 2) as u8).collect();
            let mut out = vec![0u8; 512 * 4];
            for u in 0..=255u8 {
                for v in 0..=255u8 {
                    i420_row_to_bgra(&y, &[u; 256], &[v; 256], &mut out, &c);
                    for (px, &y) in out.chunks_exact(4).zip(&y).step_by(2) {
                        let want = ycbcr_to_rgb_8bit(YCbCr8 { y, cb: u, cr: v }, profile);
                        assert_eq!(
                            (px[0], px[2], px[3]),
                            (want.b, want.r, 255),
                            "{profile:?} {y} {u} {v}"
                        );
                        let diff = px[1].abs_diff(want.g);
                        assert!(
                            diff <= 1,
                            "{profile:?} {y} {u} {v}: {} vs {}",
                            px[1],
                            want.g
                        );
                        off_by_one += u32::from(diff);
                    }
                }
            }
            eprintln!(
                "inverse {:?}/{:?}: green off by one = {off_by_one} of 16777216",
                profile.matrix, profile.range
            );
            assert!(off_by_one < 167_772, "{profile:?}: {off_by_one}");
        }
    }

    /// The SIMD variants are the same source compiled for more features, so
    /// they have to agree with the baseline on every width and tail length.
    #[test]
    fn dispatched_kernels_agree_with_the_baseline_on_odd_widths() {
        let mut seed = 0x9e37_79b9u32;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed >> 11) as u8
                })
                .collect()
        };
        let profile = VideoColorProfile::SRGB_BT709_FULL;
        let (fwd, inv) = (forward_row_coeffs(profile), inverse_row_coeffs(profile));
        for width in 1..=67usize {
            let half = width.div_ceil(2);
            let bgra = noise(width * 4);
            let mut got = [vec![0u8; width], vec![0u8; width], vec![0u8; width]];
            let mut want = got.clone();
            let [y, cb, cr] = &mut got;
            bgra_row_to_ycbcr(&bgra, y, cb, cr, &fwd);
            let [y, cb, cr] = &mut want;
            bgra_row_to_ycbcr_impl(&bgra, y, cb, cr, &fwd);
            assert_eq!(got, want, "forward width {width}");

            let (row0, row1) = (noise(width), noise(width));
            let (mut got, mut want) = (vec![0u8; half], vec![0u8; half]);
            average_chroma_rows(&row0, &row1, &mut got);
            average_chroma_rows_impl(&row0, &row1, &mut want);
            assert_eq!(got, want, "average width {width}");

            let (u, v) = (noise(half), noise(half));
            let mut got = vec![0u8; width * 4];
            i420_row_to_bgra(&row0, &u, &v, &mut got, &inv);
            for x in 0..width {
                let mut px = [0u8; 4];
                i420_pair_to_bgra(&row0[x..=x], u[x / 2], v[x / 2], &mut px, &inv);
                assert_eq!(got[x * 4..x * 4 + 4], px, "inverse width {width} x {x}");
            }
        }
    }
}

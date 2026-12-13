//! Pure-Rust H.264 (and H.264 + Alpha) frame codec for `q0v` v3.
//!
//! Uses `rusty_h264` (zero C dependencies, works on Windows, Linux, Android,
//! and WebAssembly) with BT.601 full-range YUV420 (`yuvj420p`) and an optional
//! companion full-range grayscale H.264 stream for alpha channels.

use std::io::Read;
use std::sync::OnceLock;

use rusty_h264::{Decoder, Encoder, EncoderConfig, Preset, Profile, YuvFrame};

use crate::q0v::{FrameIndex, FRAME_FLAG_KEYFRAME, FRAME_FLAG_REPEAT};

/// Default keyframe interval (frames) for fast random seeking vs compression.
pub const DEFAULT_GOP_SIZE: u32 = 15;
/// Default constant-QP for color H.264 encoding (pure-Rust path).
pub const DEFAULT_COLOR_QP: u8 = 22;
/// Default constant-QP for alpha H.264 encoding (slightly sharper edges).
pub const DEFAULT_ALPHA_QP: u8 = 20;

/// Number of independent GOP-sharded H.264 decoder slots per `Q0vFile`.
/// Consecutive GOPs (`gop_index % H264_DECODER_SLOTS`) decode concurrently on
/// separate prefetch workers without mutex contention or DPB resets.
pub const H264_DECODER_SLOTS: usize = 4;

#[inline]
fn linear_f32_from_gamma_u8(s: u8) -> f32 {
    if s <= 10 {
        s as f32 / 3294.6
    } else {
        ((s as f32 + 14.025) / 269.025).powf(2.4)
    }
}

#[inline]
fn gamma_u8_from_linear_f32(l: f32) -> u8 {
    if l <= 0.0 {
        0
    } else if l <= 0.0031308 {
        (3294.6 * l + 0.5) as u8
    } else if l <= 1.0 {
        (269.025 * l.powf(1.0 / 2.4) - 14.025 + 0.5) as u8
    } else {
        255
    }
}

/// Bit-exact 64 KiB lookup table matching `ecolor::Color32::from_rgba_unmultiplied`:
/// `lut[(alpha << 8) | channel]` returns the sRGB-encoded premultiplied channel.
#[inline]
pub fn srgb_premul_lut() -> &'static [u8; 65536] {
    static LUT: OnceLock<Box<[u8; 65536]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let linear: [f32; 256] = std::array::from_fn(|i| linear_f32_from_gamma_u8(i as u8));
        let mut table = vec![0_u8; 65536].into_boxed_slice();
        for a in 1..255usize {
            let a_lin = a as f32 / 255.0;
            let row = a << 8;
            for c in 0..256usize {
                table[row | c] = gamma_u8_from_linear_f32(linear[c] * a_lin);
            }
        }
        let opaque_row = 255 << 8;
        for c in 0..256usize {
            table[opaque_row | c] = c as u8;
        }
        table.try_into().expect("64 KiB sRGB premul LUT size")
    })
}

/// Convert packed unmultiplied RGBA bytes into sRGB-premultiplied RGBA bytes
/// in-place, matching `egui::Color32::from_rgba_unmultiplied` bit-for-bit.
pub fn premultiply_srgb_rgba(rgba: &mut [u8]) {
    let lut = srgb_premul_lut();
    let convert_slice = |slice: &mut [u8]| {
        for px in slice.as_chunks_mut::<4>().0 {
            let a = px[3];
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a != 255 {
                let row = (a as usize) << 8;
                px[0] = lut[row | usize::from(px[0])];
                px[1] = lut[row | usize::from(px[1])];
                px[2] = lut[row | usize::from(px[2])];
            }
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    if rgba.len() >= 256 * 256 * 4 {
        let pixels = rgba.len() / 4;
        let chunk_bytes = pixels.div_ceil(4) * 4;
        std::thread::scope(|scope| {
            for chunk in rgba.chunks_mut(chunk_bytes) {
                scope.spawn(move || convert_slice(chunk));
            }
        });
        return;
    }
    convert_slice(rgba);
}

/// Compute even, H.264-safe coded dimensions (>= 16, even) for any display size.
/// Decoded frames are always cropped back to the exact `spec.width x spec.height`.
pub fn coded_dims(width: u32, height: u32) -> (usize, usize) {
    let cw = ((width as usize).saturating_add(1) & !1).max(16);
    let ch = ((height as usize).saturating_add(1) & !1).max(16);
    (cw, ch)
}

/// Convert packed 32-bit RGBA (`width * height * 4`) to BT.601 full-range YUV420
/// (`yuvj420p`), plus an optional full-range grayscale alpha `YuvFrame`.
pub fn rgba_to_yuv420_full(
    rgba: &[u8],
    width: u32,
    height: u32,
    include_alpha: bool,
) -> Result<(YuvFrame, Option<YuvFrame>), String> {
    let w = width as usize;
    let h = height as usize;
    let expected = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "frame dimensions overflow RGBA size".to_string())?;
    if rgba.len() != expected {
        return Err("RGBA buffer length does not match dimensions".to_string());
    }
    if w == 0 || h == 0 {
        return Err("frame dimensions must be positive".to_string());
    }

    let (cw, ch) = coded_dims(width, height);
    let uw = cw / 2;
    let uh = ch / 2;

    let mut y_plane = vec![0_u8; cw * ch];
    let mut u_plane = vec![128_u8; uw * uh];
    let mut v_plane = vec![128_u8; uw * uh];
    let mut alpha_y = if include_alpha {
        vec![255_u8; cw * ch]
    } else {
        Vec::new()
    };

    // Luma + alpha pass (clamp-pad out-of-bounds edges for odd or <16 dims).
    for row in 0..ch {
        let src_row = row.min(h - 1);
        let src_row_off = src_row * w * 4;
        let dst_row_off = row * cw;
        for col in 0..cw {
            let src_col = col.min(w - 1);
            let p = src_row_off + src_col * 4;
            let r = i32::from(rgba[p]);
            let g = i32::from(rgba[p + 1]);
            let b = i32::from(rgba[p + 2]);
            let y = ((77 * r + 150 * g + 29 * b + 128) >> 8).clamp(0, 255) as u8;
            y_plane[dst_row_off + col] = y;
            if include_alpha {
                alpha_y[dst_row_off + col] = rgba[p + 3];
            }
        }
    }

    // Chroma 2x2 box-filter pass (BT.601 full-range).
    for cy in 0..uh {
        let r0 = (cy * 2).min(h - 1);
        let r1 = (cy * 2 + 1).min(h - 1);
        let row0 = r0 * w * 4;
        let row1 = r1 * w * 4;
        let dst_off = cy * uw;
        for cx in 0..uw {
            let c0 = (cx * 2).min(w - 1) * 4;
            let c1 = (cx * 2 + 1).min(w - 1) * 4;
            let r = (i32::from(rgba[row0 + c0])
                + i32::from(rgba[row0 + c1])
                + i32::from(rgba[row1 + c0])
                + i32::from(rgba[row1 + c1])
                + 2)
                >> 2;
            let g = (i32::from(rgba[row0 + c0 + 1])
                + i32::from(rgba[row0 + c1 + 1])
                + i32::from(rgba[row1 + c0 + 1])
                + i32::from(rgba[row1 + c1 + 1])
                + 2)
                >> 2;
            let b = (i32::from(rgba[row0 + c0 + 2])
                + i32::from(rgba[row0 + c1 + 2])
                + i32::from(rgba[row1 + c0 + 2])
                + i32::from(rgba[row1 + c1 + 2])
                + 2)
                >> 2;
            let u = (((-43 * r - 85 * g + 128 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            let v = (((128 * r - 107 * g - 21 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            u_plane[dst_off + cx] = u;
            v_plane[dst_off + cx] = v;
        }
    }

    let color = YuvFrame {
        width: cw,
        height: ch,
        y: y_plane,
        u: u_plane,
        v: v_plane,
    };
    let alpha = if include_alpha {
        Some(YuvFrame {
            width: cw,
            height: ch,
            y: alpha_y,
            u: vec![128_u8; uw * uh],
            v: vec![128_u8; uw * uh],
        })
    } else {
        None
    };
    Ok((color, alpha))
}

/// Convert BT.601 full-range YUV420 (`yuvj420p`) plus optional grayscale alpha
/// `YuvFrame` back to packed 32-bit RGBA cropped to `width x height`.
pub fn yuv420_full_to_rgba(
    color: &YuvFrame,
    alpha: Option<&YuvFrame>,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    yuv420_full_to_rgba_impl(color, alpha, width, height, false)
}

/// Fused conversion from BT.601 full-range YUV420 (`yuvj420p`) + optional alpha
/// directly into sRGB-premultiplied 32-bit RGBA matching
/// `egui::Color32::from_rgba_unmultiplied` bit-for-bit.
/// Skips transparent 2x2 blocks entirely and uses a 64 KiB LUT for semi-alpha
/// pixels instead of per-pixel `powf`.
pub fn yuv420_full_to_premul_rgba(
    color: &YuvFrame,
    alpha: Option<&YuvFrame>,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    yuv420_full_to_rgba_impl(color, alpha, width, height, true)
}

fn yuv420_full_to_rgba_impl(
    color: &YuvFrame,
    alpha: Option<&YuvFrame>,
    width: u32,
    height: u32,
    premultiply: bool,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    if color.width < w || color.height < h {
        return Err(format!(
            "decoded H.264 frame {}x{} is smaller than container {}x{}",
            color.width, color.height, w, h
        ));
    }
    if let Some(a) = alpha {
        if a.width < w || a.height < h {
            return Err(format!(
                "decoded H.264 alpha frame {}x{} is smaller than container {}x{}",
                a.width, a.height, w, h
            ));
        }
    }

    let cw = color.width;
    let uw = cw / 2;
    let mut out = vec![0_u8; w * h * 4];
    let pairs_x = w / 2;
    let odd_x = (w & 1) != 0;
    let lut = if premultiply && alpha.is_some() {
        Some(srgb_premul_lut())
    } else {
        None
    };

    #[inline(always)]
    fn snap_alpha(raw: u8) -> u8 {
        if raw <= 1 {
            0
        } else if raw >= 254 {
            255
        } else {
            raw
        }
    }

    #[inline(always)]
    fn write_pixel(
        dst: &mut [u8],
        y: i32,
        cr_r: i32,
        cg: i32,
        cb_b: i32,
        a: u8,
        lut: Option<&[u8; 65536]>,
    ) {
        let r = (y + cr_r).clamp(0, 255) as u8;
        let g = (y - cg).clamp(0, 255) as u8;
        let b = (y + cb_b).clamp(0, 255) as u8;
        if a == 255 {
            dst[0] = r;
            dst[1] = g;
            dst[2] = b;
            dst[3] = 255;
        } else if let Some(lut) = lut {
            let row = (a as usize) << 8;
            dst[0] = lut[row | usize::from(r)];
            dst[1] = lut[row | usize::from(g)];
            dst[2] = lut[row | usize::from(b)];
            dst[3] = a;
        } else {
            dst[0] = r;
            dst[1] = g;
            dst[2] = b;
            dst[3] = a;
        }
    }

    let process_pair_range = |start_pair: usize, end_pair: usize, dst_band: &mut [u8]| {
        if let Some(a_frame) = alpha {
            let aw = a_frame.width;
            for p_idx in start_pair..end_pair {
                let row = p_idx * 2;
                let local_row = (p_idx - start_pair) * 2;
                let y0 = &color.y[row * cw..row * cw + w];
                let y1 = &color.y[(row + 1) * cw..(row + 1) * cw + w];
                let a0 = &a_frame.y[row * aw..row * aw + w];
                let a1 = &a_frame.y[(row + 1) * aw..(row + 1) * aw + w];
                let c_row = p_idx * uw;
                let u_row = &color.u[c_row..c_row + uw];
                let v_row = &color.v[c_row..c_row + uw];
                let (dst0, dst1) =
                    dst_band[local_row * w * 4..(local_row + 2) * w * 4].split_at_mut(w * 4);

                for cx in 0..pairs_x {
                    let x = cx * 2;
                    let aa00 = snap_alpha(a0[x]);
                    let aa01 = snap_alpha(a0[x + 1]);
                    let aa10 = snap_alpha(a1[x]);
                    let aa11 = snap_alpha(a1[x + 1]);
                    if (aa00 | aa01 | aa10 | aa11) == 0 {
                        continue;
                    }
                    let d = i32::from(u_row[cx]) - 128;
                    let e = i32::from(v_row[cx]) - 128;
                    let cr_r = (359 * e + 128) >> 8;
                    let cg = (88 * d + 183 * e + 128) >> 8;
                    let cb_b = (454 * d + 128) >> 8;
                    let p = x * 4;
                    if aa00 != 0 {
                        write_pixel(
                            &mut dst0[p..p + 4],
                            i32::from(y0[x]),
                            cr_r,
                            cg,
                            cb_b,
                            aa00,
                            lut,
                        );
                    }
                    if aa01 != 0 {
                        write_pixel(
                            &mut dst0[p + 4..p + 8],
                            i32::from(y0[x + 1]),
                            cr_r,
                            cg,
                            cb_b,
                            aa01,
                            lut,
                        );
                    }
                    if aa10 != 0 {
                        write_pixel(
                            &mut dst1[p..p + 4],
                            i32::from(y1[x]),
                            cr_r,
                            cg,
                            cb_b,
                            aa10,
                            lut,
                        );
                    }
                    if aa11 != 0 {
                        write_pixel(
                            &mut dst1[p + 4..p + 8],
                            i32::from(y1[x + 1]),
                            cr_r,
                            cg,
                            cb_b,
                            aa11,
                            lut,
                        );
                    }
                }
                if odd_x {
                    let x = w - 1;
                    let aa0 = snap_alpha(a0[x]);
                    let aa1 = snap_alpha(a1[x]);
                    if (aa0 | aa1) != 0 {
                        let cx = x >> 1;
                        let d = i32::from(u_row[cx]) - 128;
                        let e = i32::from(v_row[cx]) - 128;
                        let cr_r = (359 * e + 128) >> 8;
                        let cg = (88 * d + 183 * e + 128) >> 8;
                        let cb_b = (454 * d + 128) >> 8;
                        let p = x * 4;
                        if aa0 != 0 {
                            write_pixel(
                                &mut dst0[p..p + 4],
                                i32::from(y0[x]),
                                cr_r,
                                cg,
                                cb_b,
                                aa0,
                                lut,
                            );
                        }
                        if aa1 != 0 {
                            write_pixel(
                                &mut dst1[p..p + 4],
                                i32::from(y1[x]),
                                cr_r,
                                cg,
                                cb_b,
                                aa1,
                                lut,
                            );
                        }
                    }
                }
            }
        } else {
            for p_idx in start_pair..end_pair {
                let row = p_idx * 2;
                let local_row = (p_idx - start_pair) * 2;
                let y0 = &color.y[row * cw..row * cw + w];
                let y1 = &color.y[(row + 1) * cw..(row + 1) * cw + w];
                let c_row = p_idx * uw;
                let u_row = &color.u[c_row..c_row + uw];
                let v_row = &color.v[c_row..c_row + uw];
                let (dst0, dst1) =
                    dst_band[local_row * w * 4..(local_row + 2) * w * 4].split_at_mut(w * 4);

                for cx in 0..pairs_x {
                    let d = i32::from(u_row[cx]) - 128;
                    let e = i32::from(v_row[cx]) - 128;
                    let cr_r = (359 * e + 128) >> 8;
                    let cg = (88 * d + 183 * e + 128) >> 8;
                    let cb_b = (454 * d + 128) >> 8;
                    let x = cx * 2;
                    let p = x * 4;
                    write_pixel(
                        &mut dst0[p..p + 4],
                        i32::from(y0[x]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                    write_pixel(
                        &mut dst0[p + 4..p + 8],
                        i32::from(y0[x + 1]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                    write_pixel(
                        &mut dst1[p..p + 4],
                        i32::from(y1[x]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                    write_pixel(
                        &mut dst1[p + 4..p + 8],
                        i32::from(y1[x + 1]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                }
                if odd_x {
                    let x = w - 1;
                    let cx = x >> 1;
                    let d = i32::from(u_row[cx]) - 128;
                    let e = i32::from(v_row[cx]) - 128;
                    let cr_r = (359 * e + 128) >> 8;
                    let cg = (88 * d + 183 * e + 128) >> 8;
                    let cb_b = (454 * d + 128) >> 8;
                    let p = x * 4;
                    write_pixel(
                        &mut dst0[p..p + 4],
                        i32::from(y0[x]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                    write_pixel(
                        &mut dst1[p..p + 4],
                        i32::from(y1[x]),
                        cr_r,
                        cg,
                        cb_b,
                        255,
                        None,
                    );
                }
            }
        }
    };

    let row_pairs = h / 2;
    let even_bytes = row_pairs * 2 * w * 4;
    #[cfg(not(target_arch = "wasm32"))]
    let parallel_bands = if w.saturating_mul(h) >= 256 * 256 && row_pairs >= 8 {
        if alpha.is_some() {
            2_usize
        } else {
            4_usize
        }
    } else {
        1_usize
    };
    #[cfg(target_arch = "wasm32")]
    let parallel_bands = 1_usize;

    if parallel_bands > 1 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let pairs_per_band = row_pairs.div_ceil(parallel_bands);
            let band_bytes = pairs_per_band * 2 * w * 4;
            std::thread::scope(|scope| {
                for (band_idx, dst_band) in out[..even_bytes].chunks_mut(band_bytes).enumerate() {
                    let start_pair = band_idx * pairs_per_band;
                    let end_pair = ((band_idx + 1) * pairs_per_band).min(row_pairs);
                    scope.spawn(move || process_pair_range(start_pair, end_pair, dst_band));
                }
            });
        }
    } else if row_pairs > 0 {
        process_pair_range(0, row_pairs, &mut out[..even_bytes]);
    }

    if (h & 1) != 0 {
        let row = h - 1;
        let y0 = &color.y[row * cw..row * cw + w];
        let c_row = (row >> 1) * uw;
        let u_row = &color.u[c_row..c_row + uw];
        let v_row = &color.v[c_row..c_row + uw];
        let dst0 = &mut out[row * w * 4..(row + 1) * w * 4];
        if let Some(a_frame) = alpha {
            let aw = a_frame.width;
            let a0 = &a_frame.y[row * aw..row * aw + w];
            for (col, (&yv, &av)) in y0.iter().zip(a0.iter()).enumerate() {
                let aa = snap_alpha(av);
                if aa == 0 {
                    continue;
                }
                let cx = col >> 1;
                let d = i32::from(u_row[cx]) - 128;
                let e = i32::from(v_row[cx]) - 128;
                let cr_r = (359 * e + 128) >> 8;
                let cg = (88 * d + 183 * e + 128) >> 8;
                let cb_b = (454 * d + 128) >> 8;
                let p = col * 4;
                write_pixel(&mut dst0[p..p + 4], i32::from(yv), cr_r, cg, cb_b, aa, lut);
            }
        } else {
            for (col, &yv) in y0.iter().enumerate() {
                let cx = col >> 1;
                let d = i32::from(u_row[cx]) - 128;
                let e = i32::from(v_row[cx]) - 128;
                let cr_r = (359 * e + 128) >> 8;
                let cg = (88 * d + 183 * e + 128) >> 8;
                let cb_b = (454 * d + 128) >> 8;
                let p = col * 4;
                write_pixel(
                    &mut dst0[p..p + 4],
                    i32::from(yv),
                    cr_r,
                    cg,
                    cb_b,
                    255,
                    None,
                );
            }
        }
    }
    Ok(out)
}

/// Pack a color Annex-B access unit and an alpha Annex-B access unit into a
/// single `VideoCodec::H264Alpha` frame payload:
/// `[color_len: u32 LE][color_au][alpha_au]`.
pub fn pack_h264_alpha_payload(color_au: &[u8], alpha_au: &[u8]) -> Result<Vec<u8>, String> {
    let color_len =
        u32::try_from(color_au.len()).map_err(|_| "H.264 color frame exceeds 4 GiB".to_string())?;
    let mut out = Vec::with_capacity(4 + color_au.len() + alpha_au.len());
    out.extend_from_slice(&color_len.to_le_bytes());
    out.extend_from_slice(color_au);
    out.extend_from_slice(alpha_au);
    Ok(out)
}

/// Unpack a `VideoCodec::H264Alpha` frame payload into `(color_au, alpha_au)`.
pub fn unpack_h264_alpha_payload(payload: &[u8]) -> Result<(&[u8], &[u8]), String> {
    if payload.len() < 4 {
        return Err("q0v H.264+alpha frame payload is truncated".to_string());
    }
    let color_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let split = 4_usize
        .checked_add(color_len)
        .ok_or_else(|| "q0v H.264+alpha frame length overflows".to_string())?;
    if split > payload.len() {
        return Err("q0v H.264+alpha color payload exceeds frame bounds".to_string());
    }
    Ok((&payload[4..split], &payload[split..]))
}

/// Return `true` if an Annex-B access unit contains an IDR slice (`NAL type 5`).
pub fn annex_b_is_idr(au: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 {
            let nal_pos = if au[i + 2] == 1 {
                Some(i + 3)
            } else if i + 4 < au.len() && au[i + 2] == 0 && au[i + 3] == 1 {
                Some(i + 4)
            } else {
                None
            };
            if let Some(pos) = nal_pos {
                if pos < au.len() && (au[pos] & 0x1F) == 5 {
                    return true;
                }
                i = pos;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Split an Annex-B byte stream emitted with Access Unit Delimiters (`AUD`, NAL
/// type 9) into one slice per video frame. Falls back to splitting on SPS/IDR
/// or slice boundaries if no AUD is present.
pub fn split_annex_b_access_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut aud_starts = Vec::new();
    let mut i = 0;
    while i + 3 < stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 {
            let (start, nal_pos) = if stream[i + 2] == 1 {
                (i, i + 3)
            } else if i + 4 < stream.len() && stream[i + 2] == 0 && stream[i + 3] == 1 {
                (i, i + 4)
            } else {
                i += 1;
                continue;
            };
            if nal_pos < stream.len() && (stream[nal_pos] & 0x1F) == 9 {
                aud_starts.push(start);
            }
            i = nal_pos;
            continue;
        }
        i += 1;
    }
    if aud_starts.is_empty() {
        return if stream.is_empty() {
            Vec::new()
        } else {
            vec![stream]
        };
    }
    let mut units = Vec::with_capacity(aud_starts.len());
    for (idx, &start) in aud_starts.iter().enumerate() {
        let end = aud_starts.get(idx + 1).copied().unwrap_or(stream.len());
        if end > start {
            units.push(&stream[start..end]);
        }
    }
    units
}

/// Streaming reader that splits an FFmpeg Annex-B `pipe:1` stream emitted with
/// `-x264-params aud=1` into one Access Unit (`Vec<u8>`) per video frame.
pub struct AnnexBAudReader<R: Read> {
    reader: R,
    buf: Vec<u8>,
    eof: bool,
    scan_pos: usize,
    first_aud_found: bool,
}

impl<R: Read> AnnexBAudReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::with_capacity(256 * 1024),
            eof: false,
            scan_pos: 0,
            first_aud_found: false,
        }
    }

    /// Find the next AUD NAL start code (`00 00 [00] 01` followed by `nal_type == 9`)
    /// at or after `from`.
    fn find_aud(buf: &[u8], from: usize) -> Option<usize> {
        let mut i = from;
        while i + 4 <= buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0 {
                if buf[i + 2] == 1 && (buf[i + 3] & 0x1F) == 9 {
                    return Some(i);
                }
                if i + 5 <= buf.len()
                    && buf[i + 2] == 0
                    && buf[i + 3] == 1
                    && (buf[i + 4] & 0x1F) == 9
                {
                    return Some(i);
                }
            }
            i += 1;
        }
        None
    }

    pub fn read_next_au(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let mut tmp = [0_u8; 64 * 1024];
        loop {
            if !self.first_aud_found {
                if let Some(pos) = Self::find_aud(&self.buf, 0) {
                    if pos > 0 {
                        self.buf.drain(..pos);
                    }
                    self.first_aud_found = true;
                    // Advance past the first AUD's start code + header byte.
                    self.scan_pos = 5.min(self.buf.len());
                }
            }

            if self.first_aud_found {
                if let Some(next_aud) = Self::find_aud(&self.buf, self.scan_pos) {
                    let au: Vec<u8> = self.buf.drain(..next_aud).collect();
                    self.scan_pos = 5.min(self.buf.len());
                    return Ok(Some(au));
                }
                // Keep 5 trailing bytes unscanned in case a start code straddles reads.
                self.scan_pos = self.buf.len().saturating_sub(5).max(5);
            }

            if self.eof {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.buf)));
            }

            match self.reader.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// Pure-Rust streaming H.264 (+ optional Alpha) encoder for `q0v` v3.
/// Configured with zero lookahead and zero B-frames so every `encode_rgba` call
/// immediately emits one self-contained Annex-B Access Unit in display order.
pub struct H264FrameEncoder {
    color: Encoder,
    alpha: Option<Encoder>,
    width: u32,
    height: u32,
}

impl H264FrameEncoder {
    pub fn new(width: u32, height: u32, fps: u32, with_alpha: bool) -> Result<Self, String> {
        let (cw, ch) = coded_dims(width, height);
        let color_cfg = Self::make_config(cw, ch, fps, DEFAULT_COLOR_QP, Preset::Balanced);
        let color =
            Encoder::new(color_cfg).map_err(|err| format!("init H.264 color encoder: {err:?}"))?;
        let alpha = if with_alpha {
            let alpha_cfg = Self::make_config(cw, ch, fps, DEFAULT_ALPHA_QP, Preset::Fast);
            Some(
                Encoder::new(alpha_cfg)
                    .map_err(|err| format!("init H.264 alpha encoder: {err:?}"))?,
            )
        } else {
            None
        };
        Ok(Self {
            color,
            alpha,
            width,
            height,
        })
    }

    fn make_config(cw: usize, ch: usize, fps: u32, qp: u8, preset: Preset) -> EncoderConfig {
        let mut cfg = EncoderConfig::baseline(cw, ch);
        // Constrained Baseline (CAVLC) decodes ~23% faster than CABAC in pure
        // Rust (`rusty_h264`), keeping real-time 1080p playback smooth.
        cfg.profile = Profile::ConstrainedBaseline;
        cfg.cabac = false;
        cfg.transform_8x8 = false;
        cfg.bframes = 0;
        cfg.lookahead = 0;
        cfg.scenecut = 0;
        cfg.mbtree = false;
        cfg.num_ref_frames = 1;
        cfg.gop_size = DEFAULT_GOP_SIZE;
        cfg.min_keyint = DEFAULT_GOP_SIZE;
        cfg.qp = qp;
        cfg.bitrate = 0;
        cfg.framerate = fps.clamp(1, 240) as f32;
        cfg.preset = preset;
        cfg
    }

    pub fn has_alpha(&self) -> bool {
        self.alpha.is_some()
    }

    /// Encode one RGBA frame. Returns `(payload_bytes, is_keyframe)`.
    pub fn encode_rgba(&mut self, rgba: &[u8]) -> Result<(Vec<u8>, bool), String> {
        let include_alpha = self.alpha.is_some();
        let (color_yuv, alpha_yuv) =
            rgba_to_yuv420_full(rgba, self.width, self.height, include_alpha)?;
        let color_au = self.color.encode(&color_yuv);
        if color_au.is_empty() {
            return Err("H.264 color encoder returned an empty access unit".to_string());
        }
        let is_keyframe = annex_b_is_idr(&color_au);
        if let (Some(alpha_enc), Some(alpha_yuv)) = (self.alpha.as_mut(), alpha_yuv.as_ref()) {
            let alpha_au = alpha_enc.encode(alpha_yuv);
            if alpha_au.is_empty() {
                return Err("H.264 alpha encoder returned an empty access unit".to_string());
            }
            let packed = pack_h264_alpha_payload(&color_au, &alpha_au)?;
            Ok((packed, is_keyframe))
        } else {
            Ok((color_au, is_keyframe))
        }
    }
}

/// Stateful per-GOP-slot H.264 decoder cache supporting fast O(1) sequential
/// playback, parallel color+alpha decoding, instant same-frame re-reads, and
/// short-GOP random-access seeking.
#[derive(Default)]
pub struct H264DecoderCache {
    color_dec: Option<Decoder>,
    alpha_dec: Option<Decoder>,
    last_frame: Option<usize>,
    last_gop_keyframe: Option<usize>,
    last_color: Option<YuvFrame>,
    last_alpha: Option<YuvFrame>,
}

impl std::fmt::Debug for H264DecoderCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H264DecoderCache")
            .field("last_frame", &self.last_frame)
            .field("last_gop_keyframe", &self.last_gop_keyframe)
            .finish()
    }
}

impl H264DecoderCache {
    pub fn decode_frame(
        &mut self,
        bytes: &[u8],
        frames: &[FrameIndex],
        index: usize,
        width: u32,
        height: u32,
        has_alpha: bool,
    ) -> Result<Vec<u8>, String> {
        self.decode_frame_mode(bytes, frames, index, width, height, has_alpha, false)
    }

    pub fn decode_frame_premul(
        &mut self,
        bytes: &[u8],
        frames: &[FrameIndex],
        index: usize,
        width: u32,
        height: u32,
        has_alpha: bool,
    ) -> Result<Vec<u8>, String> {
        self.decode_frame_mode(bytes, frames, index, width, height, has_alpha, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_frame_mode(
        &mut self,
        bytes: &[u8],
        frames: &[FrameIndex],
        index: usize,
        width: u32,
        height: u32,
        has_alpha: bool,
        premultiply: bool,
    ) -> Result<Vec<u8>, String> {
        let result =
            self.decode_frame_inner(bytes, frames, index, width, height, has_alpha, premultiply);
        if result.is_err() {
            self.color_dec = None;
            self.alpha_dec = None;
            self.last_frame = None;
            self.last_gop_keyframe = None;
            self.last_color = None;
            self.last_alpha = None;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_frame_inner(
        &mut self,
        bytes: &[u8],
        frames: &[FrameIndex],
        index: usize,
        width: u32,
        height: u32,
        has_alpha: bool,
        premultiply: bool,
    ) -> Result<Vec<u8>, String> {
        if index >= frames.len() {
            return Err("q0v frame index is out of range".to_string());
        }

        // Fast path: exact same frame already reconstructed in this slot.
        let same_frame_ready = self.last_frame == Some(index)
            && self.last_color.is_some()
            && (!has_alpha || self.last_alpha.is_some());

        if !same_frame_ready {
            // Locate the nearest IDR keyframe at or before `index`.
            let keyframe_idx = (0..=index)
                .rev()
                .find(|&i| frames[i].flags & FRAME_FLAG_KEYFRAME != 0)
                .unwrap_or(0);

            // Reuse the live DPB whenever we are stepping forward inside the same GOP.
            let can_continue = self.color_dec.is_some()
                && (!has_alpha || self.alpha_dec.is_some())
                && self.last_gop_keyframe == Some(keyframe_idx)
                && self.last_frame.is_some_and(|prev| prev < index);

            let start_idx = if can_continue {
                self.last_frame.unwrap() + 1
            } else {
                self.color_dec = Some(Decoder::new());
                self.alpha_dec = has_alpha.then(Decoder::new);
                self.last_gop_keyframe = Some(keyframe_idx);
                self.last_frame = None;
                self.last_color = None;
                self.last_alpha = None;
                keyframe_idx
            };

            // Pre-slice the access units for `start_idx..=index` so color and alpha
            // decoders can run concurrently in one scoped thread pair on native.
            let count = index - start_idx + 1;
            let mut color_steps: Vec<(usize, &[u8])> = Vec::with_capacity(count);
            let mut alpha_steps: Vec<(usize, &[u8])> = if has_alpha {
                Vec::with_capacity(count)
            } else {
                Vec::new()
            };
            for (i, &frame) in frames.iter().enumerate().take(index + 1).skip(start_idx) {
                if frame.flags & FRAME_FLAG_REPEAT != 0 {
                    continue;
                }
                let start = frame.offset as usize;
                let end = start
                    .checked_add(frame.length as usize)
                    .ok_or_else(|| "q0v frame bounds overflow".to_string())?;
                let payload = bytes
                    .get(start..end)
                    .ok_or_else(|| "q0v frame payload out of bounds".to_string())?;
                if has_alpha {
                    let (c, a) = unpack_h264_alpha_payload(payload)?;
                    color_steps.push((i, c));
                    alpha_steps.push((i, a));
                } else {
                    color_steps.push((i, payload));
                }
            }

            fn run_stream_steps(
                dec: &mut Decoder,
                last_yuv: &mut Option<YuvFrame>,
                steps: &[(usize, &[u8])],
                label: &str,
            ) -> Result<(), String> {
                for &(i, au) in steps {
                    if let Some(old) = last_yuv.take() {
                        dec.recycle_frame(old);
                    }
                    let decoded = dec
                        .decode(au)
                        .map_err(|err| format!("decode q0v H.264 {label} frame {i}: {err:?}"))?
                        .ok_or_else(|| {
                            format!("q0v H.264 {label} frame {i} produced no picture")
                        })?;
                    *last_yuv = Some(decoded);
                }
                Ok(())
            }

            let color_dec = self.color_dec.as_mut().unwrap();
            let last_color = &mut self.last_color;
            if let Some(alpha_dec) = self.alpha_dec.as_mut() {
                let last_alpha = &mut self.last_alpha;
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (color_res, alpha_res) = std::thread::scope(|scope| {
                        let alpha_handle = scope.spawn(|| {
                            run_stream_steps(alpha_dec, last_alpha, &alpha_steps, "alpha")
                        });
                        let color_res =
                            run_stream_steps(color_dec, last_color, &color_steps, "color");
                        let alpha_res = alpha_handle
                            .join()
                            .unwrap_or_else(|_| Err("alpha H.264 worker panicked".to_string()));
                        (color_res, alpha_res)
                    });
                    color_res?;
                    alpha_res?;
                }
                #[cfg(target_arch = "wasm32")]
                {
                    run_stream_steps(color_dec, last_color, &color_steps, "color")?;
                    run_stream_steps(alpha_dec, last_alpha, &alpha_steps, "alpha")?;
                }
            } else {
                run_stream_steps(color_dec, last_color, &color_steps, "color")?;
            }
            self.last_frame = Some(index);
        }

        let color_yuv = self
            .last_color
            .as_ref()
            .ok_or_else(|| format!("q0v frame {index} has no reconstructed color picture"))?;
        let alpha_yuv =
            if has_alpha {
                Some(self.last_alpha.as_ref().ok_or_else(|| {
                    format!("q0v frame {index} has no reconstructed alpha picture")
                })?)
            } else {
                None
            };

        if premultiply {
            yuv420_full_to_premul_rgba(color_yuv, alpha_yuv, width, height)
        } else {
            yuv420_full_to_rgba(color_yuv, alpha_yuv, width, height)
        }
    }
}

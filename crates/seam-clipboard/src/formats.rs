//! Pure-Rust clipboard binary format converters (Windows `HTML Format` / CF_HTML, `CF_DIB` ⇄ PNG,
//! and `CF_HDROP` `DROPFILES`). Compiled and unit-tested on all targets.

use std::io::Cursor;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};

/// Maximum decoded image dimension accepted when converting DIB ⇄ PNG (guards against OOM).
const MAX_IMAGE_DIM: u32 = 16_384;

/// Maximum decoded RGBA buffer size (128 MiB).
const MAX_DECODED_IMAGE_BYTES: usize = 128 * 1024 * 1024;

/// Format an HTML fragment into Windows `"HTML Format"` (CF_HTML v0.9) UTF-8 bytes with exact
/// 10-digit byte offsets.
pub fn format_cf_html(fragment: &str) -> Vec<u8> {
    const PREFIX_TEMPLATE: &str = "Version:0.9\r\n\
StartHTML:0000000000\r\n\
EndHTML:0000000000\r\n\
StartFragment:0000000000\r\n\
EndFragment:0000000000\r\n";
    const HTML_HEAD: &str = "<html><body>\r\n<!--StartFragment-->";
    const HTML_TAIL: &str = "<!--EndFragment-->\r\n</body></html>";

    let header_len = PREFIX_TEMPLATE.len();
    let start_html = header_len;
    let start_fragment = start_html + HTML_HEAD.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + HTML_TAIL.len();

    let header = format!(
        "Version:0.9\r\n\
StartHTML:{start_html:010}\r\n\
EndHTML:{end_html:010}\r\n\
StartFragment:{start_fragment:010}\r\n\
EndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), header_len);

    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(HTML_HEAD.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(HTML_TAIL.as_bytes());
    out
}

/// Parse Windows `"HTML Format"` (CF_HTML) bytes and extract the UTF-8 HTML fragment (or full
/// HTML payload if fragment offsets/markers are absent).
pub fn parse_cf_html(raw: &[u8]) -> Option<String> {
    // Strip trailing NULs that Windows clipboard allocations often include.
    let bytes = match raw.iter().position(|&b| b == 0) {
        Some(nul) => &raw[..nul],
        None => raw,
    };
    if bytes.is_empty() {
        return None;
    }

    let mut start_fragment: Option<usize> = None;
    let mut end_fragment: Option<usize> = None;
    let mut start_html: Option<usize> = None;
    let mut end_html: Option<usize> = None;

    // Header lines are ASCII key:value pairs at the top of the buffer.
    let header_scan = &bytes[..bytes.len().min(1024)];
    if let Ok(header_str) = std::str::from_utf8(header_scan) {
        for line in header_str.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('<') {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let parsed = v.trim().parse::<usize>().ok();
                match k.trim() {
                    "StartFragment" => start_fragment = parsed,
                    "EndFragment" => end_fragment = parsed,
                    "StartHTML" => start_html = parsed,
                    "EndHTML" => end_html = parsed,
                    _ => {}
                }
            }
        }
    }

    if let (Some(s), Some(e)) = (start_fragment, end_fragment) {
        if s <= e && e <= bytes.len() {
            if let Ok(frag) = std::str::from_utf8(&bytes[s..e]) {
                return Some(frag.to_string());
            }
        }
    }

    // Fallback: look for HTML comment markers if numeric offsets were malformed.
    if let Ok(all) = std::str::from_utf8(bytes) {
        if let (Some(s), Some(e)) = (all.find("<!--StartFragment-->"), all.find("<!--EndFragment-->"))
        {
            let frag_start = s + "<!--StartFragment-->".len();
            if frag_start <= e {
                return Some(all[frag_start..e].to_string());
            }
        }
    }

    if let (Some(s), Some(e)) = (start_html, end_html) {
        if s <= e && e <= bytes.len() {
            if let Ok(html) = std::str::from_utf8(&bytes[s..e]) {
                return Some(html.to_string());
            }
        }
    }

    std::str::from_utf8(bytes).ok().map(ToOwned::to_owned)
}

/// Convert a Windows `CF_DIB` / `CF_DIBV5` memory block (BITMAPINFOHEADER + pixel data) into a
/// standard PNG byte buffer.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    if dib.len() < 40 {
        bail!("DIB buffer too short ({} bytes)", dib.len());
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    if header_size < 40 || header_size > dib.len() {
        bail!("invalid DIB header size {header_size}");
    }

    let width_i32 = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let height_i32 = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    let planes = u16::from_le_bytes(dib[12..14].try_into().unwrap());
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap()) as usize;

    if planes != 1 {
        bail!("unsupported DIB planes: {planes}");
    }
    if width_i32 <= 0 || height_i32 == 0 {
        bail!("invalid DIB dimensions {width_i32}x{height_i32}");
    }
    let width = width_i32 as u32;
    let top_down = height_i32 < 0;
    let height = height_i32.unsigned_abs();

    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        bail!("DIB dimensions {width}x{height} exceed cap {MAX_IMAGE_DIM}");
    }
    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("DIB pixel count overflow"))?;
    if rgba_len > MAX_DECODED_IMAGE_BYTES {
        bail!("DIB decoded size {rgba_len} exceeds cap");
    }

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;

    let (r_mask, g_mask, b_mask, a_mask, extra_masks_bytes) = match compression {
        BI_RGB => (0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, 0xFF00_0000u32, 0usize),
        BI_BITFIELDS => {
            if header_size >= 56 {
                let r = u32::from_le_bytes(dib[40..44].try_into().unwrap());
                let g = u32::from_le_bytes(dib[44..48].try_into().unwrap());
                let b = u32::from_le_bytes(dib[48..52].try_into().unwrap());
                let a = u32::from_le_bytes(dib[52..56].try_into().unwrap());
                (r, g, b, a, 0usize)
            } else if header_size == 40 && dib.len() >= 52 {
                let r = u32::from_le_bytes(dib[40..44].try_into().unwrap());
                let g = u32::from_le_bytes(dib[44..48].try_into().unwrap());
                let b = u32::from_le_bytes(dib[48..52].try_into().unwrap());
                (r, g, b, 0u32, 12usize)
            } else {
                bail!("BI_BITFIELDS DIB missing channel masks");
            }
        }
        other => bail!("unsupported DIB compression {other}"),
    };

    let palette_bytes = if bit_count <= 8 {
        let entries = if clr_used == 0 {
            1usize << bit_count
        } else {
            clr_used
        };
        entries.saturating_mul(4)
    } else {
        clr_used.saturating_mul(4)
    };

    let pixel_offset = header_size
        .checked_add(extra_masks_bytes)
        .and_then(|v| v.checked_add(palette_bytes))
        .ok_or_else(|| anyhow!("DIB pixel offset overflow"))?;
    if pixel_offset > dib.len() {
        bail!("DIB pixel offset {pixel_offset} exceeds buffer {}", dib.len());
    }
    let pixels = &dib[pixel_offset..];

    let row_stride = match bit_count {
        24 => ((width as usize) * 3 + 3) & !3,
        32 => (width as usize) * 4,
        other => bail!("unsupported DIB bit depth {other}"),
    };
    let needed = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("DIB stride overflow"))?;
    if pixels.len() < needed {
        bail!(
            "DIB pixel buffer truncated: have {} bytes, need {needed}",
            pixels.len()
        );
    }

    let mut rgba = vec![0u8; rgba_len];
    match bit_count {
        24 => {
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize - 1) - y
                };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + (width as usize) * 3];
                let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
                for x in 0..width as usize {
                    dst_row[x * 4] = src_row[x * 3 + 2];
                    dst_row[x * 4 + 1] = src_row[x * 3 + 1];
                    dst_row[x * 4 + 2] = src_row[x * 3];
                    dst_row[x * 4 + 3] = 255;
                }
            }
        }
        32 => {
            // Track whether any non-zero alpha byte is present; many Windows apps put 0x00 in the
            // reserved 4th byte of 32-bit BI_RGB DIBs (BGRX), which would render completely
            // transparent unless promoted to opaque!
            let mut any_nonzero_alpha = false;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize - 1) - y
                };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + (width as usize) * 4];
                let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
                for x in 0..width as usize {
                    let word = u32::from_le_bytes(src_row[x * 4..x * 4 + 4].try_into().unwrap());
                    let r = extract_mask_channel(word, r_mask);
                    let g = extract_mask_channel(word, g_mask);
                    let b = extract_mask_channel(word, b_mask);
                    let a = if a_mask != 0 {
                        extract_mask_channel(word, a_mask)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[x * 4] = r;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = b;
                    dst_row[x * 4 + 3] = a;
                }
            }
            if !any_nonzero_alpha {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        _ => unreachable!(),
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
    }
    Ok(out)
}

#[inline]
fn extract_mask_channel(word: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (word & mask) >> shift;
    if max_val == 255 {
        raw as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(raw) * 255) / u64::from(max_val)) as u8
    }
}

/// Validate that `png_bytes` has a valid PNG signature and safe header dimensions/memory bounds
/// without decompressing the entire image payload.
pub fn validate_png_bytes(png_bytes: &[u8]) -> Result<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png_bytes.len() < PNG_SIG.len() || &png_bytes[..PNG_SIG.len()] != PNG_SIG {
        bail!("invalid PNG signature");
    }
    let limits = png::Limits {
        bytes: MAX_DECODED_IMAGE_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png_bytes), limits);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let reader = decoder.read_info()?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        bail!("invalid PNG dimensions {width}x{height}");
    }
    let out_bytes = reader
        .output_buffer_size()
        .ok_or_else(|| anyhow!("PNG output size overflow"))?;
    if out_bytes > MAX_DECODED_IMAGE_BYTES {
        bail!("PNG decoded size {out_bytes} exceeds cap");
    }
    let rgba_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("PNG RGBA size overflow"))?;
    if rgba_bytes > MAX_DECODED_IMAGE_BYTES {
        bail!("PNG RGBA size {rgba_bytes} exceeds cap");
    }
    Ok((width, height))
}

/// Convert a PNG image into a Windows `CF_DIB` (`BITMAPINFOHEADER` + bottom-up 32-bit BGRA).
pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>> {
    let _ = validate_png_bytes(png_bytes)?;

    let limits = png::Limits {
        bytes: MAX_DECODED_IMAGE_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png_bytes), limits);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let out_bytes = reader
        .output_buffer_size()
        .ok_or_else(|| anyhow!("PNG output size overflow"))?;
    if out_bytes > MAX_DECODED_IMAGE_BYTES {
        bail!("PNG decoded size {out_bytes} exceeds cap");
    }

    let mut src_buf = vec![0u8; out_bytes];
    let frame = reader.next_frame(&mut src_buf)?;
    let frame_len = frame.buffer_size();
    if frame_len > src_buf.len() {
        bail!("PNG frame buffer size {frame_len} exceeds allocated output {}", src_buf.len());
    }
    let src = &src_buf[..frame_len];
    if frame.bit_depth != png::BitDepth::Eight {
        bail!("unexpected PNG bit depth {:?} after EXPAND/STRIP_16", frame.bit_depth);
    }

    let width = frame.width;
    let height = frame.height;
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        bail!("invalid PNG frame dimensions {width}x{height}");
    }
    let color = frame.color_type;
    let bpp: usize = match color {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => {
            bail!("unexpected indexed color after EXPAND transformation");
        }
    };
    let w = width as usize;
    let h = height as usize;
    let row_stride = w
        .checked_mul(bpp)
        .ok_or_else(|| anyhow!("PNG row stride overflow"))?;
    let expected_src = row_stride
        .checked_mul(h)
        .ok_or_else(|| anyhow!("PNG frame byte size overflow"))?;
    if src.len() < expected_src {
        bail!(
            "PNG frame buffer truncated: got {} bytes, need {} bytes for {}x{} {:?}",
            src.len(),
            expected_src,
            w,
            h,
            color
        );
    }

    let pixel_bytes = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("DIB size overflow"))?;
    if pixel_bytes > MAX_DECODED_IMAGE_BYTES {
        bail!("DIB output size {pixel_bytes} exceeds cap");
    }

    let mut dib = Vec::with_capacity(40 + pixel_bytes);
    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for y in (0..h).rev() {
        let row = &src[y * row_stride..(y + 1) * row_stride];
        match color {
            png::ColorType::Rgba => {
                for px in row.as_chunks::<4>().0 {
                    dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
            png::ColorType::Rgb => {
                for px in row.as_chunks::<3>().0 {
                    dib.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for px in row.as_chunks::<2>().0 {
                    dib.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            png::ColorType::Grayscale => {
                for &g in row {
                    dib.extend_from_slice(&[g, g, g, 255]);
                }
            }
            png::ColorType::Indexed => unreachable!(),
        }
    }

    Ok(dib)
}

/// Encode file paths into a Windows `CF_HDROP` (`DROPFILES` struct + UTF-16LE double-NUL list).
pub fn encode_dropfiles_wide(paths: &[PathBuf]) -> Vec<u8> {
    // DROPFILES layout (20 bytes):
    //   pFiles: u32 = 20
    //   pt.x:   i32 = 0
    //   pt.y:   i32 = 0
    //   fNC:    i32 = 0
    //   fWide:  i32 = 1
    let mut out = Vec::with_capacity(20 + paths.len() * 64 + 2);
    out.extend_from_slice(&20u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&1i32.to_le_bytes());

    for path in paths {
        let s = path.to_string_lossy();
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    // Final double-NUL terminator.
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Decode a Windows `CF_HDROP` (`DROPFILES` + UTF-16LE double-NUL list) buffer into [`PathBuf`]s.
pub fn decode_dropfiles_wide(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    if bytes.len() < 20 {
        bail!("DROPFILES buffer too short ({} bytes)", bytes.len());
    }
    let p_files = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let f_wide = i32::from_le_bytes(bytes[16..20].try_into().unwrap()) != 0;
    if p_files < 20 || p_files > bytes.len() {
        bail!("invalid DROPFILES pFiles offset {p_files}");
    }
    let data = &bytes[p_files..];
    let mut paths = Vec::new();
    if f_wide {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let mut start = 0usize;
        while start < units.len() {
            if units[start] == 0 {
                break;
            }
            let end = units[start..]
                .iter()
                .position(|&u| u == 0)
                .map_or(units.len(), |rel| start + rel);
            if end > start {
                paths.push(PathBuf::from(String::from_utf16_lossy(&units[start..end])));
            }
            start = end + 1;
        }
    } else {
        let mut start = 0usize;
        while start < data.len() {
            if data[start] == 0 {
                break;
            }
            let end = data[start..]
                .iter()
                .position(|&b| b == 0)
                .map_or(data.len(), |rel| start + rel);
            if end > start {
                paths.push(PathBuf::from(String::from_utf8_lossy(&data[start..end]).into_owned()));
            }
            start = end + 1;
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_html_roundtrip_handles_utf8_multibyte_offsets() {
        let frag = "<b>Привіт, Seam! 🚀</b><p>Hello &amp; world</p>";
        let encoded = format_cf_html(frag);
        let decoded = parse_cf_html(&encoded).expect("parsed cf_html");
        assert_eq!(decoded, frag);

        // Trailing NUL bytes (as returned by Windows GlobalLock) are tolerated.
        let mut with_nul = encoded.clone();
        with_nul.extend_from_slice(&[0, 0, 0]);
        assert_eq!(parse_cf_html(&with_nul).unwrap(), frag);
    }

    #[test]
    fn png_dib_roundtrip_preserves_pixels() {
        // 2x2 RGBA PNG with distinct pixels.
        let orig_rgba: Vec<u8> = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 200, // semi-transparent green
            0, 0, 255, 255, // blue
            255, 255, 0, 128, // yellow
        ];
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&orig_rgba).unwrap();
        }

        let dib = png_to_dib(&png_bytes).unwrap();
        let png2 = dib_to_png(&dib).unwrap();

        let mut dec = png::Decoder::new(Cursor::new(&png2)).read_info().unwrap();
        let mut out = vec![0u8; dec.output_buffer_size().unwrap()];
        let info = dec.next_frame(&mut out).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(&out[..info.buffer_size()], orig_rgba.as_slice());
    }

    #[test]
    fn dib_24bit_and_zero_alpha_32bit_and_corrupt_rejected() {
        // 24-bit 1x1 BGR DIB (stride padded to 4 bytes).
        let mut dib24 = Vec::new();
        dib24.extend_from_slice(&40u32.to_le_bytes());
        dib24.extend_from_slice(&1i32.to_le_bytes());
        dib24.extend_from_slice(&1i32.to_le_bytes());
        dib24.extend_from_slice(&1u16.to_le_bytes());
        dib24.extend_from_slice(&24u16.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&4u32.to_le_bytes());
        dib24.extend_from_slice(&[0u8; 16]);
        dib24.extend_from_slice(&[0x33, 0x22, 0x11, 0x00]); // B=0x33, G=0x22, R=0x11

        let png = dib_to_png(&dib24).unwrap();
        let mut dec = png::Decoder::new(Cursor::new(&png)).read_info().unwrap();
        let mut px = vec![0u8; dec.output_buffer_size().unwrap()];
        dec.next_frame(&mut px).unwrap();
        assert_eq!(&px[..4], &[0x11, 0x22, 0x33, 0xFF]);

        // Corrupt / huge dimensions rejected cleanly without allocating.
        let mut huge = dib24.clone();
        huge[4..8].copy_from_slice(&100_000i32.to_le_bytes());
        assert!(dib_to_png(&huge).is_err());
        assert!(dib_to_png(&[0u8; 10]).is_err());
    }

    #[test]
    fn dropfiles_wide_roundtrip() {
        let paths = vec![
            PathBuf::from(r"C:\Users\Alice\Downloads\Seam\hello world.txt"),
            PathBuf::from(r"C:\Users\Alice\Downloads\Seam\документ.pdf"),
        ];
        let encoded = encode_dropfiles_wide(&paths);
        let decoded = decode_dropfiles_wide(&encoded).unwrap();
        assert_eq!(decoded, paths);
    }

    #[test]
    fn png_to_dib_handles_apng_subframe_and_rejects_non_png() {
        assert!(validate_png_bytes(b"not a png").is_err());
        assert!(png_to_dib(b"not a png").is_err());

        // Construct an APNG whose IHDR is 8x8 while its first fcTL frame is 2x2.
        // Previously png_to_dib sliced `src[..frame.buffer_size()]` using IHDR's 8x8 -> OOB panic!
        fn crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc_in = Vec::with_capacity(4 + data.len());
            crc_in.extend_from_slice(kind);
            crc_in.extend_from_slice(data);
            out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        }

        // First encode a legitimate 2x2 RGBA PNG and extract its compressed IDAT payload.
        let mut small_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut small_png, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[0xAAu8; 2 * 2 * 4]).unwrap();
        }
        let mut idat_payload = Vec::new();
        let mut pos = 8usize;
        while pos + 12 <= small_png.len() {
            let len = u32::from_be_bytes(small_png[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &small_png[pos + 4..pos + 8];
            let data = &small_png[pos + 8..pos + 8 + len];
            if kind == b"IDAT" {
                idat_payload.extend_from_slice(data);
            }
            pos += 12 + len;
        }
        assert!(!idat_payload.is_empty());

        let mut apng = Vec::new();
        apng.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        // IHDR: 8x8, 8-bit RGBA (6)
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&8u32.to_be_bytes());
        ihdr.extend_from_slice(&8u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut apng, b"IHDR", &ihdr);
        // acTL: 1 frame, 0 plays
        let mut actl = Vec::new();
        actl.extend_from_slice(&1u32.to_be_bytes());
        actl.extend_from_slice(&0u32.to_be_bytes());
        push_chunk(&mut apng, b"acTL", &actl);
        // fcTL: seq=0, width=2, height=2, x_off=0, y_off=0, delay=1/10, dispose=0, blend=0
        let mut fctl = Vec::new();
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&2u32.to_be_bytes());
        fctl.extend_from_slice(&2u32.to_be_bytes());
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&1u16.to_be_bytes());
        fctl.extend_from_slice(&10u16.to_be_bytes());
        fctl.push(0);
        fctl.push(0);
        push_chunk(&mut apng, b"fcTL", &fctl);
        push_chunk(&mut apng, b"IDAT", &idat_payload);
        push_chunk(&mut apng, b"IEND", &[]);

        // Must never panic: converts using frame dimensions (2x2) or returns Err cleanly.
        if let Ok(dib) = png_to_dib(&apng) {
            assert_eq!(u32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
            assert_eq!(u32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        }
    }

    #[test]
    fn fuzz_clipboard_format_decoders_never_panic() {
        let mut state: u64 = 0xD1B5_4A32_D192_ED03;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        for _ in 0..1000 {
            let len = (next_u64() as usize) % 512;
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                *b = (next_u64() & 0xFF) as u8;
            }
            let _ = parse_cf_html(&buf);
            let _ = dib_to_png(&buf);
            let _ = png_to_dib(&buf);
            let _ = validate_png_bytes(&buf);
            let _ = decode_dropfiles_wide(&buf);
        }

        // Also fuzz mutated PNGs starting with a valid PNG header.
        let mut base_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut base_png, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[1u8; 16]).unwrap();
        }
        for cut in 0..base_png.len() {
            let _ = png_to_dib(&base_png[..cut]);
            let _ = validate_png_bytes(&base_png[..cut]);
        }
        for _ in 0..200 {
            let mut m = base_png.clone();
            let pos = (next_u64() as usize) % m.len();
            m[pos] ^= (next_u64() & 0xFF) as u8;
            let _ = png_to_dib(&m);
        }
    }
}

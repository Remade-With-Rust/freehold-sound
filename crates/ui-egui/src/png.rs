//! PNG read and write with `rusty_png` (Remade With Rust): control-channel screenshots and the
//! app icon.

use std::io::Cursor;

/// Encodes straight 8-bit RGBA as PNG, with the settings `image` 0.25 used by default (fast
/// deflate, adaptive filter).
pub fn encode_rgba8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = rusty_png::Encoder::new(&mut out, width, height);
        enc.set_color(rusty_png::ColorType::Rgba);
        enc.set_depth(rusty_png::BitDepth::Eight);
        enc.set_compression(rusty_png::Compression::Fast);
        enc.set_adaptive_filter(rusty_png::AdaptiveFilterType::Adaptive);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(pixels).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Decodes a PNG of any colour type to straight 8-bit RGBA: `(width, height, pixels)`.
pub fn decode_rgba8(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut dec = rusty_png::Decoder::new(Cursor::new(data));
    // Palette to RGB(A), low bit depths to 8, tRNS to alpha, 16-bit to 8.
    dec.set_transformations(rusty_png::Transformations::EXPAND | rusty_png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        rusty_png::ColorType::Rgba => buf,
        rusty_png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        rusty_png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        rusty_png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => return Err(format!("unsupported PNG colour type {other:?}")),
    };
    if rgba.len() as u64 != u64::from(frame.width) * u64::from(frame.height) * 4 {
        return Err("PNG pixel buffer does not match its size".into());
    }
    Ok((frame.width, frame.height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_round_trips() {
        let pixels: Vec<u8> = (0..7 * 5 * 4).map(|i| (i * 37 % 256) as u8).collect();
        let png = encode_rgba8(7, 5, &pixels).unwrap();
        assert_eq!(decode_rgba8(&png).unwrap(), (7, 5, pixels));
    }
}

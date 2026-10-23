//! JPEG read and write with `rusty_jpeg` (Remade With Rust): Motion JPEG frames in movies, and the
//! synthetic Motion JPEG movies of the tests.

use rusty_jpeg::decode::{Decoder, Error, PixelFormat};

/// Decodes a JPEG of any colour type to straight 8-bit RGBA: `(width, height, pixels)`. Refuses a
/// picture over `max_pixels` before decoding it. A file cut short (often only its end-of-image
/// marker is missing) still opens, as it did with `image`.
pub(crate) fn decode_rgba8(data: &[u8], max_pixels: u64) -> Result<(u32, u32, Vec<u8>), String> {
    let run = |bytes: &[u8]| -> Result<(Vec<u8>, rusty_jpeg::decode::ImageInfo), Error> {
        let mut dec = Decoder::new(bytes);
        dec.read_info()?;
        if let Some(info) = dec.info()
            && u64::from(info.width) * u64::from(info.height) > max_pixels
        {
            return Err(Error::Format("picture too large".into()));
        }
        let pixels = dec.decode()?;
        let info = dec.info().ok_or_else(|| Error::Format("JPEG without a frame".into()))?;
        Ok((pixels, info))
    };
    let (pixels, info) = match run(data) {
        Err(Error::UnexpectedEof) => run(&[data, &[0xFF, 0xD9]].concat()),
        other => other,
    }
    .map_err(|e| e.to_string())?;
    let rgba: Vec<u8> = match info.pixel_format {
        PixelFormat::L8 => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        PixelFormat::L16 => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&p| {
                let g = (u16::from_ne_bytes(p) >> 8) as u8;
                [g, g, g, 255]
            })
            .collect(),
        PixelFormat::RGB24 => pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        // rusty_jpeg returns ink amounts (0 = no ink); convert naively to RGB, without ICC.
        PixelFormat::CMYK32 => pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[c, m, y, k]| {
                let k = 255 - u32::from(k);
                let f = |ink: u8| ((255 - u32::from(ink)) * k / 255) as u8;
                [f(c), f(m), f(y), 255]
            })
            .collect(),
    };
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err("JPEG pixel buffer does not match its size".into());
    }
    Ok((width, height, rgba))
}

/// Encodes 8-bit RGB as a baseline JPEG at `quality` (1-100).
pub(crate) fn encode_rgb8(width: u16, height: u16, rgb: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    rusty_jpeg::encode::Encoder::new(&mut out, quality.clamp(1, 100))
        .encode(rgb, width, height, rusty_jpeg::encode::ColorType::Rgb)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

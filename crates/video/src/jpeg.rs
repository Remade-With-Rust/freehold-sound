//! JPEG read and write with `rusty_jpeg` (Remade With Rust): Motion JPEG frames in movies, and the
//! synthetic Motion JPEG movies of the tests.

use rusty_jpeg::decode::{Decoder, Error, PixelFormat};

/// The header of a JPEG this reads, once `read_info` has succeeded: the layouts rusty_jpeg 0.4.7
/// decoded, plus arithmetic coding at 8 bits. Samples wider than 8 bits stay where 0.4.7 left them:
/// lossless grey is read (`L16`), and 12-bit DCT, wide lossless colour and two-component lossless
/// are refused, as before.
fn jpeg_takes(dec: &Decoder<&[u8]>) -> Result<rusty_jpeg::decode::ImageInfo, Error> {
    use rusty_jpeg::decode::{CodingProcess, UnsupportedFeature};
    let frame = dec.frame_header().ok_or_else(|| Error::Format("JPEG header without a frame".into()))?;
    if frame.precision > 8 && (frame.coding_process != CodingProcess::Lossless || frame.components != 1) {
        return Err(Error::Unsupported(UnsupportedFeature::SamplePrecision(frame.precision)));
    }
    dec.info().ok_or(Error::Unsupported(UnsupportedFeature::ComponentCount(frame.components)))
}

/// rusty_jpeg 0.4.9 and later recover every damaged stream, as libjpeg-turbo does, and list what
/// they repaired. A movie frame keeps what it opened with 0.4.7: a frame cut short still opens
/// (0.4.7 with the end-of-image retry below), and so does a scan that ends early or stray bytes
/// between segments (0.4.7 read past both without a word). Anything else, a bad Huffman or
/// arithmetic code, restart markers out of step or a component with no scan at all, refuses the
/// frame, as 0.4.7 did.
fn jpeg_damage_kept(dec: &Decoder<&[u8]>) -> Result<(), Error> {
    use rusty_jpeg::decode::Warning;
    match dec.warnings().iter().find(|w| !matches!(w, Warning::Truncated | Warning::SegmentEndedEarly | Warning::ExtraneousBytes)) {
        Some(w) => Err(Error::Format(format!("damaged JPEG: {w}"))),
        None => Ok(()),
    }
}

/// Decodes a JPEG of any colour type to straight 8-bit RGBA: `(width, height, pixels)`. Refuses a
/// picture over `max_pixels` before decoding it. A file cut short (often only its end-of-image
/// marker is missing) still opens, as it did with `image`; other damage refuses the picture, as it
/// did with rusty_jpeg 0.4.7 (see [`jpeg_damage_kept`]).
pub(crate) fn decode_rgba8(data: &[u8], max_pixels: u64) -> Result<(u32, u32, Vec<u8>), String> {
    let run = |bytes: &[u8]| -> Result<(Vec<u8>, rusty_jpeg::decode::ImageInfo), Error> {
        // Not strict: damage is decoded and then judged by `jpeg_damage_kept`.
        let mut dec = Decoder::new(bytes);
        dec.read_info()?;
        let info = jpeg_takes(&dec)?;
        if u64::from(info.width) * u64::from(info.height) > max_pixels {
            return Err(Error::Format("picture too large".into()));
        }
        let pixels = dec.decode()?;
        jpeg_damage_kept(&dec)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_jpeg::decode::Warning;

    const MAX: u64 = 1 << 24;

    /// A 64×64 colour gradient as JPEG, with a restart marker after every MCU when `restart`.
    fn jpeg(restart: bool) -> Vec<u8> {
        let mut rgb = Vec::new();
        for y in 0..64u32 {
            for x in 0..64u32 {
                rgb.extend_from_slice(&[(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]);
            }
        }
        let mut out = Vec::new();
        let mut enc = rusty_jpeg::encode::Encoder::new(&mut out, 90);
        if restart {
            enc.set_restart_interval(1);
        }
        enc.encode(&rgb, 64, 64, rusty_jpeg::encode::ColorType::Rgb).unwrap();
        out
    }

    /// Offsets of the first SOS marker and of the first byte of its entropy-coded data.
    fn first_scan(j: &[u8]) -> (usize, usize) {
        let sos = j.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        (sos, sos + 2 + usize::from(u16::from_be_bytes([j[sos + 2], j[sos + 3]])))
    }

    /// What rusty_jpeg says about `data` on its own (it recovers by default).
    fn rusty_warnings(data: &[u8]) -> Vec<Warning> {
        let mut dec = Decoder::new(data);
        dec.decode().expect("rusty_jpeg recovers it");
        dec.warnings().to_vec()
    }

    #[test]
    fn a_frame_cut_short_or_with_stray_bytes_still_opens_as_with_rusty_jpeg_0_4_7() {
        let whole = jpeg(false);
        let picture = decode_rgba8(&whole, MAX).unwrap();
        assert!(whole.ends_with(&[0xFF, 0xD9]));
        // Only the end-of-image marker missing: the same picture.
        let no_eoi = &whole[..whole.len() - 2];
        assert!(rusty_warnings(no_eoi).contains(&Warning::Truncated));
        assert_eq!(decode_rgba8(no_eoi, MAX).unwrap(), picture);
        // Cut in the middle of the scan: opens at full size.
        let (sos, data) = first_scan(&whole);
        let cut = &whole[..data + (whole.len() - data) / 2];
        assert!(rusty_warnings(cut).contains(&Warning::Truncated));
        let (w, h, _) = decode_rgba8(cut, MAX).unwrap();
        assert_eq!((w, h), (64, 64));
        // Bytes between two segments: skipped, the same picture.
        let stray = [&whole[..sos], &[0x5A; 16][..], &whole[sos..]].concat();
        assert!(rusty_warnings(&stray).contains(&Warning::ExtraneousBytes));
        assert_eq!(decode_rgba8(&stray, MAX).unwrap(), picture);
    }

    #[test]
    fn a_corrupt_frame_is_refused_as_with_rusty_jpeg_0_4_7_though_rusty_jpeg_recovers_it() {
        // Entropy data of all one bits: no Huffman code is all ones.
        let whole = jpeg(false);
        let (_, data) = first_scan(&whole);
        let mut bad_code = whole.clone();
        for i in (data + 8..data + 40).step_by(2) {
            bad_code[i] = 0xFF;
            bad_code[i + 1] = 0x00;
        }
        assert!(rusty_warnings(&bad_code).contains(&Warning::BadHuffmanCode));
        assert!(decode_rgba8(&bad_code, MAX).is_err());
        // The first two restart markers swapped.
        let mut swapped = jpeg(true);
        let (_, data) = first_scan(&swapped);
        let rst: Vec<usize> = (data..swapped.len() - 1).filter(|&i| swapped[i] == 0xFF && (0xD0..=0xD7).contains(&swapped[i + 1])).take(2).collect();
        assert_eq!(rst.len(), 2);
        swapped.swap(rst[0] + 1, rst[1] + 1);
        assert!(rusty_warnings(&swapped).contains(&Warning::RestartMarkerMismatch));
        assert!(decode_rgba8(&swapped, MAX).is_err());
    }
}

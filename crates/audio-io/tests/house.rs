//! The Remade With Rust decode path (`house`): files built with the house encoders route to it,
//! decode to the right length and values, and survive damage the way symphonia's path did.

use soundcraft_audio_io::{AudioBuffer, BitDepth, EncodeOptions, FileFormat, SampleFormat, decode, encode, probe};

#[test]
fn ima_adpcm_wav_decodes_to_its_frames() {
    use rusty_esp_audio_core::codec::{adpcm_ima, wav};
    let (rate, fpb, blocks) = (22_050u32, 505usize, 40usize);
    let frames = fpb * blocks;
    let pcm: Vec<i16> = (0..frames)
        .flat_map(|i| {
            let s = ((i as f64 * 0.05).sin() * 8000.0) as i16;
            [s, s / 2]
        })
        .collect();
    let mut enc = adpcm_ima::Encoder::ffmpeg_compatible(2, fpb).unwrap();
    let mut data = vec![0u8; enc.block_align() * blocks];
    for (block, out) in pcm.chunks_exact(fpb * 2).zip(data.chunks_exact_mut(enc.block_align())) {
        let bytes: Vec<u8> = block.iter().flat_map(|s| s.to_le_bytes()).collect();
        enc.encode_block(&bytes, out).unwrap();
    }
    let header = wav::WavHeader::ima_adpcm(rate, 2, enc.block_align() as u16, fpb as u16, data.len() as u32, frames as u32);
    let mut file = vec![0u8; header.len()];
    header.write(&mut file).unwrap();
    file.extend_from_slice(&data);

    let info = probe(&file, None).unwrap();
    assert_eq!(
        (info.format, info.sample_format, info.sample_rate, info.channels, info.frames),
        (FileFormat::Wav, SampleFormat::Compressed, rate, 2, frames as u64)
    );
    let (_, buf) = decode(&file, None).unwrap();
    assert_eq!((buf.frames(), buf.num_channels()), (frames, 2));
    // ADPCM is lossy: on average well within 1% of full scale of the input.
    let err: f32 = buf.channels[0].iter().zip(pcm.iter().step_by(2)).map(|(&y, &x)| (y - f32::from(x) / 32768.0).abs()).sum::<f32>() / frames as f32;
    assert!(err < 0.005, "{err}");
}

#[test]
fn mp3_decodes_every_audio_frame() {
    let (rate, n) = (44_100u32, 44_100usize);
    let pcm: Vec<f32> = (0..n).flat_map(|i| [((i as f32) * 0.02).sin() * 0.5, ((i as f32) * 0.03).sin() * 0.5]).collect();
    let mut enc = rusty_mp3::Mp3Encoder::new(rusty_mp3::Mp3EncoderConfig { bitrate_kbps: 128, vbr_quality: None });
    enc.push_pcm_f32(&pcm, 2, rate).unwrap();
    enc.finish();
    let mut file = Vec::new();
    let mut packets = 0u64;
    while let Ok(p) = enc.next_packet() {
        file.extend_from_slice(&p);
        packets += 1;
    }
    let (info, buf) = decode(&file, Some("mp3")).unwrap();
    assert_eq!((info.format, info.sample_format, info.sample_rate, buf.num_channels()), (FileFormat::Mp3, SampleFormat::Compressed, rate, 2));
    // The encoder's first packet is its Info frame, which is a tag, not audio. Without a LAME
    // delay, nothing else is trimmed.
    assert_eq!(&file[36..40], b"Info");
    assert_eq!(buf.frames() as u64, (packets - 1) * 1152);
    assert!(buf.channels[0].iter().any(|&x| x.abs() > 0.3));
}

#[test]
fn a_damaged_flac_frame_is_skipped_and_the_rest_decodes() {
    let n = 48_000 * 4;
    let mut x = 1u32;
    let mut noise = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((x >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.5
    };
    let buf = AudioBuffer { sample_rate: 48_000, channels: (0..2).map(|_| (0..n).map(|_| noise()).collect()).collect() };
    let opts = EncodeOptions { format: FileFormat::Flac, bit_depth: BitDepth::Int16, ..EncodeOptions::default() };
    let good = encode(&buf, &opts).unwrap();
    let (_, clean) = decode(&good, None).unwrap();
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    for b in &mut bad[mid..mid + 16] {
        *b ^= 0x5A;
    }
    let (info, out) = decode(&bad, None).unwrap();
    let lost = clean.frames() - out.frames();
    assert!(lost > 0 && lost <= 2 * 4608, "{lost}");
    assert_eq!(info.frames, out.frames() as u64);
    // Everything after the damaged frame is intact, in place.
    let tail = 10_000;
    assert_eq!(out.channels[1][out.frames() - tail..], clean.channels[1][clean.frames() - tail..]);
    assert_eq!(out.channels[0][..tail], clean.channels[0][..tail]);
}

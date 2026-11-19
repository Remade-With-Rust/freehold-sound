//! The Remade With Rust decode path (`house`): files built with the house encoders route to it,
//! decode to the right length and values, and survive damage the way the old symphonia path did.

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
    while let Ok(p) = enc.next_packet() {
        file.extend_from_slice(&p);
    }
    let (info, buf) = decode(&file, Some("mp3")).unwrap();
    assert_eq!((info.format, info.sample_format, info.sample_rate, buf.num_channels()), (FileFormat::Mp3, SampleFormat::Compressed, rate, 2));
    // The encoder's first packet is a LAME-style Info tag, not audio, carrying the encoder delay
    // and end padding (rusty_mp3 1.0.5); the gapless trims give back exactly the input's frames,
    // as FFmpeg does.
    assert_eq!(&file[36..40], b"Info");
    assert_eq!(buf.frames(), n);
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

/// One Ogg page holding `packet` whole, with its CRC.
fn ogg_page(out: &mut Vec<u8>, flags: u8, granule: u64, seq: u32, packet: &[u8]) {
    let start = out.len();
    out.extend_from_slice(b"OggS\0");
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&7u32.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.push((packet.len() / 255 + 1) as u8);
    out.extend(std::iter::repeat_n(255u8, packet.len() / 255));
    out.push((packet.len() % 255) as u8);
    out.extend_from_slice(packet);
    let crc = out[start..]
        .iter()
        .fold(0u32, |c, &x| (0..8).fold(c ^ (u32::from(x) << 24), |c, _| if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04c1_1db7 } else { c << 1 }));
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

/// A stereo tone of `n` frames encoded with the house Vorbis encoder, one packet per Ogg page, and
/// where each page starts. The granule positions are counted as libvorbis counts them (the first
/// audio packet decodes to nothing; the encoder's own count starts a packet earlier), and the last
/// page ends the stream `padding` frames before the end of its packet.
fn ogg_vorbis(n: usize, padding: u64) -> (Vec<f32>, Vec<u8>, Vec<usize>, u64) {
    let pcm: Vec<f32> = (0..n).flat_map(|i| [((i as f32) * 0.02).sin() * 0.4, ((i as f32) * 0.031).sin() * 0.4]).collect();
    let mut enc = rff_codec_vorbis::rusty_vorbis::VorbisEncoder::default();
    enc.push_pcm_f32(&pcm, 2, 44_100).unwrap();
    enc.finish();
    let mut packets = Vec::new();
    while let Ok(p) = enc.next_packet() {
        packets.push(p);
    }
    let (mut file, mut starts) = (Vec::new(), Vec::new());
    let (last, first_audio) = (packets.len() - 1, packets[3].duration);
    let end = (packets[last].pts - first_audio) as u64 - padding;
    for (i, p) in packets.iter().enumerate() {
        starts.push(file.len());
        let (flags, granule) = match i {
            0 => (2, 0),
            1 | 2 => (0, 0),
            _ if i == last => (4, end),
            _ => (0, (p.pts - first_audio) as u64),
        };
        ogg_page(&mut file, flags, granule, i as u32, &p.data);
    }
    (pcm, file, starts, end)
}

#[test]
fn ogg_vorbis_decodes_to_its_final_granule() {
    let (_, untrimmed, _, whole) = ogg_vorbis(44_100, 0);
    let (_, all) = decode(&untrimmed, Some("ogg")).unwrap();
    assert_eq!(all.frames() as u64, whole);
    // The end-of-stream page says the last 300 frames are the encoder's padding: they go.
    let (pcm, file, _, end) = ogg_vorbis(44_100, 300);
    assert_eq!(end, whole - 300);
    let info = probe(&file, Some("ogg")).unwrap();
    assert_eq!(
        (info.format, info.sample_format, info.sample_rate, info.channels, info.frames),
        (FileFormat::Ogg, SampleFormat::Compressed, 44_100, 2, end)
    );
    let (_, buf) = decode(&file, Some("ogg")).unwrap();
    assert_eq!((buf.frames() as u64, buf.num_channels()), (end, 2));
    assert_eq!(buf.channels[0][..], all.channels[0][..end as usize]);
    // Lossy, and the encoder starts its output a block late, so compare the tone's level: the
    // mean of |x| of a 0.4 sine is about 0.255.
    let level = |x: &mut dyn Iterator<Item = f32>| x.map(f32::abs).sum::<f32>() / end as f32;
    let (want, got) = (level(&mut pcm.iter().skip(1).step_by(2).take(end as usize).copied()), level(&mut buf.channels[1].iter().copied()));
    assert!((got - want).abs() < 0.1 * want, "{got} vs {want}");
}

#[test]
fn an_ogg_vorbis_page_cut_short_is_left_out() {
    let (_, file, starts, _) = ogg_vorbis(44_100, 0);
    let cut = starts[starts.len() - 3];
    let (_, whole_pages) = decode(&file[..cut], Some("ogg")).unwrap();
    let (_, cut_short) = decode(&file[..cut + 40], Some("ogg")).unwrap();
    assert!(whole_pages.frames() > 30_000);
    assert_eq!(cut_short.channels, whole_pages.channels);
}

#[test]
fn an_ogg_vorbis_page_failing_its_crc_is_dropped_without_a_burst() {
    let (_, mut file, starts, _) = ogg_vorbis(44_100, 0);
    let peak = |b: &AudioBuffer| b.channels.iter().flatten().fold(0f32, |m, x| m.max(x.abs()));
    let (_, clean) = decode(&file, Some("ogg")).unwrap();
    // Damage a page's audio: its CRC no longer matches, and rff-format-ogg drops the page (and so
    // its one packet) and reads on from the next page, as FFmpeg does.
    let at = starts[starts.len() / 2] + 40;
    file[at] ^= 0x5A;
    let (info, buf) = decode(&file, Some("ogg")).unwrap();
    assert_eq!((info.channels, buf.num_channels()), (2, 2));
    assert!(buf.frames() > 30_000, "{}", buf.frames());
    // The damaged bytes are never decoded as audio. The dropped packet leaves a seam where two
    // windowed blocks overlap without their partners, at most twice the tone's peak.
    assert!(peak(&buf) < 2.0 * peak(&clean), "{} vs {}", peak(&buf), peak(&clean));
}

/// The formats symphonia used to read for Sound come from the house readers now.
fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn pcm_in_caf_and_matroska_is_sample_exact() {
    // All three fixtures hold the same 0.1 s of 16-bit PCM at 8 kHz (see fixtures/README.md); the
    // AIFF-C one is read by the native reader.
    let (caf_info, caf) = decode(&fixture("tone.caf"), None).unwrap();
    let (mkv_info, mkv) = decode(&fixture("tone.mkv"), None).unwrap();
    let (_, aifc) = decode(&fixture("tone.aifc"), None).unwrap();
    assert_eq!((caf_info.format, caf_info.sample_format, caf.frames()), (FileFormat::Caf, SampleFormat::Int16, 800));
    assert_eq!((mkv_info.sample_format, mkv.frames()), (SampleFormat::Int16, 800));
    assert_eq!(caf, aifc);
    assert_eq!(mkv, aifc);
}

#[test]
fn g711_wav_decodes_by_the_table() {
    let wav = |tag: u16, data: &[u8]| {
        let fmt = [&tag.to_le_bytes()[..], &1u16.to_le_bytes(), &8_000u32.to_le_bytes(), &8_000u32.to_le_bytes(), &1u16.to_le_bytes(), &8u16.to_le_bytes(), &0u16.to_le_bytes()].concat();
        let body = [&b"WAVE"[..], b"fmt ", &(fmt.len() as u32).to_le_bytes(), &fmt, b"data", &(data.len() as u32).to_le_bytes(), data].concat();
        [&b"RIFF"[..], &(body.len() as u32).to_le_bytes(), &body].concat()
    };
    // A-law 0xD5 / 0x55 are +8 / -8; µ-law 0xFF is 0, 0x80 / 0x00 are +32124 / -32124 (G.711).
    let (info, alaw) = decode(&wav(6, &[0xD5, 0x55]), None).unwrap();
    assert_eq!((info.format, info.sample_format), (FileFormat::Wav, SampleFormat::Compressed));
    assert_eq!(alaw.channels[0], vec![8.0 / 32_768.0, -8.0 / 32_768.0]);
    let (_, mulaw) = decode(&wav(7, &[0xFF, 0x80, 0x00]), None).unwrap();
    assert_eq!(mulaw.channels[0], vec![0.0, 32_124.0 / 32_768.0, -32_124.0 / 32_768.0]);
}

#[test]
fn mpeg_layer_1_and_2_decode() {
    let (info, mp2) = decode(&fixture("tone.mp2"), None).unwrap();
    assert_eq!((info.format, info.sample_rate, info.channels), (FileFormat::Mp3, 24_000, 1));
    assert!(mp2.frames() >= 2_400, "{}", mp2.frames());
    // Four silent Layer I frames of 384 samples.
    let (info, mp1) = decode(&fixture("silence.mp1"), None).unwrap();
    assert_eq!((info.sample_rate, mp1.frames()), (32_000, 4 * 384));
    assert!(mp1.channels[0].iter().all(|&x| x == 0.0));
}

/// An AIFF-C with `samples` (16-bit big-endian, or 32-bit little-endian for `23ni`) under `comp`.
fn aifc(comp: &[u8; 4], bits: u16, data: &[u8], frames: u32) -> Vec<u8> {
    let mut comm = [&1u16.to_be_bytes()[..], &frames.to_be_bytes(), &bits.to_be_bytes()].concat();
    comm.extend_from_slice(&[0x40, 0x0B, 0xFA, 0, 0, 0, 0, 0, 0, 0]); // 8000 Hz, 80-bit extended
    comm.extend_from_slice(comp);
    comm.extend_from_slice(&[0, 0]);
    let ssnd = [&[0u8; 8][..], data].concat();
    let body = [&b"AIFC"[..], b"COMM", &(comm.len() as u32).to_be_bytes(), &comm, b"SSND", &(ssnd.len() as u32).to_be_bytes(), &ssnd].concat();
    [&b"FORM"[..], &(body.len() as u32).to_be_bytes(), &body].concat()
}

#[test]
fn aifc_spellings_symphonia_took_still_decode() {
    let be16: Vec<u8> = [16_384i16, -8_192].iter().flat_map(|v| v.to_be_bytes()).collect();
    let (info, buf) = decode(&aifc(b"none", 16, &be16, 2), None).unwrap();
    assert_eq!((info.format, info.sample_rate, buf.channels[0].clone()), (FileFormat::Aiff, 8_000, vec![0.5, -0.25]));
    let le32: Vec<u8> = [1i32 << 30, -(1 << 29)].iter().flat_map(|v| v.to_le_bytes()).collect();
    let (_, buf) = decode(&aifc(b"23ni", 32, &le32, 2), None).unwrap();
    assert_eq!(buf.channels[0], vec![0.5, -0.25]);
}

#[test]
fn mpeg_audio_in_caf_decodes_like_the_raw_stream() {
    // tone.mp2: three 192-byte MPEG-2 Layer II frames of 1152 samples.
    let mp2 = fixture("tone.mp2");
    let (_, raw) = decode(&mp2, None).unwrap();
    let mut caf = b"caff\0\x01\0\0desc".to_vec();
    caf.extend_from_slice(&32i64.to_be_bytes());
    caf.extend_from_slice(&24_000f64.to_be_bytes());
    caf.extend_from_slice(b".mp2");
    for v in [0u32, 0, 1152, 1, 0] {
        caf.extend_from_slice(&v.to_be_bytes());
    }
    let table = [&3i64.to_be_bytes()[..], &3456i64.to_be_bytes(), &[0; 8], &[0x81, 0x40, 0x81, 0x40, 0x81, 0x40]].concat();
    caf.extend_from_slice(b"pakt");
    caf.extend_from_slice(&(table.len() as i64).to_be_bytes());
    caf.extend_from_slice(&table);
    caf.extend_from_slice(b"data");
    caf.extend_from_slice(&(4 + mp2.len() as i64).to_be_bytes());
    caf.extend_from_slice(&[0; 4]);
    caf.extend_from_slice(&mp2);
    let (info, buf) = decode(&caf, None).unwrap();
    assert_eq!((info.format, info.sample_rate), (FileFormat::Caf, 24_000));
    assert_eq!(buf, raw);
}

#[test]
fn one_whole_mpeg_frame_before_a_cut_off_one_decodes() {
    // tone.mp2: three 192-byte MPEG-2 Layer II frames; cut inside the second, as a file truncated
    // at 60%. The whole first frame decodes (1152 samples), as symphonia read it.
    let mp2 = fixture("tone.mp2");
    let (_, whole) = decode(&mp2, None).unwrap();
    let (info, cut) = decode(&mp2[..192 + 153], None).unwrap();
    assert_eq!((info.format, info.sample_rate, cut.frames()), (FileFormat::Mp3, 24_000, 1152));
    assert_eq!(cut.channels[0], whole.channels[0][..1152]);
}

/// A CAF holding `frames` (FLAC frames, `fpp` samples each) under `desc` `flac`, with `cookie`.
fn flac_caf(cookie: &[u8], frames: &[&[u8]], fpp: u32, channels: u32, rate: f64) -> Vec<u8> {
    let mut caf = b"caff\0\x01\0\0desc".to_vec();
    caf.extend_from_slice(&32i64.to_be_bytes());
    caf.extend_from_slice(&rate.to_be_bytes());
    caf.extend_from_slice(b"flac");
    for v in [0u32, 0, fpp, channels, 0] {
        caf.extend_from_slice(&v.to_be_bytes());
    }
    caf.extend_from_slice(b"kuki");
    caf.extend_from_slice(&(cookie.len() as i64).to_be_bytes());
    caf.extend_from_slice(cookie);
    // The packet table: sizes as BER varints.
    let mut table = [&(frames.len() as i64).to_be_bytes()[..], &(frames.len() as i64 * i64::from(fpp)).to_be_bytes(), &[0; 8]].concat();
    for f in frames {
        let mut n = f.len();
        let mut v = vec![(n & 0x7F) as u8];
        n >>= 7;
        while n > 0 {
            v.insert(0, 0x80 | (n & 0x7F) as u8);
            n >>= 7;
        }
        table.extend_from_slice(&v);
    }
    caf.extend_from_slice(b"pakt");
    caf.extend_from_slice(&(table.len() as i64).to_be_bytes());
    caf.extend_from_slice(&table);
    let data = frames.concat();
    caf.extend_from_slice(b"data");
    caf.extend_from_slice(&(4 + data.len() as i64).to_be_bytes());
    caf.extend_from_slice(&[0; 4]);
    caf.extend_from_slice(&data);
    caf
}

#[test]
fn flac_in_caf_decodes_like_the_flac_file() {
    // Three 4096-sample frames (the encoder's fixed block size), stereo 16-bit.
    let n = 3 * 4096;
    let buf = AudioBuffer { sample_rate: 44_100, channels: (0..2).map(|c| (0..n).map(|i| ((i * (c + 3)) as f32 * 0.01).sin() * 0.5).collect()).collect() };
    let flac = encode(&buf, &EncodeOptions { format: FileFormat::Flac, bit_depth: BitDepth::Int16, ..EncodeOptions::default() }).unwrap();
    let (_, want) = decode(&flac, None).unwrap();
    // The metadata blocks after `fLaC` (STREAMINFO is the only one, and the last), then the frames:
    // each starts with the fixed-blocksize sync and its frame number (< 128: one byte).
    let si_end = 4 + 4 + 34;
    assert_eq!(flac[4] & 0x7F, 0);
    let starts: Vec<usize> = (0..3u8).map(|k| (si_end..flac.len() - 4).find(|&p| flac[p] == 0xFF && flac[p + 1] == 0xF8 && flac[p + 4] == k && (k > 0 || p == si_end)).unwrap()).collect();
    let frames: Vec<&[u8]> = (0..3).map(|k| &flac[starts[k]..*starts.get(k + 1).unwrap_or(&flac.len())]).collect();
    let blocks = &flac[4..si_end];
    let mut dfla = (12 + blocks.len() as u32).to_be_bytes().to_vec();
    dfla.extend_from_slice(b"dfLa\0\0\0\0");
    dfla.extend_from_slice(blocks);
    // The cookie openings `rff-format-caf` takes: a `dfLa` box, a `fLaC` marker, bare blocks.
    for cookie in [dfla, [&b"fLaC"[..], blocks].concat(), blocks.to_vec()] {
        let caf = flac_caf(&cookie, &frames, 4096, 2, 44_100.0);
        let (info, got) = decode(&caf, None).unwrap();
        assert_eq!((info.format, info.sample_format, info.sample_rate, info.channels), (FileFormat::Caf, SampleFormat::Int16, 44_100, 2));
        assert_eq!(got, want);
    }
}

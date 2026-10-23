//! Decoding with the Remade With Rust codecs, for the formats they cover:
//!
//! * FLAC: `rusty_flac`;
//! * MP3 (MPEG-1/2/2.5 Layer III): `rusty_mp3`;
//! * AAC in ADTS, MP4/M4A and Matroska: `rusty_aac` (MP4 demuxed by `rff-format-mp4`);
//! * Opus in Ogg and Matroska/WebM: `rusty-opus` (symphonia 0.5 has no Opus decoder);
//! * Vorbis in Ogg and Matroska/WebM: `rusty_vorbis`, through `rff-codec-vorbis`, which outputs
//!   what FFmpeg's decoder does: `f32`, more than two channels in WAV order, and an Ogg stream
//!   trimmed to its final granule position;
//! * IMA ADPCM in WAV: `rusty_esp_audio-core`.
//!
//! [`route`] decides which files come here. Everything else stays on symphonia (`symph`): ALAC,
//! CAF, MP1/MP2, MS ADPCM, A-law/µ-law and other compressed WAV and AIFF-C, FLAC in Ogg, AAC in
//! CAF, MP3 in MP4, Opus with more than two channels, and any covered format whose first frame
//! isn't where these readers expect it or that a house decoder rejects.
//!
//! The results follow symphonia's (`symph`) conventions, so a file decodes to the same samples
//! either way: planar `f32` at full scale, non-finite samples as 0, MP3 trimmed by its LAME tag and
//! Xing frame count, the same `AudioInfo` fields and the same limits. Vorbis is the exception: it
//! follows FFmpeg (WAV channel order, Ogg end trim), where symphonia kept Vorbis order and the
//! encoder's end padding. Decoders are third-party-free Rust, but a panic inside one still becomes
//! an error.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use rff_core::{CodecId, Error as RffError, Frame, MediaType, Packet, SampleFormat as RffSampleFormat};
use rff_format::{Demuxer, FormatRegistry, Stream};

use crate::pcm::{MAX_DECODE_SAMPLES, be_u16, be_u32, le_u32, le_u64};
use crate::{AudioBuffer, AudioError, AudioInfo, FileFormat, Result, SampleFormat};

/// Container and codec of a file the house decoders read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// FLAC whose `fLaC` marker is at this offset (after an ID3v2 tag, if any).
    Flac(usize),
    /// MPEG audio Layer III whose first frame is at this offset.
    Mp3(usize),
    /// Raw AAC in ADTS frames from this offset.
    Adts(usize),
    /// AAC in MP4 / M4A.
    Mp4,
    /// FLAC, MP3, AAC, Vorbis or Opus in Matroska / WebM.
    Matroska,
    /// Vorbis in Ogg.
    OggVorbis,
    /// Opus in Ogg.
    OggOpus,
    /// IMA ADPCM in WAV.
    ImaWav,
}

/// Which house reader handles `b`, or `None` for symphonia.
pub(crate) fn route(b: &[u8]) -> Option<Route> {
    let at = crate::id3v2_len(b).filter(|&n| n < b.len()).unwrap_or(0);
    let s = b.get(at..)?;
    if s.starts_with(b"fLaC") {
        return Some(Route::Flac(at));
    }
    if at == 0 {
        if s.starts_with(b"OggS") {
            return ogg_codec(s);
        }
        if s.get(4..8) == Some(b"ftyp") {
            return mp4_is_aac(s).then_some(Route::Mp4);
        }
        if s.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return Some(Route::Matroska);
        }
        if s.starts_with(b"RIFF") {
            return is_ima_wav(s).then_some(Route::ImaWav);
        }
    }
    if rusty_aac::is_adts(s) && rusty_aac::parse_adts(s).is_ok() {
        return Some(Route::Adts(at));
    }
    let h = mpeg_header(s)?;
    (h.layer == 3).then_some(Route::Mp3(at))
}

/// Run `f`, turning a panic inside a decoder into an error.
fn guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(AudioError::Malformed("decoder failed on malformed input".into())))
}

/// The header information of a file: what [`probe`] reports, with `frames` 0 when the header
/// doesn't say (then the file is decoded to count them, as symphonia does).
pub(crate) fn probe(b: &[u8], route: Route, detected: FileFormat) -> Option<Result<AudioInfo>> {
    guarded(|| {
        let Some(head) = open(b, route, detected)? else { return Ok(None) };
        if head.info.frames > 0 && head.info.channels > 0 {
            return Ok(Some(head.info));
        }
        Ok(run(b, head, true)?.map(|(info, _)| info))
    })
    .transpose()
}

/// Decode the whole file, or `None` when it turns out to hold a codec the house decoders lack.
pub(crate) fn decode(b: &[u8], route: Route, detected: FileFormat) -> Option<Result<(AudioInfo, AudioBuffer)>> {
    guarded(|| {
        let Some(head) = open(b, route, detected)? else { return Ok(None) };
        run(b, head, false)
    })
    .transpose()
}

/// A file opened for decoding: its header info and what decodes it.
struct Head {
    info: AudioInfo,
    kind: Kind,
}

enum Kind {
    /// A FLAC stream without audio frames, which symphonia's reader refused (see `flac`).
    Empty,
    Flac {
        at: usize,
    },
    Mp3 {
        at: usize,
        skip: u64,
        keep: Option<u64>,
    },
    Adts {
        at: usize,
    },
    /// A demuxed container (MP4, Matroska, Ogg) and the stream to decode.
    Demuxed {
        demux: Box<dyn Demuxer>,
        stream: Box<Stream>,
        bounds: Option<OggBounds>,
        /// Frames to drop from the end: a Matroska Vorbis track's `DiscardPadding`, which FFmpeg
        /// applies (`rff-format-mkv` doesn't report it).
        end_trim: u64,
    },
    Ima,
}

fn malformed(e: impl std::fmt::Display) -> AudioError {
    AudioError::Malformed(e.to_string())
}

fn rff_err(e: RffError) -> AudioError {
    match e {
        RffError::Unsupported(m) => AudioError::Unsupported(m),
        RffError::Unimplemented(m) => AudioError::Unsupported(m.to_string()),
        other => AudioError::Malformed(other.to_string()),
    }
}

/// `detected` unless it is `Other`; then the family of the codec, as `symph` names it.
fn format_of(codec: CodecId, detected: FileFormat) -> FileFormat {
    if detected != FileFormat::Other {
        return detected;
    }
    match codec {
        CodecId::Flac => FileFormat::Flac,
        CodecId::Mp3 => FileFormat::Mp3,
        CodecId::Aac => FileFormat::Aac,
        CodecId::Vorbis => FileFormat::Ogg,
        _ => FileFormat::Other,
    }
}

/// The stored sample format of a lossless stream of `bits` bits.
fn int_format(bits: u32) -> SampleFormat {
    match bits {
        1..=8 => SampleFormat::Int8,
        9..=16 => SampleFormat::Int16,
        17..=24 => SampleFormat::Int24,
        25..=32 => SampleFormat::Int32,
        _ => SampleFormat::Compressed,
    }
}

fn info(format: FileFormat, sample_format: SampleFormat, sample_rate: u32, channels: u16, frames: u64) -> Result<AudioInfo> {
    if sample_rate == 0 {
        return Err(AudioError::Malformed("unknown sample rate".into()));
    }
    Ok(AudioInfo { format, sample_format, sample_rate, channels, frames, bwf: None })
}

/// Read the header, and check what `symph` checked before decoding.
fn open(b: &[u8], route: Route, detected: FileFormat) -> Result<Option<Head>> {
    Ok(Some(match route {
        Route::Flac(at) => {
            crate::flac::check_metadata(b, at)?;
            if let Some(info) = crate::flac::empty_stream_info(b, at) {
                return Ok(Some(Head { info, kind: Kind::Empty }));
            }
            if flac_audio_start(b, at).is_none_or(|start| start >= b.len()) {
                return Err(AudioError::Malformed("FLAC stream without audio frames".into()));
            }
            let dec = rusty_flac::Decoder::new(b.get(at..).unwrap_or_default()).map_err(malformed)?;
            let si = dec.streaminfo();
            let channels = u16::try_from(si.channels).map_err(|_| AudioError::Unsupported("too many channels".into()))?;
            let info = info(format_of(CodecId::Flac, detected), int_format(si.bits_per_sample), si.sample_rate, channels, si.total_samples)?;
            Head { info, kind: Kind::Flac { at } }
        }
        Route::Mp3(at) => {
            let s = b.get(at..).unwrap_or_default();
            let h = mpeg_header(s).ok_or_else(|| AudioError::Malformed("no MPEG audio frame".into()))?;
            let frame = s.get(..h.frame_len.min(s.len())).unwrap_or_default();
            // Symphonia drops a leading Xing/Info or VBRI frame, which rusty_mp3 decodes as one
            // frame of silence, then trims by the LAME tag and to the frame count the tag gives.
            let (frames, skip, keep) = match (xing(frame, &h), vbri_frames(frame, &h)) {
                (Some(x), _) => {
                    let total = x.frames.map(|n| u64::from(n).saturating_mul(h.spf));
                    let keep = total.and_then(|t| t.checked_sub(u64::from(x.delay) + u64::from(x.padding)));
                    (keep.unwrap_or(0), h.spf + u64::from(x.delay), keep)
                }
                (None, Some(n)) => {
                    let total = u64::from(n).saturating_mul(h.spf);
                    (total, h.spf, Some(total))
                }
                (None, None) => (0, 0, None),
            };
            let info = info(format_of(CodecId::Mp3, detected), SampleFormat::Compressed, h.sample_rate, h.channels, frames)?;
            Head { info, kind: Kind::Mp3 { at, skip, keep } }
        }
        Route::Adts(at) => {
            let h = rusty_aac::parse_adts(b.get(at..).unwrap_or_default()).map_err(malformed)?;
            let info = info(format_of(CodecId::Aac, detected), SampleFormat::Compressed, h.sample_rate, h.channels, adts_frames(b, at))?;
            Head { info, kind: Kind::Adts { at } }
        }
        Route::Mp4 => {
            crate::mp4::check(b, 0)?;
            let Some((demux, stream)) = demux_first_audio(b, "mp4")? else { return Ok(None) };
            if stream.codec_id != CodecId::Aac {
                return Ok(None);
            }
            // The length is counted by decoding: symphonia's (from the sample table) is the decoded
            // length, priming included.
            let info = info(format_of(CodecId::Aac, detected), SampleFormat::Compressed, stream.sample_rate, stream.channels, 0)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None, end_trim: 0 } }
        }
        Route::Matroska => {
            let Some((demux, stream)) = demux_first_audio(b, "matroska")? else { return Ok(None) };
            let sample_format = match stream.codec_id {
                CodecId::Flac => int_format(flac_bits(&stream.extradata).unwrap_or(0)),
                CodecId::Mp3 | CodecId::Aac | CodecId::Vorbis | CodecId::Opus => SampleFormat::Compressed,
                _ => return Ok(None),
            };
            let rate = if stream.codec_id == CodecId::Opus { 48_000 } else { stream.sample_rate };
            // The length is counted by decoding: symphonia's matched the decoded length on every file tried.
            let info = info(format_of(stream.codec_id, detected), sample_format, rate, stream.channels, 0)?;
            let end_trim = match stream.codec_id {
                CodecId::Vorbis => mkv_vorbis_discard_padding(b).map_or(0, |ns| ns_to_frames(ns, stream.sample_rate)),
                _ => 0,
            };
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None, end_trim } }
        }
        Route::OggOpus | Route::OggVorbis => {
            // Vorbis is read the way FFmpeg reads it: a page cut short by the end of the file is left
            // out, and a page that fails its CRC sends the file to symphonia, which (like FFmpeg)
            // skips such pages.
            let b = if route == Route::OggVorbis { b.get(..ogg_checked_len(b)?).unwrap_or(b) } else { b };
            let Some((demux, stream)) = demux_first_audio(b, "ogg")? else { return Ok(None) };
            let opus = stream.codec_id == CodecId::Opus;
            if opus != (route == Route::OggOpus) || !matches!(stream.codec_id, CodecId::Opus | CodecId::Vorbis) {
                return Ok(None);
            }
            let bounds = ogg_bounds(b, if opus { 2 } else { 3 });
            let rate = if opus { 48_000 } else { stream.sample_rate };
            // Opus: the last granule position counts the pre-skip. Vorbis: the decoder's end trim
            // depends on the packets (FFmpeg's rule), so `probe` counts by decoding.
            let frames = match (opus, bounds.as_ref().and_then(|x| x.last)) {
                (true, Some(last)) => last.saturating_sub(u64::from(opus_head(&stream.extradata).map_or(0, |h| h.pre_skip))),
                _ => 0,
            };
            let info = info(format_of(stream.codec_id, detected), SampleFormat::Compressed, rate, stream.channels, frames)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds, end_trim: 0 } }
        }
        Route::ImaWav => {
            let (hdr, data) = rusty_esp_audio_core::codec::wav::WavHeader::parse(b).map_err(|e| malformed(format!("{e:?}")))?;
            let rusty_esp_audio_core::codec::wav::WavCodec::ImaAdpcm { sample_rate_hz, channels, block_align, frames_per_block } = hdr.codec else {
                return Ok(None);
            };
            let end = data.saturating_add(hdr.data_len as usize).min(b.len());
            let blocks = (end.saturating_sub(data) / usize::from(block_align).max(1)) as u64;
            let frames = blocks.saturating_mul(u64::from(frames_per_block));
            let info = info(detected, SampleFormat::Compressed, sample_rate_hz, u16::from(channels), frames)?;
            Head { info, kind: Kind::Ima }
        }
    }))
}

/// The first audio stream of the container `name`, with its demuxer positioned after the header.
fn demux_first_audio(b: &[u8], name: &str) -> Result<Option<(Box<dyn Demuxer>, Stream)>> {
    let mut formats = FormatRegistry::new();
    rff_format_mp4::register(&mut formats);
    rff_format_mkv::register(&mut formats);
    rff_format_ogg::register(&mut formats);
    let input = Box::new(Cursor::new(b.to_vec()));
    let mut demux = if name == "mp4" { formats.open_demuxer_seekable(name, input) } else { formats.open_demuxer(name, input) }.map_err(rff_err)?;
    let streams = demux.read_header().map_err(rff_err)?;
    let stream = streams.into_iter().find(|s| s.media_type == MediaType::Audio && s.codec_id != CodecId::None);
    Ok(stream.map(|s| (demux, s)))
}

/// Decode (or, when `count_only`, count) the whole stream.
fn run(b: &[u8], head: Head, count_only: bool) -> Result<Option<(AudioInfo, AudioBuffer)>> {
    let Head { mut info, kind } = head;
    let mut sink = Sink::new(count_only);
    sink.expect(info.frames, b.len());
    let declared = info.frames.saturating_mul(u64::from(info.channels.max(1)));
    match kind {
        Kind::Empty => {
            let buf = AudioBuffer::new(info.sample_rate, usize::from(info.channels), 0);
            return Ok(Some((info, buf)));
        }
        Kind::Flac { at } => {
            if !count_only && declared > MAX_DECODE_SAMPLES {
                return Err(AudioError::TooLarge(format!("{declared} samples exceeds the decode limit")));
            }
            decode_flac(b.get(at..).unwrap_or_default(), &mut sink)?;
        }
        Kind::Mp3 { at, skip, keep } => {
            if !count_only && declared > MAX_DECODE_SAMPLES {
                return Err(AudioError::TooLarge(format!("{declared} samples exceeds the decode limit")));
            }
            sink.skip = skip;
            sink.room = keep;
            decode_mp3(b.get(at..).unwrap_or_default(), &mut sink)?;
        }
        Kind::Adts { at } => decode_adts(b, at, &mut sink)?,
        Kind::Ima => decode_ima(b, &mut sink)?,
        Kind::Demuxed { demux, stream, bounds, end_trim } => {
            // Room for the samples: the end granule of an Ogg stream, 1024 per packet of AAC in MP4.
            let expected = bounds
                .as_ref()
                .and_then(|x| x.last)
                .or_else(|| stream.nb_frames.filter(|_| stream.codec_id == CodecId::Aac).map(|n| n.saturating_mul(1024)));
            if let Some(frames) = expected {
                sink.expect(frames, b.len());
            }
            if !count_only && declared > MAX_DECODE_SAMPLES {
                return Err(AudioError::TooLarge(format!("{declared} samples exceeds the decode limit")));
            }
            let Some(rate) = decode_packets(demux, &stream, bounds.as_ref(), end_trim, &mut sink)? else { return Ok(None) };
            // HE-AAC decodes at twice the rate the container states.
            info.sample_rate = rate;
        }
    }
    sink.finish(info).map(Some)
}

/// Decoded audio as it arrives, planar, after dropping `skip` leading frames and keeping at most
/// `room` more (the gapless trims symphonia applies per packet).
struct Sink {
    planar: Vec<Vec<f32>>,
    channels: usize,
    count_only: bool,
    /// Frames kept.
    frames: u64,
    skip: u64,
    room: Option<u64>,
    /// Packets that failed to decode, and the last such error.
    errors: usize,
    last_error: String,
    /// Frames per channel to reserve room for when the first block arrives.
    expect: usize,
}

impl Sink {
    fn new(count_only: bool) -> Self {
        Sink { planar: Vec::new(), channels: 0, count_only, frames: 0, skip: 0, room: None, errors: 0, last_error: String::new(), expect: 0 }
    }

    /// Expect about `frames` frames, as the header says. The hint is capped by what `input_len`
    /// bytes could plausibly hold, so a header that lies costs nothing, and is only a hint.
    fn expect(&mut self, frames: u64, input_len: usize) {
        self.expect = usize::try_from(frames.min((input_len as u64).saturating_mul(16))).unwrap_or(0);
    }

    /// The range of a block of `n` frames to keep, and the bookkeeping for it. The decoded stream is
    /// authoritative for the channel count, as in `symph`.
    fn take(&mut self, n: usize, ch: usize) -> Result<Option<(usize, usize)>> {
        if ch == 0 {
            return Ok(None);
        }
        if self.channels == 0 {
            u16::try_from(ch).map_err(|_| AudioError::Unsupported("too many channels".into()))?;
            self.channels = ch;
            self.planar = (0..ch).map(|_| Vec::new()).collect();
            if !self.count_only && self.expect > 0 {
                for p in &mut self.planar {
                    // Only a hint: without the room, the channels grow as they fill.
                    let _ = p.try_reserve_exact(self.expect);
                }
            }
        }
        let n = n as u64;
        let lo = self.skip.min(n);
        self.skip -= lo;
        let mut hi = n;
        if let Some(room) = self.room.as_mut() {
            hi = lo + (*room).min(n - lo);
            *room -= hi - lo;
        }
        self.frames = self.frames.saturating_add(hi - lo);
        if self.frames.saturating_mul(ch as u64) > MAX_DECODE_SAMPLES {
            return Err(AudioError::TooLarge("decoded audio exceeds the 4 GiB limit".into()));
        }
        Ok((!self.count_only && hi > lo).then_some((lo as usize, hi as usize)))
    }

    /// A block of interleaved samples with `ch` channels.
    fn interleaved(&mut self, s: &[f32], ch: usize) -> Result<()> {
        let n = s.len() / ch.max(1);
        let Some((lo, hi)) = self.take(n, ch)? else { return Ok(()) };
        let Some(block) = s.get(lo * ch..hi * ch) else { return Ok(()) };
        for (c, dst) in self.planar.iter_mut().enumerate().take(ch) {
            dst.extend(block.iter().skip(c).step_by(ch).map(|&x| finite(x)));
        }
        Ok(())
    }

    /// A planar block of `n` frames.
    fn planar<T: Copy>(&mut self, chans: &[Vec<T>], n: usize, f: impl Fn(T) -> f32) -> Result<()> {
        let Some((lo, hi)) = self.take(n, chans.len())? else { return Ok(()) };
        for (dst, src) in self.planar.iter_mut().zip(chans) {
            if let Some(src) = src.get(lo..hi) {
                dst.extend(src.iter().map(|&x| finite(f(x))));
            }
        }
        Ok(())
    }

    /// Drop the last `n` frames kept.
    fn drop_back(&mut self, n: u64) {
        let n = n.min(self.frames);
        self.frames -= n;
        for ch in &mut self.planar {
            ch.truncate(ch.len().saturating_sub(usize::try_from(n).unwrap_or(usize::MAX)));
        }
    }

    /// Count a packet that failed to decode; `symph` gives up after 1000 of them with nothing
    /// decoded.
    fn packet_error(&mut self, e: impl std::fmt::Display) -> Result<()> {
        self.errors += 1;
        self.last_error = e.to_string();
        log::debug!("skipping corrupt packet: {}", self.last_error);
        if self.errors > 1000 && self.frames == 0 {
            return Err(AudioError::Malformed(format!("no decodable packets: {}", self.last_error)));
        }
        Ok(())
    }

    /// A demuxer error: the end of the audio, unless nothing was decoded yet.
    fn demux_error(&self, e: impl std::fmt::Display) -> Result<()> {
        if self.frames == 0 && self.channels == 0 {
            return Err(AudioError::Malformed(e.to_string()));
        }
        log::warn!("stopping decode after demux error: {e}");
        Ok(())
    }

    fn finish(self, mut info: AudioInfo) -> Result<(AudioInfo, AudioBuffer)> {
        if self.channels > 0 {
            info.channels = u16::try_from(self.channels).map_err(|_| AudioError::Unsupported("too many channels".into()))?;
        }
        if info.channels == 0 {
            return Err(AudioError::Malformed("stream contains no audio".into()));
        }
        let mut planar = self.planar;
        if planar.is_empty() {
            planar = (0..usize::from(info.channels)).map(|_| Vec::new()).collect();
        }
        info.frames = if self.count_only { self.frames } else { planar.iter().map(Vec::len).min().unwrap_or(0) as u64 };
        let sample_rate = info.sample_rate;
        Ok((info, AudioBuffer { sample_rate, channels: planar }))
    }
}

fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

// ---------------------------------------------------------------------------------------------
// FLAC

fn decode_flac(data: &[u8], sink: &mut Sink) -> Result<()> {
    let mut dec = rusty_flac::Decoder::new(data).map_err(malformed)?;
    let info = dec.streaminfo().clone();
    let scale = flac_scale(info.bits_per_sample);
    let mut chans: Vec<Vec<i32>> = vec![Vec::new(); info.channels as usize];
    loop {
        chans.iter_mut().for_each(Vec::clear);
        match dec.next_frame(&mut chans) {
            Ok(Some(n)) => sink.planar(&chans, n, |x| x as f32 * scale)?,
            Ok(None) => return Ok(()),
            Err(e) if sink.frames == 0 => return sink.demux_error(e),
            Err(e) => {
                sink.packet_error(&e)?;
                return recover_flac(data, &info, sink);
            }
        }
    }
}

fn flac_scale(bits: u32) -> f32 {
    1.0 / (1u64 << (bits.clamp(1, 32) - 1)) as f32
}

/// After a frame that fails its checks, carry on as symphonia does: skip it and decode the frames
/// after it. The frames are found by their headers (sync code and CRC-8), from the first one at or
/// after the samples already decoded, and each is decoded on its own behind a copy of STREAMINFO;
/// a candidate that is really frame data merges into the frame before it.
fn recover_flac(data: &[u8], info: &rusty_flac::StreamInfo, sink: &mut Sink) -> Result<()> {
    let (Some(start), Some(streaminfo)) = (flac_audio_start(data, 0), data.get(8..42)) else { return Ok(()) };
    let prefix = [&b"fLaC\x80\0\0\x22"[..], streaminfo].concat();
    let fixed = (info.min_block_size == info.max_block_size).then_some(u64::from(info.max_block_size));
    let region = data.get(start..).unwrap_or_default();
    let starts: Vec<(usize, u64)> = (0..region.len().saturating_sub(1))
        .filter(|&p| region.get(p) == Some(&0xFF) && region.get(p + 1).is_some_and(|&x| x & 0xFE == 0xF8))
        .filter_map(|p| flac_frame_position(region.get(p..)?, fixed).map(|at| (p, at)))
        .collect();
    let decoded = sink.frames;
    let mut i = starts.iter().position(|&(_, at)| at >= decoded).unwrap_or(starts.len());
    let scale = flac_scale(info.bits_per_sample);
    let mut chans: Vec<Vec<i32>> = Vec::new();
    let mut frame = Vec::new();
    while let Some(&(p, _)) = starts.get(i) {
        let mut next = i + 1;
        loop {
            let end = starts.get(next).map_or(region.len(), |&(q, _)| q);
            frame.clear();
            frame.extend_from_slice(&prefix);
            frame.extend_from_slice(region.get(p..end).unwrap_or_default());
            let result = rusty_flac::Decoder::new(&frame).and_then(|mut d| {
                chans.resize_with(d.streaminfo().channels as usize, Vec::new);
                chans.iter_mut().for_each(Vec::clear);
                d.next_frame(&mut chans)
            });
            match result {
                Ok(Some(n)) => {
                    sink.planar(&chans, n, |x| x as f32 * scale)?;
                    i = next;
                    break;
                }
                // A false sync code inside the frame cut it short: take in the next piece.
                Err(_) if next < starts.len() && next - i < 8 => next += 1,
                Ok(None) => {
                    i = next;
                    break;
                }
                Err(e) => {
                    sink.packet_error(e)?;
                    i += 1;
                    break;
                }
            }
        }
    }
    Ok(())
}

/// The first sample of the FLAC frame whose header starts `b`, if the header is valid: its sync
/// code, reserved bits and CRC-8 check. Fixed-block streams number frames, variable-block ones
/// samples.
fn flac_frame_position(b: &[u8], fixed: Option<u64>) -> Option<u64> {
    let (b1, b2, b3) = (*b.get(1)?, *b.get(2)?, *b.get(3)?);
    if b2 >> 4 == 0 || b2 & 0xF == 15 || b3 >> 4 > 10 || (b3 >> 1) & 7 == 3 || b3 & 1 != 0 {
        return None;
    }
    // UTF-8-style coded frame or sample number.
    let first = *b.get(4)?;
    let extra = first.leading_ones() as usize;
    if extra == 1 || extra > 7 {
        return None;
    }
    let mut number = u64::from(first & (0x7F >> extra.max(1)));
    let mut p = 5;
    for _ in 1..extra.max(1) {
        let x = *b.get(p)?;
        if x & 0xC0 != 0x80 {
            return None;
        }
        number = number << 6 | u64::from(x & 0x3F);
        p += 1;
    }
    p += match b2 >> 4 {
        6 => 1,
        7 => 2,
        _ => 0,
    };
    p += match b2 & 0xF {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };
    let crc = b.get(..p)?.iter().fold(0u8, |c, &x| (0..8).fold(c ^ x, |c, _| if c & 0x80 != 0 { c << 1 ^ 0x07 } else { c << 1 }));
    if *b.get(p)? != crc {
        return None;
    }
    Some(if b1 & 1 == 1 { number } else { number.saturating_mul(fixed.unwrap_or(4096)) })
}

/// Where the audio frames of the FLAC stream at `at` start: after its last metadata block.
fn flac_audio_start(b: &[u8], at: usize) -> Option<usize> {
    let mut pos = at.checked_add(4)?;
    loop {
        let head = be_u32(b, pos)?;
        pos = pos.checked_add(4 + (head & 0x00ff_ffff) as usize)?;
        if head >> 31 == 1 {
            return Some(pos);
        }
    }
}

/// Bits per sample from a FLAC `extradata` (a bare STREAMINFO, or `fLaC` and metadata blocks).
fn flac_bits(extradata: &[u8]) -> Option<u32> {
    let si = flac_streaminfo(extradata)?;
    Some(((u32::from(*si.get(12)?) & 1) << 4 | u32::from(*si.get(13)?) >> 4) + 1)
}

/// The 34-byte STREAMINFO body in a FLAC `extradata`.
fn flac_streaminfo(extradata: &[u8]) -> Option<&[u8]> {
    if extradata.len() == 34 {
        return Some(extradata);
    }
    let rest = extradata.strip_prefix(b"fLaC")?;
    let head = be_u32(rest, 0)?;
    let len = (head & 0x00ff_ffff) as usize;
    ((head >> 24) & 0x7f == 0 && len >= 34).then(|| rest.get(4..38)).flatten()
}

// ---------------------------------------------------------------------------------------------
// MP3

/// An MPEG audio frame header.
struct Mpeg {
    layer: u8,
    sample_rate: u32,
    channels: u16,
    has_crc: bool,
    /// Frame length in bytes, header included.
    frame_len: usize,
    /// Samples per frame.
    spf: u64,
    /// Side information length (Layer III).
    side_info: usize,
}

fn mpeg_header(b: &[u8]) -> Option<Mpeg> {
    let h = be_u32(b, 0)?;
    if h >> 21 != 0x7ff {
        return None;
    }
    let version = (h >> 19) & 3; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
    let layer = match (h >> 17) & 3 {
        1 => 3,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    let (bitrate, rate) = ((h >> 12) & 0xf, (h >> 10) & 3);
    if version == 1 || bitrate == 0 || bitrate == 15 || rate == 3 {
        return None;
    }
    let mpeg1 = version == 3;
    let sample_rate = [44_100, 48_000, 32_000][rate as usize]
        >> if mpeg1 {
            0
        } else if version == 2 {
            1
        } else {
            2
        };
    let mono = (h >> 6) & 3 == 3;
    let padding = ((h >> 9) & 1) as usize;
    const L3_V1: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const L3_V2: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let kbps = *if mpeg1 { &L3_V1 } else { &L3_V2 }.get(bitrate as usize)?;
    let frame_len = if mpeg1 { 144_000 * kbps / sample_rate as usize } else { 72_000 * kbps / sample_rate as usize } + padding;
    Some(Mpeg {
        layer,
        sample_rate,
        channels: if mono { 1 } else { 2 },
        has_crc: (h >> 16) & 1 == 0,
        frame_len,
        spf: if mpeg1 { 1152 } else { 576 },
        side_info: match (mpeg1, mono) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        },
    })
}

/// What a Xing/Info frame says, read as symphonia reads it.
struct Xing {
    frames: Option<u32>,
    /// Leading samples to drop: the encoder delay plus the decoder's 529.
    delay: u32,
    /// Trailing samples to drop.
    padding: u32,
}

fn xing(frame: &[u8], h: &Mpeg) -> Option<Xing> {
    if h.layer != 3 {
        return None;
    }
    let at = 4 + h.side_info;
    if frame.len() < at + 8 || !matches!(frame.get(at..at + 4), Some(b"Xing" | b"Info")) {
        return None;
    }
    // The side information of a tag frame is zero.
    if frame.get(4..at)?.iter().any(|&x| x != 0) {
        return None;
    }
    let flags = be_u32(frame, at + 4)?;
    let mut p = at + 8;
    let frames = if flags & 1 != 0 {
        p += 4;
        Some(be_u32(frame, p - 4)?)
    } else {
        None
    };
    for (bit, len) in [(2, 4), (4, 100), (8, 4)] {
        if flags & bit != 0 {
            p += len;
            frame.get(..p)?;
        }
    }
    let (mut delay, mut padding) = (0, 0);
    // The LAME extension: encoder (9), revision, lowpass, peak (4), gains (4), flags, bitrate,
    // then delay and padding in 24 bits.
    if let Some(lame) = frame.get(p..p + 24) {
        let trim = u32::from(*lame.get(21)?) << 16 | u32::from(*lame.get(22)?) << 8 | u32::from(*lame.get(23)?);
        let known = matches!(lame.get(..4), Some(b"LAME" | b"Lavf" | b"Lavc"));
        let (d, pad) = if known { (529 + (trim >> 12), (trim & 0xfff).saturating_sub(529)) } else { (0, 0) };
        // With the rest of the extension present, a CRC over the frame up to it must match.
        let crc_ok = if frame.len() >= p + 36 && (h.has_crc || lame.get(..4) == Some(b"LAME")) {
            be_u16(frame, p + 34) == Some(crc16_arc(frame.get(..p + 34)?))
        } else {
            true
        };
        if crc_ok {
            (delay, padding) = (d, pad);
        }
    }
    Some(Xing { frames, delay, padding })
}

/// The MPEG frame count of a VBRI frame.
fn vbri_frames(frame: &[u8], h: &Mpeg) -> Option<u32> {
    (h.layer == 3 && frame.get(36..40) == Some(b"VBRI") && be_u16(frame, 40) == Some(1)).then(|| be_u32(frame, 50)).flatten()
}

/// CRC-16 with polynomial 0x8005, reflected, initial value 0 (the LAME tag's CRC).
fn crc16_arc(data: &[u8]) -> u16 {
    data.iter().fold(0u16, |crc, &b| (0..8).fold(crc ^ u16::from(b), |c, _| if c & 1 != 0 { (c >> 1) ^ 0xa001 } else { c >> 1 }))
}

/// Feed the file to `rusty_mp3` from its first frame, in slices; the decoder finds the frames
/// itself (and skips a trailing ID3v1 or APE tag, which hold no frame sync). A Xing/Info frame
/// decodes to one frame of silence, which `open` added to the samples to skip.
fn decode_mp3(b: &[u8], sink: &mut Sink) -> Result<()> {
    let mut dec = rusty_mp3::Mp3Decoder::new();
    for chunk in b.chunks(64 * 1024) {
        dec.push(chunk);
        drain_mp3(&mut dec, sink)?;
    }
    dec.flush();
    drain_mp3(&mut dec, sink)
}

fn drain_mp3(dec: &mut rusty_mp3::Mp3Decoder, sink: &mut Sink) -> Result<()> {
    loop {
        match dec.next_frame() {
            Ok(f) => sink.interleaved(&f.samples, usize::from(f.channels))?,
            Err(rusty_mp3::Error::Again | rusty_mp3::Error::Eof) => return Ok(()),
            Err(e) => sink.packet_error(e)?,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// AAC in ADTS

/// Samples in the ADTS frames from `at` (1024 per raw data block), or 0 if a header is bad.
fn adts_frames(b: &[u8], mut at: usize) -> u64 {
    let mut n = 0u64;
    while let Some(s) = b.get(at..).filter(|s| s.len() >= 7) {
        let Ok(h) = rusty_aac::parse_adts(s) else { break };
        if h.frame_length > s.len() {
            break;
        }
        let blocks = s.get(6).map_or(1, |&x| u64::from(x & 3) + 1);
        n += 1024 * blocks;
        at += h.frame_length;
    }
    n
}

fn decode_adts(b: &[u8], mut at: usize, sink: &mut Sink) -> Result<()> {
    let mut dec = rusty_aac::AacDecoder::new();
    while let Some(s) = b.get(at..).filter(|s| s.len() >= 7) {
        let h = match rusty_aac::parse_adts(s) {
            Ok(h) if h.frame_length <= s.len() => h,
            Ok(_) => break,
            Err(e) => return sink.demux_error(e),
        };
        match dec.decode(s.get(..h.frame_length).unwrap_or_default(), None) {
            Ok(f) => sink.interleaved(&f.samples, usize::from(f.channels))?,
            Err(rusty_aac::Error::Again) => {}
            Err(e) => sink.packet_error(e)?,
        }
        at += h.frame_length;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// IMA ADPCM in WAV

fn is_ima_wav(b: &[u8]) -> bool {
    matches!(
        rusty_esp_audio_core::codec::wav::WavHeader::parse(b),
        Ok((rusty_esp_audio_core::codec::wav::WavHeader { codec: rusty_esp_audio_core::codec::wav::WavCodec::ImaAdpcm { .. }, .. }, _))
    )
}

fn decode_ima(b: &[u8], sink: &mut Sink) -> Result<()> {
    use rusty_esp_audio_core::codec::{adpcm_ima, wav};
    let (hdr, data) = wav::WavHeader::parse(b).map_err(|e| malformed(format!("{e:?}")))?;
    let wav::WavCodec::ImaAdpcm { channels, block_align, frames_per_block, .. } = hdr.codec else {
        return Err(AudioError::Unsupported("not IMA ADPCM".into()));
    };
    let mut dec = adpcm_ima::Decoder::new(channels, usize::from(frames_per_block)).map_err(|e| malformed(format!("IMA ADPCM: {e:?}")))?;
    let end = data.saturating_add(hdr.data_len as usize).min(b.len());
    let ch = usize::from(channels);
    let mut pcm = vec![0u8; dec.pcm_bytes_per_block()];
    let mut samples = Vec::with_capacity(pcm.len() / 2);
    for block in b.get(data..end).unwrap_or_default().chunks_exact(usize::from(block_align).max(1)) {
        match dec.decode_block(block, &mut pcm) {
            Ok(n) => {
                samples.clear();
                samples.extend(pcm.get(..n).unwrap_or_default().as_chunks::<2>().0.iter().map(|&x| f32::from(i16::from_le_bytes(x)) / 32768.0));
                sink.interleaved(&samples, ch)?;
            }
            Err(e) => sink.packet_error(format!("IMA ADPCM: {e:?}"))?,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// MP4 / Matroska / Ogg packets

/// The child atoms of `b[start..end]`: (type, body start, end).
fn atoms(b: &[u8], start: usize, end: usize) -> impl Iterator<Item = (&[u8], usize, usize)> {
    let mut pos = start;
    std::iter::from_fn(move || {
        let size = be_u32(b, pos)?;
        let kind = b.get(pos + 4..pos + 8)?;
        let (head, len) = match size {
            0 => (8, end.saturating_sub(pos)),
            1 => (16, usize::try_from(crate::pcm::be_u64(b, pos + 8)?).ok()?),
            n => (8, n as usize),
        };
        let atom_end = pos.checked_add(len).filter(|&e| len >= head && e <= end)?;
        let item = (kind, pos + head, atom_end);
        pos = atom_end;
        Some(item)
    })
}

/// The first child of `b[start..end]` of type `kind`.
fn child(b: &[u8], (start, end): (usize, usize), kind: &[u8]) -> Option<(usize, usize)> {
    atoms(b, start, end).find(|a| a.0 == kind).map(|(_, s, e)| (s, e))
}

/// Whether the first sound track of an MP4 is AAC: an `mp4a` sample entry whose decoder config
/// names an AAC object type. `rff-format-mp4` reads every `mp4a` as AAC, so MP3 in MP4 (and ALAC
/// and the rest) stays on symphonia.
fn mp4_is_aac(b: &[u8]) -> bool {
    mp4_first_sound_entry_is_aac(b).unwrap_or(false)
}

fn mp4_first_sound_entry_is_aac(b: &[u8]) -> Option<bool> {
    let moov = child(b, (0, b.len()), b"moov")?;
    for (kind, s, e) in atoms(b, moov.0, moov.1) {
        if kind != b"trak" {
            continue;
        }
        let Some(mdia) = child(b, (s, e), b"mdia") else { continue };
        // hdlr: version and flags, pre-defined, then the handler type.
        let sound = child(b, mdia, b"hdlr").and_then(|(h, _)| b.get(h + 8..h + 12)) == Some(b"soun");
        if !sound {
            continue;
        }
        // stsd: version and flags, entry count, then the first sample entry.
        let entry = child(b, mdia, b"minf").and_then(|m| child(b, m, b"stbl")).and_then(|t| child(b, t, b"stsd")).map(|(s, e)| (s + 8, e));
        let (at, end) = entry?;
        if b.get(at + 4..at + 8) != Some(b"mp4a") {
            return Some(false);
        }
        let esds = b.get(at..end)?.windows(4).position(|w| w == b"esds")?;
        return Some(esds_is_aac(b, at + esds + 4 + 4));
    }
    None
}

/// Whether the `esds` body at `p` (after its version and flags) describes AAC.
fn esds_is_aac(b: &[u8], mut p: usize) -> bool {
    // The ES descriptor (tag 3), whose decoder config (tag 4) starts with the object type.
    let Some(es) = descriptor(b, &mut p, 3) else { return false };
    let flags = b.get(es + 2).copied().unwrap_or(0);
    p = es + 3;
    if flags & 0x80 != 0 {
        p += 2;
    }
    if flags & 0x40 != 0 {
        p += 1 + b.get(p).map_or(0, |&n| usize::from(n));
    }
    if flags & 0x20 != 0 {
        p += 2;
    }
    let Some(dc) = descriptor(b, &mut p, 4) else { return false };
    matches!(b.get(dc), Some(0x40 | 0x66 | 0x67 | 0x68))
}

/// The body offset of the descriptor with `tag` at `*p` (sizes are 7 bits per byte).
fn descriptor(b: &[u8], p: &mut usize, tag: u8) -> Option<usize> {
    if *b.get(*p)? != tag {
        return None;
    }
    *p += 1;
    for _ in 0..4 {
        let x = *b.get(*p)?;
        *p += 1;
        if x & 0x80 == 0 {
            break;
        }
    }
    Some(*p)
}

/// Decode every packet of `stream`, then drop `end_trim` frames from the end; returns the output
/// sample rate, or `None` for a codec the house decoders lack.
fn decode_packets(mut demux: Box<dyn Demuxer>, stream: &Stream, bounds: Option<&OggBounds>, end_trim: u64, sink: &mut Sink) -> Result<Option<u32>> {
    let Some(mut dec) = PacketDecoder::new(stream)? else { return Ok(None) };
    let mut rate = if stream.codec_id == CodecId::Opus { 48_000 } else { stream.sample_rate };
    let pre_skip = opus_head(&stream.extradata).map_or(0, |h| u64::from(h.pre_skip));
    match (stream.codec_id, bounds) {
        (CodecId::Opus, Some(bounds)) => {
            sink.skip = pre_skip;
            sink.room = bounds.last.map(|g| g.saturating_sub(pre_skip));
        }
        (CodecId::Opus, None) => sink.skip = pre_skip,
        _ => {}
    }
    // Frames the last packet added.
    let mut last_packet = 0u64;
    loop {
        let packet = match demux.read_packet() {
            Ok(p) => p,
            Err(RffError::Eof) => break,
            Err(e) => {
                sink.demux_error(e)?;
                break;
            }
        };
        if packet.stream_index != stream.index {
            continue;
        }
        let before = sink.frames;
        if let Some(r) = dec.decode(&packet, sink)? {
            rate = r;
        }
        last_packet = sink.frames.saturating_sub(before);
    }
    dec.flush(sink)?;
    // As FFmpeg does, padding longer than the last packet's output is ignored.
    if end_trim > 0 && end_trim <= last_packet {
        sink.drop_back(end_trim);
    }
    Ok(Some(rate))
}

enum PacketDecoder {
    /// FLAC frames, each decoded behind a copy of the stream's STREAMINFO.
    Flac {
        prefix: Vec<u8>,
        scratch: Vec<u8>,
        chans: Vec<Vec<i32>>,
        scale: f32,
    },
    Mp3(Box<rusty_mp3::Mp3Decoder>),
    Aac(Box<rusty_aac::AacDecoder>),
    /// `rff-codec-vorbis` (`rusty_vorbis`): interleaved `f32` frames, and the scratch they are
    /// read into.
    Vorbis {
        dec: Box<dyn rff_codec::Decoder>,
        buf: Vec<f32>,
    },
    Opus {
        dec: Box<rusty_opus::OpusDecoder>,
        channels: usize,
        buf: Vec<f32>,
        gain: f32,
    },
}

/// The fields of an `OpusHead` packet that decoding needs.
struct OpusHead {
    channels: u8,
    pre_skip: u16,
    gain_q8: i16,
    mapping: u8,
}

fn opus_head(b: &[u8]) -> Option<OpusHead> {
    if b.get(..8) != Some(b"OpusHead") {
        return None;
    }
    Some(OpusHead {
        channels: *b.get(9)?,
        pre_skip: u16::from_le_bytes([*b.get(10)?, *b.get(11)?]),
        gain_q8: i16::from_le_bytes([*b.get(16)?, *b.get(17)?]),
        mapping: *b.get(18)?,
    })
}

/// 120 ms at 48 kHz: the longest Opus packet.
const OPUS_MAX_FRAME: usize = 5760;

impl PacketDecoder {
    fn new(stream: &Stream) -> Result<Option<Self>> {
        Ok(Some(match stream.codec_id {
            CodecId::Flac => {
                let si = flac_streaminfo(&stream.extradata).ok_or_else(|| AudioError::Malformed("FLAC track without STREAMINFO".into()))?;
                let bits = flac_bits(&stream.extradata).unwrap_or(16).clamp(1, 32);
                let prefix = [&b"fLaC\x80\0\0\x22"[..], si].concat();
                PacketDecoder::Flac { prefix, scratch: Vec::new(), chans: Vec::new(), scale: 1.0 / (1u64 << (bits - 1)) as f32 }
            }
            CodecId::Mp3 => PacketDecoder::Mp3(Box::default()),
            CodecId::Aac => PacketDecoder::Aac(Box::new(rusty_aac::AacDecoder::with_config_bytes(&stream.extradata).map_err(malformed)?)),
            CodecId::Vorbis => {
                let mut codecs = rff_codec::CodecRegistry::new();
                rff_codec_vorbis::register(&mut codecs);
                let mut dec = codecs.find_decoder(CodecId::Vorbis).map_err(rff_err)?;
                // The three setup headers, which the demuxers pack into `extradata`.
                let params = rff_codec::CodecParams {
                    codec_id: CodecId::Vorbis,
                    sample_rate: stream.sample_rate,
                    channels: stream.channels,
                    extradata: stream.extradata.clone(),
                    ..Default::default()
                };
                dec.configure(&params).map_err(rff_err)?;
                PacketDecoder::Vorbis { dec, buf: Vec::new() }
            }
            CodecId::Opus => {
                let head = opus_head(&stream.extradata).ok_or_else(|| AudioError::Malformed("Opus track without OpusHead".into()))?;
                if head.channels == 0 || head.channels > 2 || head.mapping > 1 {
                    return Err(AudioError::Unsupported(format!("{}-channel Opus", head.channels)));
                }
                let channels = usize::from(head.channels);
                let dec = rusty_opus::OpusDecoder::new(48_000, channels).map_err(|e| malformed(format!("Opus: {e}")))?;
                let gain = if head.gain_q8 == 0 { 1.0 } else { 10f32.powf(f32::from(head.gain_q8) / (20.0 * 256.0)) };
                PacketDecoder::Opus { dec: Box::new(dec), channels, buf: vec![0.0; OPUS_MAX_FRAME * channels], gain }
            }
            _ => return Ok(None),
        }))
    }

    /// Decode one packet into `sink`; returns the output rate when the decoder reports one.
    fn decode(&mut self, packet: &Packet, sink: &mut Sink) -> Result<Option<u32>> {
        let data = packet.data.as_slice();
        match self {
            PacketDecoder::Flac { prefix, scratch, chans, scale } => {
                scratch.clear();
                scratch.extend_from_slice(prefix);
                scratch.extend_from_slice(data);
                let scale = *scale;
                let decoded = rusty_flac::Decoder::new(scratch).and_then(|mut d| {
                    chans.resize_with(d.streaminfo().channels as usize, Vec::new);
                    chans.iter_mut().for_each(Vec::clear);
                    d.next_frame(chans)
                });
                match decoded {
                    Ok(Some(n)) => sink.planar(chans, n, |x| x as f32 * scale)?,
                    Ok(None) => {}
                    Err(e) => sink.packet_error(e)?,
                }
                Ok(None)
            }
            PacketDecoder::Mp3(dec) => {
                dec.push(data);
                drain_mp3(dec, sink)?;
                Ok(None)
            }
            PacketDecoder::Aac(dec) => match dec.decode(data, None) {
                Ok(f) => {
                    sink.interleaved(&f.samples, usize::from(f.channels))?;
                    Ok(Some(f.sample_rate))
                }
                Err(rusty_aac::Error::Again) => Ok(None),
                Err(e) => sink.packet_error(e).map(|()| None),
            },
            PacketDecoder::Vorbis { dec, buf } => {
                // The packet's end position and end-of-stream flag drive the Ogg end trim.
                if let Err(e) = dec.send_packet(packet) {
                    sink.packet_error(format!("Vorbis: {e}"))?;
                    return Ok(None);
                }
                let mut rate = None;
                while let Ok(frame) = dec.receive_frame() {
                    let Frame::Audio(a) = frame else { continue };
                    let Some(bytes) = a.planes.first().filter(|_| a.format == RffSampleFormat::F32) else { continue };
                    buf.clear();
                    buf.extend(bytes.as_chunks::<4>().0.iter().map(|&x| f32::from_le_bytes(x)));
                    sink.interleaved(buf, usize::from(a.channels))?;
                    rate = Some(a.sample_rate);
                }
                Ok(rate)
            }
            PacketDecoder::Opus { dec, channels, buf, gain } => {
                match dec.decode(data, OPUS_MAX_FRAME, buf) {
                    Ok(n) => {
                        let s = buf.get_mut(..n * *channels).unwrap_or_default();
                        if *gain != 1.0 {
                            s.iter_mut().for_each(|x| *x *= *gain);
                        }
                        sink.interleaved(s, *channels)?;
                    }
                    Err(e) => sink.packet_error(format!("Opus: {e}"))?,
                }
                Ok(None)
            }
        }
    }

    fn flush(&mut self, sink: &mut Sink) -> Result<()> {
        if let PacketDecoder::Mp3(dec) = self {
            dec.flush();
            drain_mp3(dec, sink)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Ogg

/// The codec of the first packet of an Ogg file: Opus and Vorbis come here; FLAC and the rest go to
/// symphonia.
fn ogg_codec(b: &[u8]) -> Option<Route> {
    let segments = usize::from(*b.get(26)?);
    let packet = b.get(27 + segments..)?;
    if packet.starts_with(b"OpusHead") {
        Some(Route::OggOpus)
    } else if packet.starts_with(b"\x01vorbis") {
        Some(Route::OggVorbis)
    } else {
        None
    }
}

/// What the pages of the first logical stream say about its length: the granule position of the
/// last page if it carries the end-of-stream flag. `None` when no page ends an audio packet.
struct OggBounds {
    last: Option<u64>,
}

fn ogg_bounds(b: &[u8], headers: usize) -> Option<OggBounds> {
    let (mut pos, mut serial, mut ended) = (0usize, None, 0usize);
    let (mut audio, mut last) = (false, None);
    while let Some(page) = b.get(pos..).filter(|p| p.starts_with(b"OggS")) {
        let segments = usize::from(*page.get(26)?);
        let lacing = page.get(27..27 + segments)?;
        let next = 27 + segments + lacing.iter().map(|&l| usize::from(l)).sum::<usize>();
        let (flags, granule, id) = (*page.get(5)?, le_u64(page, 6)?, le_u32(page, 14)?);
        if *serial.get_or_insert(id) == id {
            ended += lacing.iter().filter(|&&l| l < 255).count();
            audio |= ended > headers && granule != u64::MAX;
            last = (granule != u64::MAX).then_some((granule, flags & 4 != 0));
        }
        pos += next;
    }
    audio.then(|| OggBounds { last: last.filter(|&(_, eos)| eos).map(|(g, _)| g) })
}

/// The length of the run of complete pages at the start of an Ogg file, which is all the Ogg
/// demuxers read: they stop at the first byte that doesn't start a page, and FFmpeg leaves out a
/// page cut short by the end of the file. An error when a complete page fails its CRC: FFmpeg and
/// symphonia skip such pages, the `rff-format-ogg` demuxer doesn't check, so symphonia reads the
/// file instead.
fn ogg_checked_len(b: &[u8]) -> Result<usize> {
    let mut pos = 0usize;
    while let Some(page) = b.get(pos..).filter(|p| p.starts_with(b"OggS")) {
        let Some(&segments) = page.get(26) else { break };
        let Some(lacing) = page.get(27..27 + usize::from(segments)) else { break };
        let len = 27 + usize::from(segments) + lacing.iter().map(|&l| usize::from(l)).sum::<usize>();
        let (Some(page), Some(stored)) = (page.get(..len), le_u32(page, 22)) else { break };
        if ogg_crc(page) != stored {
            return Err(AudioError::Malformed("Ogg page fails its CRC check".into()));
        }
        pos += len;
    }
    Ok(pos)
}

/// The Ogg CRC-32 (polynomial 0x04c11db7, not reflected) of a page, its CRC field counted as zero.
fn ogg_crc(page: &[u8]) -> u32 {
    let step = |crc: u32, &x: &u8| (crc << 8) ^ OGG_CRC_TABLE[usize::from((crc >> 24) as u8 ^ x)];
    let head = page.get(..22).unwrap_or_default().iter().fold(0, step);
    let zeroed = [0u8; 4].iter().fold(head, step);
    page.get(26..).unwrap_or_default().iter().fold(zeroed, step)
}

const OGG_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04c1_1db7 } else { r << 1 };
            k += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

// ---------------------------------------------------------------------------------------------
// Matroska

/// The `DiscardPadding` (in nanoseconds) of the last block of a Matroska file's first Vorbis track:
/// the encoder's padding at the end of the stream, which FFmpeg drops. `None` when there is none.
fn mkv_vorbis_discard_padding(b: &[u8]) -> Option<i64> {
    const SEGMENT: u64 = 0x1853_8067;
    const CLUSTER: u64 = 0x1F43_B675;
    const TRACKS: u64 = 0x1654_AE6B;
    const BLOCK_GROUP: u64 = 0xA0;
    const SIMPLE_BLOCK: u64 = 0xA3;
    let (id, size, body) = ebml_element(b, 0)?;
    if id != 0x1A45_DFA3 {
        return None;
    }
    let (id, _, mut pos) = ebml_element(b, body.checked_add(usize::try_from(size).ok()?)?)?;
    if id != SEGMENT {
        return None;
    }
    let (mut track, mut last) = (None, None);
    // A flat walk of the segment that steps into clusters (whose size may be unknown), so every
    // block is seen in file order.
    while let Some((id, size, body)) = ebml_element(b, pos) {
        let end = usize::try_from(size).ok().and_then(|n| body.checked_add(n));
        match id {
            CLUSTER => {
                pos = body;
                continue;
            }
            TRACKS => track = track.or_else(|| first_vorbis_track(b, body, end?.min(b.len()))),
            SIMPLE_BLOCK if track.is_some() && ebml_block_track(b, body) == track => last = Some(0),
            BLOCK_GROUP if track.is_some() => {
                let mut block_track = None;
                let mut padding = 0;
                for (id, start, end) in ebml_children(b, body, end?.min(b.len())) {
                    match id {
                        0xA1 => block_track = ebml_block_track(b, start),
                        0x75A2 => padding = ebml_int(b.get(start..end)?),
                        _ => {}
                    }
                }
                if block_track == track {
                    last = Some(padding);
                }
            }
            _ => {}
        }
        pos = end?;
    }
    last.filter(|&ns| ns > 0)
}

/// Nanoseconds to frames at `rate`, rounded to the nearest (FFmpeg's `av_rescale_q`).
fn ns_to_frames(ns: i64, rate: u32) -> u64 {
    let frames = (i128::from(ns) * i128::from(rate) + 500_000_000) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(0)
}

/// The number of the first `A_VORBIS` track in the `Tracks` body `b[start..end]`.
fn first_vorbis_track(b: &[u8], start: usize, end: usize) -> Option<u64> {
    ebml_children(b, start, end).filter(|&(id, ..)| id == 0xAE).find_map(|(_, s, e)| {
        let (mut number, mut vorbis) = (None, false);
        for (id, s, e) in ebml_children(b, s, e) {
            match id {
                0xD7 => number = b.get(s..e).map(ebml_uint),
                0x86 => vorbis = b.get(s..e) == Some(b"A_VORBIS"),
                _ => {}
            }
        }
        number.filter(|_| vorbis)
    })
}

/// The track number at the start of a (Simple)Block body.
fn ebml_block_track(b: &[u8], body: usize) -> Option<u64> {
    ebml_vint(b, body, false).map(|(v, _)| v)
}

/// The children of the element body `b[start..end]` with known sizes: (ID, body start, body end).
fn ebml_children(b: &[u8], start: usize, end: usize) -> impl Iterator<Item = (u64, usize, usize)> + '_ {
    let mut pos = start;
    std::iter::from_fn(move || {
        let (id, size, body) = ebml_element(b, pos).filter(|&(_, _, body)| body <= end)?;
        let child_end = usize::try_from(size).ok().and_then(|n| body.checked_add(n)).filter(|&e| e <= end)?;
        pos = child_end;
        Some((id, body, child_end))
    })
}

/// The element at `pos`: its ID, its size (`u64::MAX` when unknown) and where its body starts.
fn ebml_element(b: &[u8], pos: usize) -> Option<(u64, u64, usize)> {
    let (id, n) = ebml_vint(b, pos, true)?;
    let (size, m) = ebml_vint(b, pos + n, false)?;
    Some((id, size, pos + n + m))
}

/// A variable-length integer at `pos` and its length; an ID keeps its length marker, a size
/// doesn't, and a size of all ones (unknown) reads as `u64::MAX`.
fn ebml_vint(b: &[u8], pos: usize, id: bool) -> Option<(u64, usize)> {
    let first = *b.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    let bytes = b.get(pos..pos.checked_add(len)?).filter(|_| len <= 8)?;
    let marker = 1u64 << (7 * len);
    let raw = bytes.iter().fold(0u64, |v, &x| v << 8 | u64::from(x));
    if id {
        return Some((raw, len));
    }
    let value = raw & (marker - 1);
    Some((if value == marker - 1 { u64::MAX } else { value }, len))
}

/// A big-endian unsigned integer element body.
fn ebml_uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0u64, |v, &x| v << 8 | u64::from(x))
}

/// A big-endian signed integer element body.
fn ebml_int(b: &[u8]) -> i64 {
    let n = b.len().min(8);
    if n == 0 {
        return 0;
    }
    let raw = ebml_uint(b.get(..n).unwrap_or_default());
    let shift = 64 - 8 * n as u32;
    ((raw << shift) as i64) >> shift
}

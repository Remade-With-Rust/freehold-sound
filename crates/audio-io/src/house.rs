//! Decoding every compressed format with the Remade With Rust codecs:
//!
//! * FLAC: `rusty_flac` (native, and per packet in MP4, Matroska and Ogg);
//! * MPEG audio Layer I, II and III (MPEG-1/2/2.5), raw or in MP4 and Matroska: `rusty_mp3`;
//! * AAC in ADTS, MP4/M4A, Matroska and CAF: `rusty_aac`;
//! * Opus in Ogg and Matroska/WebM: `rusty-opus`, and through `rff-codec-opus` for more than two
//!   channels (mapping families 1 and 255);
//! * Vorbis in Ogg and Matroska/WebM: `rusty_vorbis`, through `rff-codec-vorbis`, which outputs
//!   what FFmpeg's decoder does: `f32`, more than two channels in WAV order, and an Ogg stream
//!   trimmed to its final granule position;
//! * IMA ADPCM in WAV: `rusty_esp_audio-core`;
//! * through the rff codec registry: PCM (`rff-codec-pcm`) in MP4/MOV, Matroska, CAF and AIFF-C,
//!   G.711 A-law/µ-law, Microsoft ADPCM and IMA ADPCM (WAV, `ima4`), and ALAC (`rff-codec-alac`).
//!
//! Containers: `rff-format-mp4`, `-mkv`, `-ogg`, `-wav` (the WAV codecs the native reader
//! doesn't take), `-aiff` (compressed AIFF-C) and `-caf`.
//!
//! [`route`] picks the reader from the first bytes; [`scan`] looks further, within 1 MiB, for a
//! file whose format marker isn't at the start (junk or a false frame sync before it). The results
//! keep the conventions Sound had when symphonia decoded some of these, so a file decodes to the
//! samples it did: planar `f32` at full scale, non-finite samples as 0, MP3 trimmed by its LAME tag
//! and Xing frame count, no MP4 edit-list, Matroska CodecDelay or CAF `pakt` trims, the same
//! `AudioInfo` fields and the same limits. Vorbis follows FFmpeg (WAV channel order, the Ogg end
//! trim and Matroska's DiscardPadding, Ogg pages failing their CRC dropped). AIFF-C takes its
//! length from the samples (COMM's count when they agree). Decoders are third-party-free Rust, but
//! a panic inside one still becomes an error.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use rff_core::{AudioFrame, CodecId, Error as RffError, Frame, MediaType, Packet, SampleFormat as RffSampleFormat};
use rff_format::{Demuxer, FormatRegistry, Stream};

use crate::pcm::{MAX_DECODE_SAMPLES, be_u16, be_u32, le_u32, le_u64};
use crate::{AudioBuffer, AudioError, AudioInfo, FileFormat, Result, SampleFormat};

/// Container and codec of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// FLAC whose `fLaC` marker is at this offset (after an ID3v2 tag, if any).
    Flac(usize),
    /// MPEG audio (Layer I, II or III) whose first frame is at this offset.
    Mp3(usize),
    /// Raw AAC in ADTS frames from this offset.
    Adts(usize),
    /// MP4 / M4A / MOV: AAC, MP3 (and Layer I/II under the same object types), PCM, FLAC or ALAC.
    Mp4,
    /// FLAC, MPEG audio, AAC, Vorbis, Opus, PCM or ALAC in Matroska / WebM.
    Matroska,
    /// Vorbis in Ogg.
    OggVorbis,
    /// Opus in Ogg.
    OggOpus,
    /// FLAC in Ogg (the `0x7F FLAC` mapping).
    OggFlac,
    /// IMA ADPCM in WAV that `rusty_esp_audio-core` reads.
    ImaWav,
    /// Any other WAV the native reader doesn't take (A-law, µ-law, MS ADPCM, other IMA layouts, ...).
    Wav,
    /// Compressed AIFF-C (`alaw`, `ulaw`, `ima4`, `in24`, `in32`, `raw `, ...).
    Aiff,
    /// Core Audio Format.
    Caf,
}

impl Route {
    /// Chosen only because the bytes look like a frame header. Junk can look like one too, so a
    /// file routed this way that gives no audio is looked at further ([`scan`]) for a format
    /// marker (a false sync in front of a FLAC stream, for example).
    pub(crate) fn found_by_sync(self) -> bool {
        matches!(self, Route::Mp3(_) | Route::Adts(_))
    }
}

/// Which reader handles `b`, judged from its first bytes (after any ID3v2 tag), or `None` when they
/// name no format; then [`scan`] looks further.
pub(crate) fn route(b: &[u8]) -> Option<Route> {
    let at = crate::id3v2_len(b).filter(|&n| n < b.len()).unwrap_or(0);
    let s = b.get(at..)?;
    if s.starts_with(b"fLaC") {
        return Some(Route::Flac(at));
    }
    if at == 0
        && let Some(r) = container_route(s)
    {
        return Some(r);
    }
    if rusty_aac::is_adts(s) && rusty_aac::parse_adts(s).is_ok() {
        return Some(Route::Adts(at));
    }
    mpeg_header(s).map(|_| Route::Mp3(at))
}

/// The container whose marker starts `s`, if any.
fn container_route(s: &[u8]) -> Option<Route> {
    if s.starts_with(b"OggS") {
        return ogg_codec(s);
    }
    if s.get(4..8) == Some(b"ftyp") {
        return Some(Route::Mp4);
    }
    if s.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(Route::Matroska);
    }
    if crate::wav::is_wav(s) {
        return Some(if is_ima_wav(s) { Route::ImaWav } else { Route::Wav });
    }
    if crate::aiff::is_aiff(s) {
        return Some(Route::Aiff);
    }
    if s.starts_with(b"caff") {
        return Some(Route::Caf);
    }
    None
}

/// How far [`scan`] looks for a format marker.
const MAX_PREFIX_SCAN: usize = 1 << 20;

/// The first offset at or after `from`, within 1 MiB, where a format starts: a container or FLAC
/// marker, or an MPEG audio / ADTS frame whose next frame header follows it (or that ends the file
/// exactly). A lone sync pair is not enough, so junk that only looks like a frame header doesn't
/// stop the scan before a real marker behind it. A RIFF form other than WAVE is stepped over.
pub(crate) fn scan(b: &[u8], from: usize) -> Option<usize> {
    let end = b.len().min(from.saturating_add(MAX_PREFIX_SCAN));
    (from..end).find(|&p| {
        let s = b.get(p..).unwrap_or_default();
        s.starts_with(b"fLaC") || container_route(s).is_some() || (s.first() == Some(&0xFF) && synced_frame(s))
    })
}

/// Whether `s` starts with an MPEG audio or ADTS frame that the next frame header confirms.
fn synced_frame(s: &[u8]) -> bool {
    if rusty_aac::is_adts(s)
        && let Ok(h) = rusty_aac::parse_adts(s)
    {
        let len = h.frame_length;
        return len >= 7 && (len == s.len() || s.get(len..).is_some_and(|n| rusty_aac::is_adts(n) && rusty_aac::parse_adts(n).is_ok()));
    }
    let Some(h) = mpeg_header(s) else { return false };
    if h.frame_len == 0 {
        return false; // free format: nothing to confirm it by
    }
    h.frame_len == s.len() || s.get(h.frame_len..).and_then(mpeg_header).is_some_and(|n| n.layer == h.layer && n.sample_rate == h.sample_rate)
}

/// Run `f`, turning a panic inside a decoder into an error.
fn guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(AudioError::Malformed("decoder failed on malformed input".into())))
}

/// The header information of a file: what [`probe`] reports, with `frames` 0 when the header
/// doesn't say (then the file is decoded to count them).
pub(crate) fn probe(b: &[u8], route: Route, detected: FileFormat) -> Result<AudioInfo> {
    guarded(|| {
        let head = open(b, route, detected)?;
        if head.info.frames > 0 && head.info.channels > 0 {
            return Ok(head.info);
        }
        Ok(run(b, head, true)?.0)
    })
}

/// Decode the whole file.
pub(crate) fn decode(b: &[u8], route: Route, detected: FileFormat) -> Result<(AudioInfo, AudioBuffer)> {
    guarded(|| {
        let head = open(b, route, detected)?;
        run(b, head, false)
    })
}

/// A file opened for decoding: its header info and what decodes it.
struct Head {
    info: AudioInfo,
    kind: Kind,
}

enum Kind {
    /// A FLAC stream without audio frames (see `flac::empty_stream_info`).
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
    },
    Ima,
    /// Raw MPEG audio frames in `b[start..end]` (a CAF data chunk), untrimmed.
    MpegIn {
        start: usize,
        end: usize,
    },
}

fn malformed(e: impl std::fmt::Display) -> AudioError {
    AudioError::Malformed(e.to_string())
}

fn rff_err(e: RffError) -> AudioError {
    match e {
        RffError::Unsupported(m) => AudioError::Unsupported(m),
        RffError::Unimplemented(m) => AudioError::Unsupported(m.to_string()),
        RffError::DecoderNotFound(id) => AudioError::Unsupported(format!("no decoder for {id:?} audio")),
        other => AudioError::Malformed(other.to_string()),
    }
}

/// `detected` unless it is `Other`; then the family of the codec.
fn format_of(codec: CodecId, detected: FileFormat) -> FileFormat {
    if detected != FileFormat::Other {
        return detected;
    }
    match codec {
        CodecId::Flac => FileFormat::Flac,
        CodecId::Mp3 | CodecId::Mp2 | CodecId::Mp1 => FileFormat::Mp3,
        CodecId::Aac => FileFormat::Aac,
        CodecId::Alac => FileFormat::Alac,
        CodecId::Vorbis => FileFormat::Ogg,
        _ => FileFormat::Other,
    }
}

/// The most frames a packet may declare: decoders size a packet's output from it, and ALAC takes
/// its frame length from the file (encoders use 4096).
const MAX_PACKET_FRAMES: u64 = 1 << 20;

fn long_packets() -> AudioError {
    AudioError::Malformed("the file declares packets far longer than any codec uses".into())
}

/// The stored sample format of a stream, from its codec and (PCM) its sample layout. Lossy, G.711
/// and ADPCM codecs report `Compressed`.
fn stream_sample_format(s: &Stream) -> SampleFormat {
    match s.codec_id {
        CodecId::Pcm => match s.sample_format {
            Some(RffSampleFormat::U8) => SampleFormat::Int8,
            Some(RffSampleFormat::S16) => SampleFormat::Int16,
            Some(RffSampleFormat::S24) => SampleFormat::Int24,
            Some(RffSampleFormat::S32) => SampleFormat::Int32,
            Some(RffSampleFormat::F32 | RffSampleFormat::F32Planar) => SampleFormat::Float32,
            Some(RffSampleFormat::F64) => SampleFormat::Float64,
            _ => SampleFormat::Compressed,
        },
        CodecId::Flac => int_format(flac_bits(&s.extradata).unwrap_or(0)),
        // ALACSpecificConfig: frame length (4), compatible version (1), bit depth (1).
        CodecId::Alac => int_format(s.extradata.get(5).map_or(0, |&b| u32::from(b))),
        _ => SampleFormat::Compressed,
    }
}

/// Refuse a stream whose packets declare more frames than any codec uses.
fn check_packet_frames(s: &Stream) -> Result<()> {
    if s.codec_id == CodecId::Alac && be_u32(&s.extradata, 0).is_some_and(|n| u64::from(n) > MAX_PACKET_FRAMES) {
        return Err(long_packets());
    }
    Ok(())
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

/// Read the header, after the size checks that keep a lying header from costing more than the file
/// holds (`flac`, `mp4`, `caf`, `wav`).
fn open(b: &[u8], route: Route, detected: FileFormat) -> Result<Head> {
    Ok(match route {
        Route::Flac(at) => {
            crate::flac::check_metadata(b, at)?;
            if let Some(info) = crate::flac::empty_stream_info(b, at) {
                return Ok(Head { info, kind: Kind::Empty });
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
            // A leading Xing/Info or VBRI frame (Layer III only), which rusty_mp3 decodes as one
            // frame of silence, is dropped, then the stream is trimmed by the LAME tag and to the
            // frame count the tag gives, as Sound always read MP3.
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
            if mp4_lpcm_packet_frames(b).is_some_and(|n| u64::from(n) > MAX_PACKET_FRAMES) {
                return Err(long_packets());
            }
            let (demux, stream) = demux_first_audio(b, "mp4")?;
            check_packet_frames(&stream)?;
            if !matches!(stream.codec_id, CodecId::Aac | CodecId::Mp3 | CodecId::Mp2 | CodecId::Mp1 | CodecId::Pcm | CodecId::Flac | CodecId::Alac) {
                return Err(AudioError::Unsupported(format!("{:?} audio in MP4", stream.codec_id)));
            }
            // The length is counted by decoding: the decoded length, AAC priming included, with no
            // edit list applied.
            let info = info(format_of(stream.codec_id, detected), stream_sample_format(&stream), stream.sample_rate, stream.channels, 0)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None } }
        }
        Route::Matroska => {
            let (demux, stream) = demux_first_audio(b, "matroska")?;
            check_packet_frames(&stream)?;
            if !matches!(
                stream.codec_id,
                CodecId::Flac | CodecId::Mp3 | CodecId::Mp2 | CodecId::Mp1 | CodecId::Aac | CodecId::Vorbis | CodecId::Opus | CodecId::Pcm | CodecId::Alac
            ) {
                return Err(AudioError::Unsupported(format!("{:?} audio in Matroska", stream.codec_id)));
            }
            let rate = if stream.codec_id == CodecId::Opus { 48_000 } else { stream.sample_rate };
            // The length is counted by decoding.
            let info = info(format_of(stream.codec_id, detected), stream_sample_format(&stream), rate, stream.channels, 0)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None } }
        }
        Route::Wav => {
            crate::wav::check_info(b, 0)?;
            if !wav_extensible_guid_known(b) {
                return Err(AudioError::Unsupported("a WAVE_FORMAT_EXTENSIBLE sub-format GUID that is not a standard one".into()));
            }
            let (demux, stream) = demux_first_audio(b, "wav")?;
            // The length is counted by decoding (the native reader takes the WAVs that state it).
            let info = info(detected, stream_sample_format(&stream), stream.sample_rate, stream.channels, 0)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None } }
        }
        Route::Aiff => {
            // `rff-format-aiff` takes the compression types in the case Apple writes them; a
            // spelling it doesn't (`none`, `SOWT`, `23ni`, ...) is handed to it as the one it does.
            let compat = aiff_compat(b);
            let (demux, stream) = demux_first_audio(compat.as_deref().unwrap_or(b), "aiff")?;
            // The samples decide the length, as the demuxer reads them: COMM's frame count when it
            // agrees with them.
            let info = info(detected, stream_sample_format(&stream), stream.sample_rate, stream.channels, 0)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None } }
        }
        Route::Caf => {
            crate::caf::check(b, 0)?;
            // MPEG audio in CAF (`.mp1`/`.mp2`/`.mp3`), which `rff-format-caf` doesn't read: the data
            // chunk is the MPEG frames back to back, so rusty_mp3 takes it whole, with no trims
            // (as symphonia read it).
            if let Some((start, end)) = caf_mpeg_data(b) {
                let s = b.get(start..end).unwrap_or_default();
                let at = (0..s.len().min(MAX_PREFIX_SCAN)).find(|&p| synced_frame(s.get(p..).unwrap_or_default()) || mpeg_header(s.get(p..).unwrap_or_default()).is_some());
                let h = at.and_then(|p| mpeg_header(s.get(p..)?)).ok_or_else(|| AudioError::Malformed("CAF MPEG data without an MPEG frame".into()))?;
                let info = info(detected, SampleFormat::Compressed, h.sample_rate, h.channels, 0)?;
                return Ok(Head { info, kind: Kind::MpegIn { start, end } });
            }
            let (demux, stream) = demux_first_audio(b, "caf")?;
            check_packet_frames(&stream)?;
            // Decoded whole: `pakt` priming and remainder frames are not trimmed. The header length
            // is the packet table's valid-frame count (the CAF time base is the sample rate);
            // without one, the length is counted by decoding.
            let frames = stream.duration.and_then(|d| u64::try_from(d).ok()).unwrap_or(0);
            let info = info(format_of(stream.codec_id, detected), stream_sample_format(&stream), stream.sample_rate, stream.channels, frames)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds: None } }
        }
        Route::OggFlac => {
            let (demux, stream) = demux_first_audio(b, "ogg")?;
            if stream.codec_id != CodecId::Flac {
                return Err(AudioError::Malformed("Ogg FLAC stream without a FLAC header".into()));
            }
            // The Ogg reader trims the last page to its granule position.
            let headers = ogg_flac_header_packets(b).unwrap_or(2);
            let bounds = ogg_bounds(b, headers);
            let frames = bounds.as_ref().and_then(|x| x.last).unwrap_or(0);
            let info = info(format_of(CodecId::Flac, detected), stream_sample_format(&stream), stream.sample_rate, stream.channels, frames)?;
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds } }
        }
        Route::OggOpus | Route::OggVorbis => {
            // Vorbis is read the way FFmpeg reads it: a page cut short by the end of the file is left
            // out. `rff-format-ogg` drops a page that fails its CRC and the packets running through
            // it, and reads on from the next page.
            let b = if route == Route::OggVorbis { b.get(..ogg_whole_len(b)).unwrap_or(b) } else { b };
            let (demux, stream) = demux_first_audio(b, "ogg")?;
            let opus = stream.codec_id == CodecId::Opus;
            if opus != (route == Route::OggOpus) || !matches!(stream.codec_id, CodecId::Opus | CodecId::Vorbis) {
                return Err(AudioError::Malformed("the Ogg stream's codec changed after its first page".into()));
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
            Head { info, kind: Kind::Demuxed { demux, stream: Box::new(stream), bounds } }
        }
        Route::ImaWav => {
            let (hdr, data) = rusty_esp_audio_core::codec::wav::WavHeader::parse(b).map_err(|e| malformed(format!("{e:?}")))?;
            let rusty_esp_audio_core::codec::wav::WavCodec::ImaAdpcm { sample_rate_hz, channels, block_align, frames_per_block } = hdr.codec else {
                return Err(AudioError::Unsupported("not IMA ADPCM".into()));
            };
            let end = data.saturating_add(hdr.data_len as usize).min(b.len());
            let blocks = (end.saturating_sub(data) / usize::from(block_align).max(1)) as u64;
            let frames = blocks.saturating_mul(u64::from(frames_per_block));
            let info = info(detected, SampleFormat::Compressed, sample_rate_hz, u16::from(channels), frames)?;
            Head { info, kind: Kind::Ima }
        }
    })
}

/// Whether a WAV's `fmt ` chunk, if it is WAVE_FORMAT_EXTENSIBLE, names its sub-format with the
/// standard GUID (the KSDATAFORMAT base or the Ambisonic one) around its format code. The WAV
/// demuxer goes by the format code alone; a GUID that only starts like PCM is refused, as before.
fn wav_extensible_guid_known(b: &[u8]) -> bool {
    const BASE: [u8; 14] = [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71];
    const AMBISONIC: [u8; 14] = [0, 0, 0x21, 0x07, 0xD3, 0x11, 0x86, 0x44, 0xC8, 0xC1, 0xCA, 0, 0, 0];
    let mut pos = 12usize;
    while let (Some(id), Some(len)) = (b.get(pos..pos + 4), le_u32(b, pos + 4)) {
        let body = pos + 8;
        if id == b"fmt " {
            if crate::pcm::le_u16(b, body) != Some(0xFFFE) {
                return true;
            }
            return b.get(body + 26..body + 40).is_some_and(|tail| tail == BASE || tail == AMBISONIC);
        }
        let Some(next) = usize::try_from(len).ok().and_then(|n| body.checked_add(n + (n & 1))) else { return true };
        pos = next;
    }
    true
}

/// The audio bytes of a CAF whose `desc` names MPEG audio (`.mp1`, `.mp2`, `.mp3`): the `data`
/// chunk after its edit count, to the chunk's end (or the file's, for a size of -1).
fn caf_mpeg_data(b: &[u8]) -> Option<(usize, usize)> {
    // `caff`, version, flags, then `desc` (size 32): sample rate (f64), then the format ID.
    if b.get(8..12) != Some(b"desc") || !matches!(b.get(28..32), Some(b".mp1" | b".mp2" | b".mp3")) {
        return None;
    }
    let mut pos = 8usize;
    while let (Some(kind), Some(size)) = (b.get(pos..pos + 4), crate::pcm::be_u64(b, pos + 4)) {
        let body = pos + 12;
        if kind == b"data" {
            let start = body.checked_add(4)?.min(b.len());
            let end = if size == u64::MAX { b.len() } else { usize::try_from(size).ok().and_then(|n| body.checked_add(n)).map_or(b.len(), |e| e.min(b.len())) };
            return Some((start, end.max(start)));
        }
        pos = usize::try_from(size).ok().and_then(|n| body.checked_add(n))?;
    }
    None
}

/// An AIFF-C whose compression type `rff-format-aiff` takes under another spelling, with that
/// spelling: `none` and the upper-case forms symphonia accepted (`NONE`, `TWOS`, `SOWT`, `RAW `,
/// `IN24`, `IN32`), and `23ni` (32-bit little-endian), which is `sowt` at 32 bits. `None` when the
/// file needs nothing.
fn aiff_compat(b: &[u8]) -> Option<Vec<u8>> {
    if b.get(8..12) != Some(b"AIFC") {
        return None;
    }
    let mut pos = 12usize;
    while let (Some(kind), Some(len)) = (b.get(pos..pos + 4), be_u32(b, pos + 4)) {
        if kind == b"COMM" {
            // channels (2), frames (4), sample size (2), rate (10), then the compression type.
            let at = pos + 8 + 18;
            let tag: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
            let bits = be_u16(b, pos + 8 + 6)?;
            let to: &[u8; 4] = match &tag {
                b"none" => b"NONE",
                b"TWOS" => b"twos",
                b"SOWT" => b"sowt",
                b"RAW " => b"raw ",
                b"IN24" => b"in24",
                b"IN32" => b"in32",
                b"23ni" | b"23NI" if bits == 32 => b"sowt",
                _ => return None,
            };
            let mut out = b.to_vec();
            out.get_mut(at..at + 4)?.copy_from_slice(to);
            return Some(out);
        }
        let len = usize::try_from(len).ok()?;
        pos = pos.checked_add(8 + len + (len & 1))?;
    }
    None
}

/// The first audio stream of the container `name`, with its demuxer positioned after the header.
fn demux_first_audio(b: &[u8], name: &str) -> Result<(Box<dyn Demuxer>, Stream)> {
    let mut formats = FormatRegistry::new();
    rff_format_mp4::register(&mut formats);
    rff_format_mkv::register(&mut formats);
    rff_format_ogg::register(&mut formats);
    rff_format_wav::register(&mut formats);
    rff_format_aiff::register(&mut formats);
    rff_format_caf::register(&mut formats);
    let input = Box::new(Cursor::new(b.to_vec()));
    let mut demux = if name == "mp4" { formats.open_demuxer_seekable(name, input) } else { formats.open_demuxer(name, input) }.map_err(rff_err)?;
    let streams = demux.read_header().map_err(rff_err)?;
    let stream = streams
        .into_iter()
        .find(|s| s.media_type == MediaType::Audio && s.codec_id != CodecId::None)
        .ok_or_else(|| AudioError::Unsupported("no decodable audio track".into()))?;
    Ok((demux, stream))
}

/// Decode (or, when `count_only`, count) the whole stream.
fn run(b: &[u8], head: Head, count_only: bool) -> Result<(AudioInfo, AudioBuffer)> {
    let Head { mut info, kind } = head;
    let mut sink = Sink::new(count_only);
    sink.expect(info.frames, b.len());
    let declared = info.frames.saturating_mul(u64::from(info.channels.max(1)));
    match kind {
        Kind::Empty => {
            let buf = AudioBuffer::new(info.sample_rate, usize::from(info.channels), 0);
            return Ok((info, buf));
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
        Kind::MpegIn { start, end } => {
            if !count_only && declared > MAX_DECODE_SAMPLES {
                return Err(AudioError::TooLarge(format!("{declared} samples exceeds the decode limit")));
            }
            decode_mp3(b.get(start..end).unwrap_or_default(), &mut sink)?;
        }
        Kind::Demuxed { demux, stream, bounds } => {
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
            // HE-AAC decodes at twice the rate the container states.
            info.sample_rate = decode_packets(demux, &stream, bounds.as_ref(), &mut sink)?;
        }
    }
    sink.finish(info)
}

/// Decoded audio as it arrives, planar, after dropping `skip` leading frames and keeping at most
/// `room` more (the MP3 and Opus gapless trims, the Ogg end trim).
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
    /// authoritative for the channel count (its first block sets it).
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

    /// A frame from an rff decoder, in any sample layout the registry's decoders emit, scaled as
    /// integer PCM always was here: x / 2^(bits-1), and (x - 128) / 128 for unsigned 8-bit.
    fn audio(&mut self, a: &AudioFrame) -> Result<()> {
        let ch = usize::from(a.channels);
        if a.format == RffSampleFormat::F32Planar {
            let planes: Vec<Vec<f32>> = a.planes.iter().map(|p| p.as_chunks::<4>().0.iter().map(|&x| f32::from_le_bytes(x)).collect()).collect();
            let n = planes.iter().map(Vec::len).min().unwrap_or(0);
            return self.planar(&planes, n, |x| x);
        }
        let Some(data) = a.planes.first() else { return Ok(()) };
        let samples: Vec<f32> = match a.format {
            RffSampleFormat::F32 => data.as_chunks::<4>().0.iter().map(|&x| f32::from_le_bytes(x)).collect(),
            RffSampleFormat::F64 => data.as_chunks::<8>().0.iter().map(|&x| f64::from_le_bytes(x) as f32).collect(),
            RffSampleFormat::S16 => data.as_chunks::<2>().0.iter().map(|&x| f32::from(i16::from_le_bytes(x)) / 32_768.0).collect(),
            RffSampleFormat::S24 => data.as_chunks::<3>().0.iter().map(|&[x, y, z]| (i32::from_le_bytes([0, x, y, z]) >> 8) as f32 / 8_388_608.0).collect(),
            RffSampleFormat::S32 => data.as_chunks::<4>().0.iter().map(|&x| i32::from_le_bytes(x) as f32 / 2_147_483_648.0).collect(),
            RffSampleFormat::U8 => data.iter().map(|&x| (f32::from(x) - 128.0) / 128.0).collect(),
            other => return self.packet_error(format!("decoder output {} is not audio this reads", other.name())),
        };
        self.interleaved(&samples, ch)
    }

    /// Count a packet that failed to decode; give up after 1000 of them with nothing decoded.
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

/// After a frame that fails its checks, carry on: skip it and decode the frames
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
    // Bit-rate index 0 is free format: rusty_mp3 decodes it for Layers I and II, not Layer III.
    if version == 1 || bitrate == 15 || rate == 3 || (bitrate == 0 && layer == 3) {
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
    const L1_V1: [usize; 15] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448];
    const L2_V1: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    const L3_V1: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const L1_V2: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256];
    const L23_V2: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let table = match (layer, mpeg1) {
        (1, true) => &L1_V1,
        (2, true) => &L2_V1,
        (_, true) => &L3_V1,
        (1, false) => &L1_V2,
        _ => &L23_V2,
    };
    let kbps = *table.get(bitrate as usize)?;
    let sr = sample_rate as usize;
    // Frame length in bytes, header included; 0 for free format, whose length the header doesn't give.
    let frame_len = match layer {
        _ if kbps == 0 => 0,
        1 => (12_000 * kbps / sr + padding) * 4,
        3 if !mpeg1 => 72_000 * kbps / sr + padding,
        _ => 144_000 * kbps / sr + padding,
    };
    let spf = match layer {
        1 => 384,
        3 if !mpeg1 => 576,
        _ => 1152,
    };
    Some(Mpeg {
        layer,
        sample_rate,
        channels: if mono { 1 } else { 2 },
        has_crc: (h >> 16) & 1 == 0,
        frame_len,
        spf,
        side_info: match (mpeg1, mono) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        },
    })
}

/// What a Xing/Info frame says (read as Sound read it when symphonia decoded MP3).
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

/// The first sample entry of the first sound track of an MP4: (its start, the end of `stsd`).
fn mp4_first_sound_entry(b: &[u8]) -> Option<(usize, usize)> {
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
        return child(b, mdia, b"minf").and_then(|m| child(b, m, b"stbl")).and_then(|t| child(b, t, b"stsd")).map(|(s, e)| (s + 8, e));
    }
    None
}

/// The frames per packet a QuickTime version 2 sound description declares
/// (`constLPCMFramesPerAudioPacket`), if the first sound entry is one.
fn mp4_lpcm_packet_frames(b: &[u8]) -> Option<u32> {
    let (at, _) = mp4_first_sound_entry(b)?;
    // Entry header (8), reserved (6), data reference (2), then the version.
    if be_u16(b, at + 16)? != 2 {
        return None;
    }
    // After the version 0 fields (36 bytes from the entry's start): struct size, rate (f64),
    // channels, 0x7F000000, bits, flags, bytes per packet, then frames per packet.
    be_u32(b, at + 36 + 32)
}

/// Decode every packet of `stream`; returns the output sample rate. (Matroska's DiscardPadding
/// arrives on the packet and the Vorbis decoder applies it, as FFmpeg does.)
fn decode_packets(mut demux: Box<dyn Demuxer>, stream: &Stream, bounds: Option<&OggBounds>, sink: &mut Sink) -> Result<u32> {
    let mut dec = PacketDecoder::new(stream)?;
    let mut rate = if stream.codec_id == CodecId::Opus { 48_000 } else { stream.sample_rate };
    let pre_skip = opus_head(&stream.extradata).map_or(0, |h| u64::from(h.pre_skip));
    // `rff-codec-opus` (more than two channels) drops the pre-skip and trims the end itself.
    let own_trims = matches!(dec, PacketDecoder::Registry(_));
    match (stream.codec_id, bounds) {
        (CodecId::Opus, _) if own_trims => {}
        (CodecId::Opus, Some(bounds)) => {
            sink.skip = pre_skip;
            sink.room = bounds.last.map(|g| g.saturating_sub(pre_skip));
        }
        (CodecId::Opus, None) => sink.skip = pre_skip,
        (CodecId::Flac, Some(bounds)) => sink.room = bounds.last,
        _ => {}
    }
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
        if let Some(r) = dec.decode(&packet, sink)? {
            rate = r;
        }
    }
    dec.flush(sink)?;
    Ok(rate)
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
    /// The decoder the rff codec registry has for the codec: PCM, G.711, ADPCM, ALAC, and Opus
    /// with more than two channels.
    Registry(Box<dyn rff_codec::Decoder>),
}

/// A configured decoder from the rff codec registry.
fn registry_decoder(stream: &Stream) -> Result<Box<dyn rff_codec::Decoder>> {
    let mut codecs = rff_codec::CodecRegistry::new();
    rff_codec_pcm::register(&mut codecs);
    rff_codec_alac::register(&mut codecs);
    rff_codec_opus::register(&mut codecs);
    let mut dec = codecs.find_decoder(stream.codec_id).map_err(rff_err)?;
    let params = rff_codec::CodecParams {
        codec_id: stream.codec_id,
        sample_rate: if stream.codec_id == CodecId::Opus { 48_000 } else { stream.sample_rate },
        channels: stream.channels,
        sample_format: stream.sample_format,
        extradata: stream.extradata.clone(),
        ..Default::default()
    };
    dec.configure(&params).map_err(rff_err)?;
    Ok(dec)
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
    fn new(stream: &Stream) -> Result<Self> {
        Ok(match stream.codec_id {
            CodecId::Flac => {
                let si = flac_streaminfo(&stream.extradata).ok_or_else(|| AudioError::Malformed("FLAC track without STREAMINFO".into()))?;
                let bits = flac_bits(&stream.extradata).unwrap_or(16).clamp(1, 32);
                let prefix = [&b"fLaC\x80\0\0\x22"[..], si].concat();
                PacketDecoder::Flac { prefix, scratch: Vec::new(), chans: Vec::new(), scale: 1.0 / (1u64 << (bits - 1)) as f32 }
            }
            // rusty_mp3 decodes all three layers; MP4 labels Layer I/II under its MP3 object types.
            CodecId::Mp3 | CodecId::Mp2 | CodecId::Mp1 => PacketDecoder::Mp3(Box::default()),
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
                if head.channels == 0 {
                    return Err(AudioError::Malformed("0-channel Opus".into()));
                }
                // Multistream (mapping families 1 and 255); families 2 and 3 (ambisonics) are refused.
                if head.channels > 2 || head.mapping > 1 {
                    return Ok(PacketDecoder::Registry(registry_decoder(stream)?));
                }
                let channels = usize::from(head.channels);
                let dec = rusty_opus::OpusDecoder::new(48_000, channels).map_err(|e| malformed(format!("Opus: {e}")))?;
                let gain = if head.gain_q8 == 0 { 1.0 } else { 10f32.powf(f32::from(head.gain_q8) / (20.0 * 256.0)) };
                PacketDecoder::Opus { dec: Box::new(dec), channels, buf: vec![0.0; OPUS_MAX_FRAME * channels], gain }
            }
            _ => PacketDecoder::Registry(registry_decoder(stream)?),
        })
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
            PacketDecoder::Registry(dec) => {
                if let Err(e) = dec.send_packet(packet) {
                    sink.packet_error(e)?;
                    return Ok(None);
                }
                drain_registry(dec.as_mut(), sink)
            }
        }
    }

    fn flush(&mut self, sink: &mut Sink) -> Result<()> {
        match self {
            PacketDecoder::Mp3(dec) => {
                dec.flush();
                drain_mp3(dec, sink)
            }
            PacketDecoder::Registry(dec) => {
                dec.flush();
                drain_registry(dec.as_mut(), sink).map(drop)
            }
            _ => Ok(()),
        }
    }
}

/// Take every frame a registry decoder has ready; returns the last frame's rate.
fn drain_registry(dec: &mut dyn rff_codec::Decoder, sink: &mut Sink) -> Result<Option<u32>> {
    let mut rate = None;
    loop {
        match dec.receive_frame() {
            Ok(Frame::Audio(a)) => {
                sink.audio(&a)?;
                if a.sample_rate > 0 {
                    rate = Some(a.sample_rate);
                }
            }
            Ok(_) => {}
            Err(RffError::Again | RffError::Eof) => return Ok(rate),
            Err(e) => {
                sink.packet_error(e)?;
                return Ok(rate);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Ogg

/// The codec of the first packet of an Ogg file: Opus, Vorbis or FLAC.
fn ogg_codec(b: &[u8]) -> Option<Route> {
    let segments = usize::from(*b.get(26)?);
    let packet = b.get(27 + segments..)?;
    if packet.starts_with(b"OpusHead") {
        Some(Route::OggOpus)
    } else if packet.starts_with(b"\x01vorbis") {
        Some(Route::OggVorbis)
    } else if packet.starts_with(b"\x7fFLAC") {
        Some(Route::OggFlac)
    } else {
        None
    }
}

/// The header packets of an Ogg FLAC stream: the mapping's first packet, plus the count it gives
/// of the metadata packets after it (`None` when it says "unknown").
fn ogg_flac_header_packets(b: &[u8]) -> Option<usize> {
    let segments = usize::from(*b.get(26)?);
    let n = be_u16(b.get(27 + segments..)?, 7)?;
    (n > 0).then_some(1 + usize::from(n))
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

/// Where an Ogg file's pages end once a final page cut short by the end of the file is left out, as
/// FFmpeg leaves it out (`rff-format-ogg` returns such a page clamped). Pages are stepped over by
/// their lengths; where a page doesn't start, the next `OggS` is looked for, as the demuxer resyncs
/// after a damaged page. Only a page that runs past the end of the file, with no `OggS` after its
/// own, is cut.
fn ogg_whole_len(b: &[u8]) -> usize {
    let next_page = |from: usize| b.get(from..).and_then(|s| s.windows(4).position(|w| w == b"OggS")).map(|i| from + i);
    let mut pos = 0usize;
    while let Some(start) = next_page(pos) {
        let page = b.get(start..).unwrap_or_default();
        let len = page
            .get(26)
            .and_then(|&n| page.get(27..27 + usize::from(n)))
            .map(|lacing| 27 + lacing.len() + lacing.iter().map(|&l| usize::from(l)).sum::<usize>());
        match len {
            Some(len) if len <= page.len() => pos = start + len,
            _ => return if next_page(start + 4).is_some() { b.len() } else { start },
        }
    }
    b.len()
}

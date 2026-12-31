use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// RFC 3533: max Ogg page size = 27-byte header + 255 segment bytes + (255 * 255) payload.
const OGG_MAX_PAGE_SIZE: u64 = 65_307;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioGateError {
    Load(String),
    Config(String),
}

impl fmt::Display for AudioGateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(msg) | Self::Config(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for AudioGateError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Wav,
    Flac,
    Ogg,
}

impl AudioFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::Ogg => "ogg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavEncoding {
    Pcm8,
    Pcm16,
    Pcm24,
    Float32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopRegion {
    pub start_sample: u64,
    pub end_sample: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavStreamSpec {
    pub data_offset: u64,
    pub data_len: u64,
    pub encoding: WavEncoding,
    pub block_align: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub total_frames: u64,
}

#[derive(Debug, Clone)]
pub struct AudioInfo {
    pub file_path: PathBuf,
    pub format: AudioFormat,
    pub file_size: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: Option<u16>,
    pub duration_seconds: Option<f64>,
    pub total_samples: Option<u64>,
    pub nominal_bitrate: Option<i32>,
    pub loops: Vec<LoopRegion>,
    pub wav_spec: Option<WavStreamSpec>,
}

pub fn load_audio_header(path: &Path) -> Result<AudioInfo, AudioGateError> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AudioGateError::Load(format!("File not found: {}", path.display()))
        } else {
            AudioGateError::Load(format!("Failed to stat {}: {e}", path.display()))
        }
    })?;
    if !meta.is_file() {
        return Err(AudioGateError::Load(format!(
            "Not a regular file: {}",
            path.display()
        )));
    }
    let file_size = meta.len();

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let mut file = File::open(path)
        .map_err(|e| AudioGateError::Load(format!("Failed to open {}: {e}", path.display())))?;

    match ext.as_str() {
        "wav" => parse_wav(path, &mut file, file_size),
        "flac" => parse_flac(path, &mut file, file_size),
        "ogg" => parse_ogg_vorbis(path, &mut file, file_size),
        _ => Err(AudioGateError::Load(format!(
            "Unsupported audio extension '.{ext}': {}",
            path.display()
        ))),
    }
}

fn read_exact_or_err(file: &mut File, buf: &mut [u8], context: &str) -> Result<(), AudioGateError> {
    file.read_exact(buf)
        .map_err(|e| AudioGateError::Load(format!("{context}: {e}")))
}

fn parse_wav(path: &Path, file: &mut File, file_size: u64) -> Result<AudioInfo, AudioGateError> {
    if file_size < 12 {
        return Err(AudioGateError::Load(format!(
            "Truncated RIFF header in {}: got {file_size} bytes",
            path.display()
        )));
    }

    let mut riff = [0u8; 12];
    read_exact_or_err(
        file,
        &mut riff,
        &format!("Failed reading RIFF header in {}", path.display()),
    )?;
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return Err(AudioGateError::Load(format!(
            "Invalid WAV RIFF/WAVE header in {}",
            path.display()
        )));
    }

    let riff_size = u64::from(u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]));
    if riff_size + 8 > file_size {
        return Err(AudioGateError::Load(format!(
            "Truncated WAV file {}: RIFF declares {} bytes, file has {file_size}",
            path.display(),
            riff_size + 8
        )));
    }

    let limit = file_size.min(riff_size + 8);
    let mut offset: u64 = 12;
    let mut fmt_tag: Option<u16> = None;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut block_align: u16 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut data_span: Option<(u64, u64)> = None;
    let mut loops = Vec::new();

    while offset + 8 <= limit {
        let mut chdr = [0u8; 8];
        read_exact_or_err(
            file,
            &mut chdr,
            &format!("Truncated WAV chunk header in {}", path.display()),
        )?;
        let chunk_id = [chdr[0], chdr[1], chdr[2], chdr[3]];
        let chunk_size = u64::from(u32::from_le_bytes([chdr[4], chdr[5], chdr[6], chdr[7]]));
        offset += 8;

        if offset + chunk_size > limit {
            return Err(AudioGateError::Load(format!(
                "Truncated WAV chunk {:?} in {}: needs {chunk_size} bytes",
                String::from_utf8_lossy(&chunk_id),
                path.display()
            )));
        }

        // RIFF chunks are word-aligned; odd-sized chunks include 1 trailing pad byte.
        let padded_skip = chunk_size + (chunk_size & 1);
        match &chunk_id {
            b"fmt " => {
                if chunk_size < 16 {
                    return Err(AudioGateError::Load(format!(
                        "WAV fmt chunk too small ({chunk_size} bytes) in {}",
                        path.display()
                    )));
                }
                let read_len = usize::try_from(chunk_size.min(40)).unwrap_or(40);
                let mut fmt_buf = [0u8; 40];
                read_exact_or_err(
                    file,
                    &mut fmt_buf[..read_len],
                    &format!("Failed reading WAV fmt chunk in {}", path.display()),
                )?;
                let mut tag = u16::from_le_bytes([fmt_buf[0], fmt_buf[1]]);
                channels = u16::from_le_bytes([fmt_buf[2], fmt_buf[3]]);
                sample_rate = u32::from_le_bytes([fmt_buf[4], fmt_buf[5], fmt_buf[6], fmt_buf[7]]);
                block_align = u16::from_le_bytes([fmt_buf[12], fmt_buf[13]]);
                bits_per_sample = u16::from_le_bytes([fmt_buf[14], fmt_buf[15]]);

                if tag == WAVE_FORMAT_EXTENSIBLE && read_len >= 40 {
                    let valid_bits = u16::from_le_bytes([fmt_buf[18], fmt_buf[19]]);
                    tag = u16::from_le_bytes([fmt_buf[24], fmt_buf[25]]);
                    if valid_bits > 0 {
                        bits_per_sample = valid_bits;
                    }
                }
                fmt_tag = Some(tag);

                let rem = padded_skip.saturating_sub(read_len as u64);
                if rem > 0 {
                    file.seek(SeekFrom::Current(rem as i64)).map_err(|e| {
                        AudioGateError::Load(format!("Seek failed in {}: {e}", path.display()))
                    })?;
                }
            }
            b"data" => {
                data_span = Some((offset, chunk_size));
                file.seek(SeekFrom::Current(padded_skip as i64))
                    .map_err(|e| {
                        AudioGateError::Load(format!("Seek failed in {}: {e}", path.display()))
                    })?;
            }
            b"smpl" if chunk_size >= 36 => {
                let mut smpl_hdr = [0u8; 36];
                read_exact_or_err(
                    file,
                    &mut smpl_hdr,
                    &format!("Failed reading WAV smpl chunk in {}", path.display()),
                )?;
                let num_loops =
                    u32::from_le_bytes([smpl_hdr[28], smpl_hdr[29], smpl_hdr[30], smpl_hdr[31]]);
                let mut consumed: u64 = 36;
                let mut loop_buf = [0u8; 24];
                for _ in 0..num_loops {
                    if consumed + 24 > chunk_size {
                        break;
                    }
                    read_exact_or_err(
                        file,
                        &mut loop_buf,
                        &format!("Failed reading WAV smpl loop in {}", path.display()),
                    )?;
                    let start =
                        u32::from_le_bytes([loop_buf[8], loop_buf[9], loop_buf[10], loop_buf[11]]);
                    let end = u32::from_le_bytes([
                        loop_buf[12],
                        loop_buf[13],
                        loop_buf[14],
                        loop_buf[15],
                    ]);
                    loops.push(LoopRegion {
                        start_sample: u64::from(start),
                        end_sample: u64::from(end),
                    });
                    consumed += 24;
                }
                let rem = padded_skip.saturating_sub(consumed);
                if rem > 0 {
                    file.seek(SeekFrom::Current(rem as i64)).map_err(|e| {
                        AudioGateError::Load(format!("Seek failed in {}: {e}", path.display()))
                    })?;
                }
            }
            _ => {
                file.seek(SeekFrom::Current(padded_skip as i64))
                    .map_err(|e| {
                        AudioGateError::Load(format!("Seek failed in {}: {e}", path.display()))
                    })?;
            }
        }
        offset += padded_skip;
    }

    let tag = fmt_tag.ok_or_else(|| {
        AudioGateError::Load(format!(
            "Missing required WAV 'fmt ' chunk in {}",
            path.display()
        ))
    })?;
    let (data_offset, data_len) = data_span.ok_or_else(|| {
        AudioGateError::Load(format!(
            "Missing required WAV 'data' chunk in {}",
            path.display()
        ))
    })?;
    if channels == 0 || sample_rate == 0 || block_align == 0 {
        return Err(AudioGateError::Load(format!(
            "Invalid WAV format parameters in {}",
            path.display()
        )));
    }
    if block_align % channels != 0 || data_len % u64::from(block_align) != 0 {
        return Err(AudioGateError::Load(format!(
            "WAV data chunk size is not aligned to block_align in {}",
            path.display()
        )));
    }

    let bytes_per_sample = block_align / channels;
    let encoding = match (tag, bits_per_sample, bytes_per_sample) {
        (WAVE_FORMAT_PCM, 8, 1) => WavEncoding::Pcm8,
        (WAVE_FORMAT_PCM, 16, 2) => WavEncoding::Pcm16,
        (WAVE_FORMAT_PCM, 24, 3) => WavEncoding::Pcm24,
        (WAVE_FORMAT_IEEE_FLOAT, 32, 4) => WavEncoding::Float32,
        _ => {
            return Err(AudioGateError::Load(format!(
                "Unsupported WAV encoding (format=0x{tag:04X}, bit_depth={bits_per_sample}) in {}",
                path.display()
            )));
        }
    };

    let total_frames = data_len / u64::from(block_align);
    let duration = total_frames as f64 / f64::from(sample_rate);

    Ok(AudioInfo {
        file_path: path.to_path_buf(),
        format: AudioFormat::Wav,
        file_size,
        sample_rate,
        channels,
        bit_depth: Some(bits_per_sample),
        duration_seconds: Some(duration),
        total_samples: Some(total_frames),
        nominal_bitrate: None,
        loops,
        wav_spec: Some(WavStreamSpec {
            data_offset,
            data_len,
            encoding,
            block_align,
            channels,
            sample_rate,
            total_frames,
        }),
    })
}

fn parse_flac(path: &Path, file: &mut File, file_size: u64) -> Result<AudioInfo, AudioGateError> {
    // O(1) I/O: read only the 4-byte magic + 4-byte block header + 34-byte STREAMINFO.
    if file_size < 42 {
        return Err(AudioGateError::Load(format!(
            "Truncated FLAC header in {}: got {file_size} bytes",
            path.display()
        )));
    }
    let mut buf = [0u8; 42];
    read_exact_or_err(
        file,
        &mut buf,
        &format!("Failed reading FLAC STREAMINFO in {}", path.display()),
    )?;
    if &buf[0..4] != b"fLaC" {
        return Err(AudioGateError::Load(format!(
            "Invalid FLAC magic in {}",
            path.display()
        )));
    }

    let block_type = buf[4] & 0x7F;
    let block_len = (u32::from(buf[5]) << 16) | (u32::from(buf[6]) << 8) | u32::from(buf[7]);
    if block_type != 0 || block_len != 34 {
        return Err(AudioGateError::Load(format!(
            "Expected 34-byte FLAC STREAMINFO block first in {}, got type={block_type}, length={block_len}",
            path.display()
        )));
    }

    // STREAMINFO bytes 10..18 (file bytes 18..26) pack big-endian:
    // sample_rate (20b) | channels-1 (3b) | bps-1 (5b) | total_samples (36b).
    let packed = u64::from_be_bytes([
        buf[18], buf[19], buf[20], buf[21], buf[22], buf[23], buf[24], buf[25],
    ]);
    let sample_rate = ((packed >> 44) & 0xF_FFFF) as u32;
    let channels = (((packed >> 41) & 0x07) + 1) as u16;
    let bit_depth = (((packed >> 36) & 0x1F) + 1) as u16;
    let total_samples = packed & 0xF_FFFF_FFFF;

    if sample_rate == 0 {
        return Err(AudioGateError::Load(format!(
            "Invalid FLAC sample rate (0) in {}",
            path.display()
        )));
    }

    let duration = if total_samples > 0 {
        Some(total_samples as f64 / f64::from(sample_rate))
    } else {
        None
    };

    Ok(AudioInfo {
        file_path: path.to_path_buf(),
        format: AudioFormat::Flac,
        file_size,
        sample_rate,
        channels,
        bit_depth: Some(bit_depth),
        duration_seconds: duration,
        total_samples: (total_samples > 0).then_some(total_samples),
        nominal_bitrate: None,
        loops: Vec::new(),
        wav_spec: None,
    })
}

fn parse_ogg_vorbis(
    path: &Path,
    file: &mut File,
    file_size: u64,
) -> Result<AudioInfo, AudioGateError> {
    if file_size < 58 {
        return Err(AudioGateError::Load(format!(
            "Truncated OGG Vorbis header in {}: got {file_size} bytes",
            path.display()
        )));
    }

    let mut page0_hdr = [0u8; 27];
    read_exact_or_err(
        file,
        &mut page0_hdr,
        &format!("Failed reading OGG page header in {}", path.display()),
    )?;
    if &page0_hdr[0..4] != b"OggS" {
        return Err(AudioGateError::Load(format!(
            "Invalid OGG capture pattern in {}",
            path.display()
        )));
    }
    if page0_hdr[4] != 0 {
        return Err(AudioGateError::Load(format!(
            "Unsupported OGG page version {} in {}",
            page0_hdr[4],
            path.display()
        )));
    }

    let num_segments = usize::from(page0_hdr[26]);
    if 27 + (num_segments as u64) > file_size {
        return Err(AudioGateError::Load(format!(
            "Truncated OGG segment table in {}",
            path.display()
        )));
    }
    let mut seg_table = vec![0u8; num_segments];
    read_exact_or_err(
        file,
        &mut seg_table,
        &format!("Failed reading OGG segment table in {}", path.display()),
    )?;
    let body_len: usize = seg_table.iter().map(|&b| usize::from(b)).sum();
    if body_len < 30 || 27 + (num_segments as u64) + (body_len as u64) > file_size {
        return Err(AudioGateError::Load(format!(
            "Truncated OGG Vorbis identification packet in {}",
            path.display()
        )));
    }

    let mut id_hdr = [0u8; 30];
    read_exact_or_err(
        file,
        &mut id_hdr,
        &format!("Failed reading Vorbis ID header in {}", path.display()),
    )?;
    if &id_hdr[0..7] != b"\x01vorbis" {
        return Err(AudioGateError::Load(format!(
            "Missing Vorbis identification header in {}",
            path.display()
        )));
    }

    let vorbis_ver = u32::from_le_bytes([id_hdr[7], id_hdr[8], id_hdr[9], id_hdr[10]]);
    let channels = u16::from(id_hdr[11]);
    let sample_rate = u32::from_le_bytes([id_hdr[12], id_hdr[13], id_hdr[14], id_hdr[15]]);
    let nominal_bitrate = i32::from_le_bytes([id_hdr[20], id_hdr[21], id_hdr[22], id_hdr[23]]);
    let framing_flag = id_hdr[29];

    if vorbis_ver != 0 || channels == 0 || sample_rate == 0 || (framing_flag & 1) == 0 {
        return Err(AudioGateError::Load(format!(
            "Invalid Vorbis identification header parameters in {}",
            path.display()
        )));
    }

    // O(1) I/O duration: seek to the trailing RFC 3533 window (max 65,307 bytes) to locate
    // the final OggS page and read its granule position without scanning the whole file.
    let tail_start = file_size.saturating_sub(OGG_MAX_PAGE_SIZE);
    let tail_len = (file_size - tail_start) as usize;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| AudioGateError::Load(format!("Seek failed in {}: {e}", path.display())))?;
    let mut tail = vec![0u8; tail_len];
    read_exact_or_err(
        file,
        &mut tail,
        &format!("Failed reading OGG tail window in {}", path.display()),
    )?;

    let mut max_granule: i64 = -1;
    let mut i = 0usize;
    while i + 27 <= tail.len() {
        if &tail[i..i + 4] == b"OggS" && tail[i + 4] == 0 {
            let segs = usize::from(tail[i + 26]);
            if i + 27 + segs <= tail.len() {
                let page_body: usize = tail[i + 27..i + 27 + segs]
                    .iter()
                    .map(|&b| usize::from(b))
                    .sum();
                if i + 27 + segs + page_body <= tail.len() {
                    let granule = i64::from_le_bytes([
                        tail[i + 6],
                        tail[i + 7],
                        tail[i + 8],
                        tail[i + 9],
                        tail[i + 10],
                        tail[i + 11],
                        tail[i + 12],
                        tail[i + 13],
                    ]);
                    if granule > max_granule {
                        max_granule = granule;
                    }
                    i += 27 + segs + page_body;
                    continue;
                }
            }
        }
        i += 1;
    }

    let total_samples = (max_granule > 0).then_some(max_granule as u64);
    let duration = total_samples.map(|s| s as f64 / f64::from(sample_rate));

    Ok(AudioInfo {
        file_path: path.to_path_buf(),
        format: AudioFormat::Ogg,
        file_size,
        sample_rate,
        channels,
        bit_depth: None,
        duration_seconds: duration,
        total_samples,
        nominal_bitrate: (nominal_bitrate > 0).then_some(nominal_bitrate),
        loops: Vec::new(),
        wav_spec: None,
    })
}

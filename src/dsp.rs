use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::headers::{AudioGateError, AudioInfo, WavEncoding, WavStreamSpec};

const STREAM_BUFFER_TARGET_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct DspParams {
    pub clip_threshold: f32,
    pub clip_consecutive_samples: u32,
    pub max_dc_offset: f64,
    pub silence_threshold: f32,
    pub max_loop_seam_delta: f32,
}

#[derive(Debug, Clone)]
pub struct ClipIssue {
    pub channel: usize,
    pub peak: f32,
    pub consecutive_samples: u32,
    pub has_non_finite: bool,
}

#[derive(Debug, Clone)]
pub struct DcOffsetIssue {
    pub channel: usize,
    pub offset: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct SilenceMetrics {
    pub leading_ms: f64,
    pub trailing_ms: f64,
    pub all_silent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopSource {
    Smpl,
    Filename,
}

impl LoopSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smpl => "smpl",
            Self::Filename => "filename",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoopSeamIssue {
    pub channel: usize,
    pub start_sample: u64,
    pub end_sample: u64,
    pub delta: f32,
    pub source: LoopSource,
}

#[derive(Debug, Clone)]
pub struct DspReport {
    pub clip_issues: Vec<ClipIssue>,
    pub dc_issues: Vec<DcOffsetIssue>,
    pub silence: SilenceMetrics,
    pub loop_issues: Vec<LoopSeamIssue>,
}

/// Match common loop filename tokens (`*_loop.wav`, `*-loop.wav`, `loop_01.wav`)
/// without falsely matching words like `bloop.wav` or `sloop.wav`.
pub fn is_loop_filename(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = stem.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while pos + 4 <= bytes.len() {
        if &bytes[pos..pos + 4] == b"loop" {
            let left_ok = pos == 0 || matches!(bytes[pos - 1], b'_' | b'-' | b' ');
            let right_ok = pos + 4 == bytes.len()
                || matches!(bytes[pos + 4], b'_' | b'-' | b' ' | b'0'..=b'9');
            if left_ok && right_ok {
                return true;
            }
        }
        pos += 1;
    }
    false
}

struct LoopProbe {
    start: u64,
    end: u64,
    source: LoopSource,
    // Captured 4-point boundary window per channel: [start, start+1, end-1, end].
    s_start: Vec<f32>,
    s_start_next: Vec<f32>,
    s_end_prev: Vec<f32>,
    s_end: Vec<f32>,
}

impl LoopProbe {
    fn new(start: u64, end: u64, source: LoopSource, channels: usize) -> Self {
        Self {
            start,
            end,
            source,
            s_start: vec![0.0; channels],
            s_start_next: vec![0.0; channels],
            s_end_prev: vec![0.0; channels],
            s_end: vec![0.0; channels],
        }
    }

    #[inline]
    fn capture_sample(&mut self, frame: u64, ch: usize, sample: f32) {
        if frame == self.start {
            self.s_start[ch] = sample;
        }
        if frame == self.start + 1 {
            self.s_start_next[ch] = sample;
        }
        if self.end > 0 && frame == self.end - 1 {
            self.s_end_prev[ch] = sample;
        }
        if frame == self.end {
            self.s_end[ch] = sample;
        }
    }

    /// Compute slope-compensated wrap discontinuity from end -> start.
    /// Subtracting the average local 1-sample slope avoids false positives on clean
    /// high-frequency periodic sine loops while preserving click steps at hard cuts.
    fn max_discontinuity(&self) -> (usize, f32) {
        let mut worst_ch = 0usize;
        let mut worst_delta = 0.0f32;
        let has_slope_neighbors = self.end >= self.start + 2;

        for ch in 0..self.s_start.len() {
            let a = self.s_end[ch];
            let b = self.s_start[ch];
            let delta = if !a.is_finite() || !b.is_finite() {
                f32::INFINITY
            } else {
                let raw_step = b - a;
                if has_slope_neighbors {
                    let prev = self.s_end_prev[ch];
                    let next = self.s_start_next[ch];
                    if prev.is_finite() && next.is_finite() {
                        let avg_slope = 0.5 * ((a - prev) + (next - b));
                        (raw_step - avg_slope).abs()
                    } else {
                        raw_step.abs()
                    }
                } else {
                    raw_step.abs()
                }
            };
            if delta > worst_delta {
                worst_delta = delta;
                worst_ch = ch;
            }
        }
        (worst_ch, worst_delta)
    }
}

struct ChannelState {
    peak: f32,
    clip_run: u32,
    max_clip_run: u32,
    has_non_finite: bool,
    sum: f64,
}

impl ChannelState {
    fn new() -> Self {
        Self {
            peak: 0.0,
            clip_run: 0,
            max_clip_run: 0,
            has_non_finite: false,
            sum: 0.0,
        }
    }

    #[inline(always)]
    fn push_finite(&mut self, sample: f32, clip_threshold: f32) {
        self.sum += f64::from(sample);
        let mag = sample.abs();
        if mag > self.peak {
            self.peak = mag;
        }
        if mag >= clip_threshold {
            self.clip_run += 1;
            if self.clip_run > self.max_clip_run {
                self.max_clip_run = self.clip_run;
            }
        } else {
            self.clip_run = 0;
        }
    }

    #[inline(always)]
    fn push_float(&mut self, sample: f32, clip_threshold: f32) {
        if !sample.is_finite() {
            self.has_non_finite = true;
            self.clip_run += 1;
            if self.clip_run > self.max_clip_run {
                self.max_clip_run = self.clip_run;
            }
            return;
        }
        self.push_finite(sample, clip_threshold);
    }
}

struct StreamAccumulator {
    channels: usize,
    states: Vec<ChannelState>,
    probes: Vec<LoopProbe>,
    frame_buf: Vec<f32>,
    frame_idx: u64,
    first_active: Option<u64>,
    last_active: Option<u64>,
    clip_threshold: f32,
    silence_threshold: f32,
}

impl StreamAccumulator {
    fn new(channels: usize, probes: Vec<LoopProbe>, params: DspParams) -> Self {
        let states = (0..channels).map(|_| ChannelState::new()).collect();
        Self {
            channels,
            states,
            probes,
            frame_buf: vec![0.0f32; channels],
            frame_idx: 0,
            first_active: None,
            last_active: None,
            clip_threshold: params.clip_threshold,
            silence_threshold: params.silence_threshold,
        }
    }

    #[inline(always)]
    fn push_mono_finite(&mut self, sample: f32, has_probes: bool) {
        let frame = self.frame_idx;
        self.states[0].push_finite(sample, self.clip_threshold);

        if sample.abs() > self.silence_threshold {
            if self.first_active.is_none() {
                self.first_active = Some(frame);
            }
            self.last_active = Some(frame);
        }

        if has_probes {
            for probe in &mut self.probes {
                probe.capture_sample(frame, 0, sample);
            }
        }
        self.frame_idx = frame + 1;
    }

    #[inline(always)]
    fn push_mono_float(&mut self, sample: f32, has_probes: bool) {
        let frame = self.frame_idx;
        self.states[0].push_float(sample, self.clip_threshold);

        if !sample.is_finite() || sample.abs() > self.silence_threshold {
            if self.first_active.is_none() {
                self.first_active = Some(frame);
            }
            self.last_active = Some(frame);
        }

        if has_probes {
            for probe in &mut self.probes {
                probe.capture_sample(frame, 0, sample);
            }
        }
        self.frame_idx = frame + 1;
    }

    #[inline(always)]
    fn commit_multi_frame(&mut self, is_float: bool, has_probes: bool) {
        let frame = self.frame_idx;
        let mut active = false;
        let clip_th = self.clip_threshold;
        let sil_th = self.silence_threshold;

        if is_float {
            for (ch, &sample) in self.frame_buf.iter().enumerate() {
                self.states[ch].push_float(sample, clip_th);
                if !sample.is_finite() || sample.abs() > sil_th {
                    active = true;
                }
            }
        } else {
            for (ch, &sample) in self.frame_buf.iter().enumerate() {
                self.states[ch].push_finite(sample, clip_th);
                if sample.abs() > sil_th {
                    active = true;
                }
            }
        }

        if active {
            if self.first_active.is_none() {
                self.first_active = Some(frame);
            }
            self.last_active = Some(frame);
        }

        if has_probes {
            for probe in &mut self.probes {
                for (ch, &sample) in self.frame_buf.iter().enumerate() {
                    probe.capture_sample(frame, ch, sample);
                }
            }
        }
        self.frame_idx = frame + 1;
    }

    fn process_chunk(&mut self, chunk: &[u8], encoding: WavEncoding) {
        let has_probes = !self.probes.is_empty();
        if self.channels == 1 {
            self.process_mono_chunk(chunk, encoding, has_probes);
        } else {
            self.process_multi_chunk(chunk, encoding, has_probes);
        }
    }

    fn process_mono_chunk(&mut self, chunk: &[u8], encoding: WavEncoding, has_probes: bool) {
        match encoding {
            WavEncoding::Pcm8 => {
                const INV: f32 = 1.0 / 128.0;
                if has_probes {
                    for &b in chunk {
                        self.push_mono_finite((f32::from(b) - 128.0) * INV, true);
                    }
                } else {
                    for &b in chunk {
                        self.push_mono_finite((f32::from(b) - 128.0) * INV, false);
                    }
                }
            }
            WavEncoding::Pcm16 => {
                const INV: f32 = 1.0 / 32768.0;
                if has_probes {
                    for pair in chunk.chunks_exact(2) {
                        let s = i16::from_le_bytes([pair[0], pair[1]]);
                        self.push_mono_finite(f32::from(s) * INV, true);
                    }
                } else {
                    for pair in chunk.chunks_exact(2) {
                        let s = i16::from_le_bytes([pair[0], pair[1]]);
                        self.push_mono_finite(f32::from(s) * INV, false);
                    }
                }
            }
            WavEncoding::Pcm24 => {
                // 24-bit signed little-endian PCM: shift left 8 into i32 then arithmetic right-shift 8.
                const INV: f32 = 1.0 / 8_388_608.0;
                if has_probes {
                    for tri in chunk.chunks_exact(3) {
                        let signed = i32::from_le_bytes([0, tri[0], tri[1], tri[2]]) >> 8;
                        self.push_mono_finite((signed as f32) * INV, true);
                    }
                } else {
                    for tri in chunk.chunks_exact(3) {
                        let signed = i32::from_le_bytes([0, tri[0], tri[1], tri[2]]) >> 8;
                        self.push_mono_finite((signed as f32) * INV, false);
                    }
                }
            }
            WavEncoding::Float32 => {
                for quad in chunk.chunks_exact(4) {
                    let s = f32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]);
                    self.push_mono_float(s, has_probes);
                }
            }
        }
    }

    fn process_multi_chunk(&mut self, chunk: &[u8], encoding: WavEncoding, has_probes: bool) {
        let ch = self.channels;
        match encoding {
            WavEncoding::Pcm8 => {
                const INV: f32 = 1.0 / 128.0;
                for raw_frame in chunk.chunks_exact(ch) {
                    for (dst, &b) in self.frame_buf.iter_mut().zip(raw_frame) {
                        *dst = (f32::from(b) - 128.0) * INV;
                    }
                    self.commit_multi_frame(false, has_probes);
                }
            }
            WavEncoding::Pcm16 => {
                const INV: f32 = 1.0 / 32768.0;
                for raw_frame in chunk.chunks_exact(ch * 2) {
                    for (dst, pair) in self.frame_buf.iter_mut().zip(raw_frame.chunks_exact(2)) {
                        *dst = f32::from(i16::from_le_bytes([pair[0], pair[1]])) * INV;
                    }
                    self.commit_multi_frame(false, has_probes);
                }
            }
            WavEncoding::Pcm24 => {
                const INV: f32 = 1.0 / 8_388_608.0;
                for raw_frame in chunk.chunks_exact(ch * 3) {
                    for (dst, tri) in self.frame_buf.iter_mut().zip(raw_frame.chunks_exact(3)) {
                        let signed = i32::from_le_bytes([0, tri[0], tri[1], tri[2]]) >> 8;
                        *dst = (signed as f32) * INV;
                    }
                    self.commit_multi_frame(false, has_probes);
                }
            }
            WavEncoding::Float32 => {
                for raw_frame in chunk.chunks_exact(ch * 4) {
                    for (dst, quad) in self.frame_buf.iter_mut().zip(raw_frame.chunks_exact(4)) {
                        *dst = f32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]);
                    }
                    self.commit_multi_frame(true, has_probes);
                }
            }
        }
    }
}

/// Fused single-pass streaming DSP analyzer for WAV PCM data (O(1) memory).
pub fn analyze_wav_stream(
    audio: &AudioInfo,
    spec: WavStreamSpec,
    params: DspParams,
) -> Result<DspReport, AudioGateError> {
    let channels = usize::from(spec.channels);
    let mut probes = Vec::new();
    if spec.total_frames >= 2 {
        if !audio.loops.is_empty() {
            for region in &audio.loops {
                if region.start_sample < spec.total_frames
                    && region.start_sample < region.end_sample
                {
                    let end = region.end_sample.min(spec.total_frames - 1);
                    probes.push(LoopProbe::new(
                        region.start_sample,
                        end,
                        LoopSource::Smpl,
                        channels,
                    ));
                }
            }
        } else if is_loop_filename(&audio.file_path) {
            probes.push(LoopProbe::new(
                0,
                spec.total_frames - 1,
                LoopSource::Filename,
                channels,
            ));
        }
    }

    let mut acc = StreamAccumulator::new(channels, probes, params);

    if spec.data_len > 0 {
        let mut file = File::open(&audio.file_path).map_err(|e| {
            AudioGateError::Load(format!("Failed to open {}: {e}", audio.file_path.display()))
        })?;
        file.seek(SeekFrom::Start(spec.data_offset)).map_err(|e| {
            AudioGateError::Load(format!(
                "Failed seeking WAV data in {}: {e}",
                audio.file_path.display()
            ))
        })?;

        let align = usize::from(spec.block_align);
        let buf_len = (STREAM_BUFFER_TARGET_BYTES / align).max(1) * align;
        let mut buf = vec![0u8; buf_len];
        let mut remaining = spec.data_len;

        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            let aligned_read = (to_read / align) * align;
            file.read_exact(&mut buf[..aligned_read]).map_err(|e| {
                AudioGateError::Load(format!(
                    "Failed reading WAV PCM stream in {}: {e}",
                    audio.file_path.display()
                ))
            })?;
            acc.process_chunk(&buf[..aligned_read], spec.encoding);
            remaining -= aligned_read as u64;
        }
    }

    let mut clip_issues = Vec::new();
    let mut dc_issues = Vec::new();
    let total_frames = acc.frame_idx;

    for (ch_idx, st) in acc.states.iter().enumerate() {
        if st.has_non_finite || st.max_clip_run >= params.clip_consecutive_samples {
            clip_issues.push(ClipIssue {
                channel: ch_idx,
                peak: st.peak,
                consecutive_samples: st.max_clip_run,
                has_non_finite: st.has_non_finite,
            });
        }
        if total_frames > 0 {
            let mean = st.sum / (total_frames as f64);
            if mean.abs() > params.max_dc_offset {
                dc_issues.push(DcOffsetIssue {
                    channel: ch_idx,
                    offset: mean,
                });
            }
        }
    }

    let silence = if total_frames == 0 {
        SilenceMetrics {
            leading_ms: 0.0,
            trailing_ms: 0.0,
            all_silent: false,
        }
    } else if let (Some(first), Some(last)) = (acc.first_active, acc.last_active) {
        let sr = f64::from(spec.sample_rate);
        SilenceMetrics {
            leading_ms: (first as f64 * 1000.0) / sr,
            trailing_ms: ((total_frames - 1 - last) as f64 * 1000.0) / sr,
            all_silent: false,
        }
    } else {
        let total_ms = (total_frames as f64 * 1000.0) / f64::from(spec.sample_rate);
        SilenceMetrics {
            leading_ms: total_ms,
            trailing_ms: 0.0,
            all_silent: true,
        }
    };

    let mut loop_issues = Vec::new();
    for probe in &acc.probes {
        let (ch, delta) = probe.max_discontinuity();
        if delta > params.max_loop_seam_delta {
            loop_issues.push(LoopSeamIssue {
                channel: ch,
                start_sample: probe.start,
                end_sample: probe.end,
                delta,
                source: probe.source,
            });
        }
    }

    Ok(DspReport {
        clip_issues,
        dc_issues,
        silence,
        loop_issues,
    })
}

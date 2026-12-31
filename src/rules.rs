use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::dsp::{analyze_wav_stream, DspParams};
use crate::headers::{load_audio_header, AudioFormat, AudioGateError, AudioInfo};

const STANDARD_SAMPLE_RATES: &[u32] = &[
    8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000,
];
const SKIP_DIRS: &[&str] = &[".git", "target", ".venv", "node_modules", "__pycache__"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info = 0,
    Warning = 1,
    Error = 2,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "error" => Some(Self::Error),
            "warning" => Some(Self::Warning),
            "info" => Some(Self::Info),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RuleMeta {
    pub rule_id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub default_severity: Severity,
    pub description: &'static str,
}

pub const RULE_REGISTRY: &[RuleMeta] = &[
    RuleMeta {
        rule_id: "AG101",
        name: "UnsupportedOrExcessiveSampleRate",
        category: "format",
        default_severity: Severity::Warning,
        description: "Sample rate exceeds budget or is non-standard for game engines.",
    },
    RuleMeta {
        rule_id: "AG102",
        name: "ExcessiveBitDepth",
        category: "format",
        default_severity: Severity::Warning,
        description: "Bit depth exceeds configured limit for SFX or general audio.",
    },
    RuleMeta {
        rule_id: "AG103",
        name: "SpatialSfxChannelViolation",
        category: "format",
        default_severity: Severity::Error,
        description: "Multi-channel audio used on a 3D spatial SFX path or mono-only preset.",
    },
    RuleMeta {
        rule_id: "AG104",
        name: "AssetBudgetExceeded",
        category: "budget",
        default_severity: Severity::Warning,
        description: "File byte size or audio duration exceeds configured limit.",
    },
    RuleMeta {
        rule_id: "AG201",
        name: "DigitalClipping",
        category: "dsp",
        default_severity: Severity::Error,
        description: "PCM waveform contains consecutive full-scale clipped samples.",
    },
    RuleMeta {
        rule_id: "AG202",
        name: "DcOffsetDrift",
        category: "dsp",
        default_severity: Severity::Warning,
        description: "PCM channel mean deviates from zero beyond DC offset limit.",
    },
    RuleMeta {
        rule_id: "AG203",
        name: "ExcessiveSilencePadding",
        category: "dsp",
        default_severity: Severity::Warning,
        description: "Leading or trailing dead silence exceeds configured millisecond budget.",
    },
    RuleMeta {
        rule_id: "AG204",
        name: "LoopSeamDiscontinuity",
        category: "dsp",
        default_severity: Severity::Warning,
        description: "Loop wrap point has an amplitude discontinuity likely to click.",
    },
];

pub fn is_known_rule(rule_id: &str) -> bool {
    RULE_REGISTRY.iter().any(|r| r.rule_id == rule_id)
}

#[derive(Debug, Clone)]
pub enum DetailValue {
    Int(i64),
    Uint(u64),
    Float(f64),
    Bool(bool),
    Str(String),
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub rule_id: &'static str,
    pub severity: Severity,
    pub message: String,
    pub details: BTreeMap<String, DetailValue>,
}

#[derive(Debug, Clone)]
pub struct RuleConfig {
    pub preset: String,
    pub max_sample_rate: u32,
    pub max_bit_depth: u16,
    pub max_sfx_bit_depth: u16,
    pub require_mono: bool,
    pub max_file_bytes: u64,
    pub max_duration_seconds: f64,
    pub clip_threshold: f32,
    pub clip_consecutive_samples: u32,
    pub max_dc_offset: f64,
    pub silence_threshold: f32,
    pub max_leading_silence_ms: f64,
    pub max_trailing_silence_ms: f64,
    pub max_loop_seam_delta: f32,
    pub disabled_rules: BTreeSet<String>,
    pub severity_overrides: BTreeMap<String, Severity>,
}

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            preset: "default".to_string(),
            max_sample_rate: 48_000,
            max_bit_depth: 24,
            max_sfx_bit_depth: 16,
            require_mono: false,
            max_file_bytes: 10 * 1024 * 1024,
            max_duration_seconds: 300.0,
            clip_threshold: 0.999,
            clip_consecutive_samples: 3,
            max_dc_offset: 0.01,
            silence_threshold: 1e-4,
            max_leading_silence_ms: 100.0,
            max_trailing_silence_ms: 250.0,
            max_loop_seam_delta: 0.02,
            disabled_rules: BTreeSet::new(),
            severity_overrides: BTreeMap::new(),
        }
    }
}

impl RuleConfig {
    pub fn is_enabled(&self, rule_id: &str) -> bool {
        !self.disabled_rules.contains(rule_id)
    }

    pub fn severity_for(&self, rule_id: &str, default: Severity) -> Severity {
        self.severity_overrides
            .get(rule_id)
            .copied()
            .unwrap_or(default)
    }

    fn any_dsp_enabled(&self) -> bool {
        self.is_enabled("AG201")
            || self.is_enabled("AG202")
            || self.is_enabled("AG203")
            || self.is_enabled("AG204")
    }
}

#[derive(Debug, Clone)]
pub struct FileResult {
    pub file_path: String,
    pub format: AudioFormat,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: Option<u16>,
    pub file_bytes: u64,
    pub duration_seconds: Option<f64>,
    pub nominal_bitrate: Option<i32>,
    pub findings: Vec<Finding>,
}

impl FileResult {
    pub fn count_severity(&self, sev: Severity) -> usize {
        self.findings.iter().filter(|f| f.severity == sev).count()
    }
}

#[derive(Debug, Clone)]
pub struct ValidationReport {
    pub preset: String,
    pub results: Vec<FileResult>,
}

impl ValidationReport {
    pub fn files_with_findings(&self) -> usize {
        self.results
            .iter()
            .filter(|r| !r.findings.is_empty())
            .count()
    }

    pub fn count_severity(&self, sev: Severity) -> usize {
        self.results.iter().map(|r| r.count_severity(sev)).sum()
    }

    pub fn exceeds_threshold(&self, fail_on: Severity) -> bool {
        self.results
            .iter()
            .flat_map(|r| &r.findings)
            .any(|f| f.severity >= fail_on)
    }
}

/// Token-boundary matcher for 3D spatial SFX path conventions (`sfx`, `3d`, `spatial`, `foley`).
pub fn is_spatial_sfx_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    for token in lower.split(['/', '\\', '_', '-', ' ', '.']) {
        if matches!(token, "sfx" | "3d" | "spatial" | "foley") {
            return true;
        }
    }
    false
}

pub fn evaluate_audio(
    audio: &AudioInfo,
    config: &RuleConfig,
    match_path: &str,
) -> Result<Vec<Finding>, AudioGateError> {
    let mut findings = Vec::new();
    let spatial_sfx = is_spatial_sfx_path(match_path);

    // AG101: unsupported or excessive sample rate.
    if config.is_enabled("AG101") {
        if audio.sample_rate > config.max_sample_rate {
            let mut details = BTreeMap::new();
            details.insert(
                "sample_rate".into(),
                DetailValue::Uint(u64::from(audio.sample_rate)),
            );
            details.insert(
                "limit".into(),
                DetailValue::Uint(u64::from(config.max_sample_rate)),
            );
            findings.push(Finding {
                rule_id: "AG101",
                severity: config.severity_for("AG101", Severity::Warning),
                message: format!(
                    "Sample rate {} Hz exceeds limit ({} Hz)",
                    audio.sample_rate, config.max_sample_rate
                ),
                details,
            });
        } else if !STANDARD_SAMPLE_RATES.contains(&audio.sample_rate) {
            let mut details = BTreeMap::new();
            details.insert(
                "sample_rate".into(),
                DetailValue::Uint(u64::from(audio.sample_rate)),
            );
            findings.push(Finding {
                rule_id: "AG101",
                severity: config.severity_for("AG101", Severity::Warning),
                message: format!("Non-standard sample rate {} Hz", audio.sample_rate),
                details,
            });
        }
    }

    // AG102: excessive bit depth (WAV / FLAC).
    if config.is_enabled("AG102") {
        if let Some(bits) = audio.bit_depth {
            let limit = if spatial_sfx {
                config.max_sfx_bit_depth
            } else {
                config.max_bit_depth
            };
            if bits > limit {
                let kind = if spatial_sfx { "SFX" } else { "audio" };
                let mut details = BTreeMap::new();
                details.insert("bit_depth".into(), DetailValue::Uint(u64::from(bits)));
                details.insert("limit".into(), DetailValue::Uint(u64::from(limit)));
                findings.push(Finding {
                    rule_id: "AG102",
                    severity: config.severity_for("AG102", Severity::Warning),
                    message: format!("Bit depth {bits}-bit exceeds {kind} limit ({limit}-bit)"),
                    details,
                });
            }
        }
    }

    // AG103: stereo/multichannel violation on 3D spatial SFX or mono-only preset.
    if config.is_enabled("AG103") && audio.channels > 1 && (config.require_mono || spatial_sfx) {
        let reason = if config.require_mono {
            "mono-only preset"
        } else {
            "3D spatial SFX path"
        };
        let mut details = BTreeMap::new();
        details.insert(
            "channels".into(),
            DetailValue::Uint(u64::from(audio.channels)),
        );
        findings.push(Finding {
            rule_id: "AG103",
            severity: config.severity_for("AG103", Severity::Error),
            message: format!(
                "Expected mono (1 ch) for {reason}, found {} channels",
                audio.channels
            ),
            details,
        });
    }

    // AG104: file size and duration budgets.
    if config.is_enabled("AG104") {
        if audio.file_size > config.max_file_bytes {
            let mut details = BTreeMap::new();
            details.insert("file_bytes".into(), DetailValue::Uint(audio.file_size));
            details.insert("limit".into(), DetailValue::Uint(config.max_file_bytes));
            findings.push(Finding {
                rule_id: "AG104",
                severity: config.severity_for("AG104", Severity::Warning),
                message: format!(
                    "File size {} bytes exceeds limit ({} bytes)",
                    audio.file_size, config.max_file_bytes
                ),
                details,
            });
        }
        if let Some(dur) = audio.duration_seconds {
            if dur > config.max_duration_seconds {
                let mut details = BTreeMap::new();
                details.insert("duration_seconds".into(), DetailValue::Float(round4(dur)));
                details.insert(
                    "limit".into(),
                    DetailValue::Float(config.max_duration_seconds),
                );
                findings.push(Finding {
                    rule_id: "AG104",
                    severity: config.severity_for("AG104", Severity::Warning),
                    message: format!(
                        "Duration {dur:.2}s exceeds limit ({:.2}s)",
                        config.max_duration_seconds
                    ),
                    details,
                });
            }
        }
    }

    // Fused single-pass streaming DSP checks (AG201-AG204) for WAV files.
    if let Some(spec) = audio.wav_spec {
        if config.any_dsp_enabled() {
            let dsp = analyze_wav_stream(
                audio,
                spec,
                DspParams {
                    clip_threshold: config.clip_threshold,
                    clip_consecutive_samples: config.clip_consecutive_samples,
                    max_dc_offset: config.max_dc_offset,
                    silence_threshold: config.silence_threshold,
                    max_loop_seam_delta: config.max_loop_seam_delta,
                },
            )?;

            if config.is_enabled("AG201") {
                for clip in dsp.clip_issues {
                    let msg = if clip.has_non_finite {
                        format!("Channel {} contains non-finite float samples", clip.channel)
                    } else {
                        format!(
                            "Digital clipping on channel {}: {} consecutive full-scale samples (peak={:.4})",
                            clip.channel, clip.consecutive_samples, clip.peak
                        )
                    };
                    let mut details = BTreeMap::new();
                    details.insert("channel".into(), DetailValue::Uint(clip.channel as u64));
                    details.insert(
                        "consecutive_samples".into(),
                        DetailValue::Uint(u64::from(clip.consecutive_samples)),
                    );
                    if clip.peak.is_finite() {
                        details.insert(
                            "peak".into(),
                            DetailValue::Float(round6(f64::from(clip.peak))),
                        );
                    }
                    findings.push(Finding {
                        rule_id: "AG201",
                        severity: config.severity_for("AG201", Severity::Error),
                        message: msg,
                        details,
                    });
                }
            }

            if config.is_enabled("AG202") {
                for dc in dsp.dc_issues {
                    let mut details = BTreeMap::new();
                    details.insert("channel".into(), DetailValue::Uint(dc.channel as u64));
                    details.insert("dc_offset".into(), DetailValue::Float(round6(dc.offset)));
                    findings.push(Finding {
                        rule_id: "AG202",
                        severity: config.severity_for("AG202", Severity::Warning),
                        message: format!(
                            "DC offset drift on channel {}: {:+.5} (limit: +/-{:.4})",
                            dc.channel, dc.offset, config.max_dc_offset
                        ),
                        details,
                    });
                }
            }

            if config.is_enabled("AG203") {
                let s = dsp.silence;
                if s.all_silent {
                    if s.leading_ms > config.max_leading_silence_ms {
                        let mut details = BTreeMap::new();
                        details.insert("all_silent".into(), DetailValue::Bool(true));
                        details.insert(
                            "duration_ms".into(),
                            DetailValue::Float(round2(s.leading_ms)),
                        );
                        findings.push(Finding {
                            rule_id: "AG203",
                            severity: config.severity_for("AG203", Severity::Warning),
                            message: format!(
                                "Entire audio file is silent ({:.1} ms)",
                                s.leading_ms
                            ),
                            details,
                        });
                    }
                } else {
                    if s.leading_ms > config.max_leading_silence_ms {
                        let mut details = BTreeMap::new();
                        details.insert("edge".into(), DetailValue::Str("leading".into()));
                        details.insert(
                            "silence_ms".into(),
                            DetailValue::Float(round2(s.leading_ms)),
                        );
                        details.insert(
                            "limit_ms".into(),
                            DetailValue::Float(config.max_leading_silence_ms),
                        );
                        findings.push(Finding {
                            rule_id: "AG203",
                            severity: config.severity_for("AG203", Severity::Warning),
                            message: format!(
                                "Leading silence {:.1} ms exceeds limit ({:.1} ms)",
                                s.leading_ms, config.max_leading_silence_ms
                            ),
                            details,
                        });
                    }
                    if s.trailing_ms > config.max_trailing_silence_ms {
                        let mut details = BTreeMap::new();
                        details.insert("edge".into(), DetailValue::Str("trailing".into()));
                        details.insert(
                            "silence_ms".into(),
                            DetailValue::Float(round2(s.trailing_ms)),
                        );
                        details.insert(
                            "limit_ms".into(),
                            DetailValue::Float(config.max_trailing_silence_ms),
                        );
                        findings.push(Finding {
                            rule_id: "AG203",
                            severity: config.severity_for("AG203", Severity::Warning),
                            message: format!(
                                "Trailing silence {:.1} ms exceeds limit ({:.1} ms)",
                                s.trailing_ms, config.max_trailing_silence_ms
                            ),
                            details,
                        });
                    }
                }
            }

            if config.is_enabled("AG204") {
                for seam in dsp.loop_issues {
                    let delta_str = if seam.delta.is_finite() {
                        format!("{:.4}", seam.delta)
                    } else {
                        "inf".to_string()
                    };
                    let mut details = BTreeMap::new();
                    details.insert("channel".into(), DetailValue::Uint(seam.channel as u64));
                    details.insert("start_sample".into(), DetailValue::Uint(seam.start_sample));
                    details.insert("end_sample".into(), DetailValue::Uint(seam.end_sample));
                    details.insert(
                        "source".into(),
                        DetailValue::Str(seam.source.as_str().into()),
                    );
                    if seam.delta.is_finite() {
                        details.insert(
                            "delta".into(),
                            DetailValue::Float(round6(f64::from(seam.delta))),
                        );
                    }
                    findings.push(Finding {
                        rule_id: "AG204",
                        severity: config.severity_for("AG204", Severity::Warning),
                        message: format!(
                            "Loop seam discontinuity on channel {} [{}..{}] ({}): delta={} (limit: {:.4})",
                            seam.channel,
                            seam.start_sample,
                            seam.end_sample,
                            seam.source.as_str(),
                            delta_str,
                            config.max_loop_seam_delta
                        ),
                        details,
                    });
                }
            }
        }
    }

    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.rule_id.cmp(b.rule_id))
            .then_with(|| a.message.cmp(&b.message))
    });
    Ok(findings)
}

pub fn discover_audio_files(targets: &[PathBuf]) -> Result<Vec<PathBuf>, AudioGateError> {
    let mut discovered = Vec::new();
    let mut seen = HashSet::new();

    for target in targets {
        if !target.exists() {
            return Err(AudioGateError::Load(format!(
                "Path not found: {}",
                target.display()
            )));
        }
        if target.is_file() {
            let key = std::fs::canonicalize(target).unwrap_or_else(|_| target.clone());
            if seen.insert(key) {
                discovered.push(target.clone());
            }
            continue;
        }
        if target.is_dir() {
            let mut found = Vec::new();
            walk_dir_recursive(target, &mut found)?;
            found.sort_by_key(|a| to_posix(a));
            for file in found {
                let key = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                if seen.insert(key) {
                    discovered.push(file);
                }
            }
            continue;
        }
        return Err(AudioGateError::Load(format!(
            "Unsupported path type: {}",
            target.display()
        )));
    }
    Ok(discovered)
}

fn walk_dir_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), AudioGateError> {
    let entries = std::fs::read_dir(dir).map_err(|e| {
        AudioGateError::Load(format!("Failed reading directory {}: {e}", dir.display()))
    })?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            AudioGateError::Load(format!("Failed iterating directory {}: {e}", dir.display()))
        })?;
        children.push(entry.path());
    }
    children.sort();

    for path in children {
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !SKIP_DIRS.contains(&name) {
                walk_dir_recursive(&path, out)?;
            }
        } else if path.is_file() {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("wav" | "flac" | "ogg")) {
                out.push(path);
            }
        }
    }
    Ok(())
}

pub fn validate_file(
    path: &Path,
    config: &RuleConfig,
    display_path: Option<&str>,
) -> Result<FileResult, AudioGateError> {
    let audio = load_audio_header(path)?;
    let shown = match display_path {
        Some(s) => s.to_string(),
        None => to_posix(path),
    };
    let findings = evaluate_audio(&audio, config, &shown)?;
    Ok(FileResult {
        file_path: shown,
        format: audio.format,
        sample_rate: audio.sample_rate,
        channels: audio.channels,
        bit_depth: audio.bit_depth,
        file_bytes: audio.file_size,
        duration_seconds: audio.duration_seconds.map(round4),
        nominal_bitrate: audio.nominal_bitrate,
        findings,
    })
}

/// Validate all discovered files across targets in parallel while preserving deterministic order.
pub fn validate_paths(
    targets: &[PathBuf],
    config: &RuleConfig,
    cwd: &Path,
    jobs: Option<usize>,
) -> Result<ValidationReport, AudioGateError> {
    let files = discover_audio_files(targets)?;
    if files.is_empty() {
        return Ok(ValidationReport {
            preset: config.preset.clone(),
            results: Vec::new(),
        });
    }

    let base_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let display_paths: Vec<String> = files
        .iter()
        .map(|p| display_relative(p, &base_canon))
        .collect();

    let worker_count = jobs
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
        })
        .max(1)
        .min(files.len());

    if worker_count == 1 {
        let mut results = Vec::with_capacity(files.len());
        for (path, shown) in files.iter().zip(&display_paths) {
            results.push(validate_file(path, config, Some(shown))?);
        }
        return Ok(ValidationReport {
            preset: config.preset.clone(),
            results,
        });
    }

    // Lock-free work-index dispatch across scoped OS threads (zero external runtime crates).
    let next_idx = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<Result<FileResult, AudioGateError>>>> =
        (0..files.len()).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let next_ref = &next_idx;
            let slots_ref = &slots;
            let files_ref = &files;
            let shown_ref = &display_paths;
            scope.spawn(move || loop {
                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                if idx >= files_ref.len() {
                    break;
                }
                let res = validate_file(&files_ref[idx], config, Some(&shown_ref[idx]));
                if let Ok(mut guard) = slots_ref[idx].lock() {
                    *guard = Some(res);
                }
            });
        }
    });

    let mut results = Vec::with_capacity(files.len());
    for slot in slots {
        let item = slot
            .into_inner()
            .ok()
            .and_then(|opt| opt)
            .ok_or_else(|| AudioGateError::Load("Worker failed to produce result".into()))??;
        results.push(item);
    }

    Ok(ValidationReport {
        preset: config.preset.clone(),
        results,
    })
}

fn display_relative(path: &Path, base_canon: &Path) -> String {
    if let Ok(canon) = std::fs::canonicalize(path) {
        if let Ok(rel) = canon.strip_prefix(base_canon) {
            return to_posix(rel);
        }
    }
    to_posix(path)
}

fn to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

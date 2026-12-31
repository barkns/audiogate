use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use audiogate::headers::{load_audio_header, AudioFormat, LoopRegion};
use audiogate::presets::{get_preset, load_config, parse_toml, TomlValue};
use audiogate::reporters::{format_json, format_sarif, format_text, SARIF_SCHEMA, SARIF_VERSION};
use audiogate::rules::{evaluate_audio, validate_paths, RuleConfig, Severity, RULE_REGISTRY};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "audiogate_test_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_sine(
    frames: usize,
    sample_rate: u32,
    freq: f64,
    amp: f32,
    dc_offset: f32,
    channels: usize,
) -> Vec<Vec<f32>> {
    let mono: Vec<f32> = (0..frames)
        .map(|i| {
            dc_offset + amp * (2.0 * PI * freq * (i as f64) / f64::from(sample_rate)).sin() as f32
        })
        .collect();
    (0..channels).map(|_| mono.clone()).collect()
}

fn pack_wav(
    samples: &[Vec<f32>],
    sample_rate: u32,
    bit_depth: u16,
    ieee_float: bool,
    loops: &[(u32, u32)],
    extensible: bool,
    extra_odd_chunk: bool,
) -> Vec<u8> {
    let channels = samples.len() as u16;
    let num_frames = samples.first().map_or(0, Vec::len);
    let bytes_per_sample = bit_depth / 8;
    let block_align = channels * bytes_per_sample;
    let byte_rate = sample_rate * u32::from(block_align);

    let mut pcm = Vec::with_capacity(num_frames * usize::from(block_align));
    for frame in 0..num_frames {
        for ch in samples {
            let val = ch[frame];
            if ieee_float && bit_depth == 32 {
                pcm.extend_from_slice(&val.to_le_bytes());
            } else if bit_depth == 8 {
                let clamped = val.clamp(-1.0, 127.0 / 128.0);
                pcm.push(((clamped * 128.0).round() as i32 + 128) as u8);
            } else if bit_depth == 16 {
                let clamped = val.clamp(-1.0, 1.0);
                let s = (clamped * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                pcm.extend_from_slice(&s.to_le_bytes());
            } else if bit_depth == 24 {
                let clamped = val.clamp(-1.0, 1.0);
                let s = (clamped * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                let le = s.to_le_bytes();
                pcm.extend_from_slice(&le[0..3]);
            } else {
                panic!("unsupported fixture bit depth {bit_depth}");
            }
        }
    }

    let mut fmt_body = Vec::new();
    let base_tag: u16 = if ieee_float { 3 } else { 1 };
    let fmt_tag: u16 = if extensible { 0xFFFE } else { base_tag };
    fmt_body.extend_from_slice(&fmt_tag.to_le_bytes());
    fmt_body.extend_from_slice(&channels.to_le_bytes());
    fmt_body.extend_from_slice(&sample_rate.to_le_bytes());
    fmt_body.extend_from_slice(&byte_rate.to_le_bytes());
    fmt_body.extend_from_slice(&block_align.to_le_bytes());
    fmt_body.extend_from_slice(&bit_depth.to_le_bytes());
    if extensible {
        fmt_body.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        fmt_body.extend_from_slice(&bit_depth.to_le_bytes()); // wValidBitsPerSample
        fmt_body.extend_from_slice(&0u32.to_le_bytes()); // dwChannelMask
        fmt_body.extend_from_slice(&base_tag.to_le_bytes()); // SubFormat GUID prefix
        fmt_body.extend_from_slice(&[0u8; 14]);
    }

    let mut chunks = Vec::new();
    chunks.extend_from_slice(b"fmt ");
    chunks.extend_from_slice(&(fmt_body.len() as u32).to_le_bytes());
    chunks.extend_from_slice(&fmt_body);

    if extra_odd_chunk {
        chunks.extend_from_slice(b"JUNK");
        chunks.extend_from_slice(&3u32.to_le_bytes());
        chunks.extend_from_slice(b"abc\0");
    }

    if !loops.is_empty() {
        let mut smpl = Vec::new();
        for v in [0u32, 0, 0, 60, 0, 0, 0, loops.len() as u32, 0] {
            smpl.extend_from_slice(&v.to_le_bytes());
        }
        for (i, &(start, end)) in loops.iter().enumerate() {
            for v in [i as u32, 0, start, end, 0, 0] {
                smpl.extend_from_slice(&v.to_le_bytes());
            }
        }
        chunks.extend_from_slice(b"smpl");
        chunks.extend_from_slice(&(smpl.len() as u32).to_le_bytes());
        chunks.extend_from_slice(&smpl);
    }

    chunks.extend_from_slice(b"data");
    chunks.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    chunks.extend_from_slice(&pcm);
    if pcm.len() & 1 == 1 {
        chunks.push(0);
    }

    let mut out = Vec::with_capacity(12 + chunks.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&chunks);
    out
}

fn write_bytes(path: &Path, data: &[u8]) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, data).expect("write fixture");
    path.to_path_buf()
}

fn pack_flac(sample_rate: u32, channels: u16, bit_depth: u16, total_samples: u64) -> Vec<u8> {
    let packed: u64 = ((u64::from(sample_rate) & 0xF_FFFF) << 44)
        | ((u64::from(channels - 1) & 0x07) << 41)
        | ((u64::from(bit_depth - 1) & 0x1F) << 36)
        | (total_samples & 0xF_FFFF_FFFF);

    let mut out = Vec::with_capacity(42);
    out.extend_from_slice(b"fLaC");
    out.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
    out.extend_from_slice(&4096u16.to_be_bytes());
    out.extend_from_slice(&4096u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]);
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&[0u8; 16]);
    out
}

fn pack_ogg_vorbis(
    sample_rate: u32,
    channels: u8,
    nominal_bitrate: i32,
    total_samples: i64,
    padding_pages: usize,
) -> Vec<u8> {
    let mut id_pkt = Vec::with_capacity(30);
    id_pkt.extend_from_slice(b"\x01vorbis");
    id_pkt.extend_from_slice(&0u32.to_le_bytes());
    id_pkt.push(channels);
    id_pkt.extend_from_slice(&sample_rate.to_le_bytes());
    id_pkt.extend_from_slice(&0i32.to_le_bytes());
    id_pkt.extend_from_slice(&nominal_bitrate.to_le_bytes());
    id_pkt.extend_from_slice(&0i32.to_le_bytes());
    id_pkt.push(0xB8);
    id_pkt.push(1); // framing flag

    let mut out = Vec::new();
    let push_page = |dst: &mut Vec<u8>, header_type: u8, granule: i64, seq: u32, body: &[u8]| {
        dst.extend_from_slice(b"OggS");
        dst.push(0);
        dst.push(header_type);
        dst.extend_from_slice(&granule.to_le_bytes());
        dst.extend_from_slice(&1u32.to_le_bytes());
        dst.extend_from_slice(&seq.to_le_bytes());
        dst.extend_from_slice(&0u32.to_le_bytes());
        let mut segs = Vec::new();
        let mut rem = body.len();
        while rem >= 255 {
            segs.push(255u8);
            rem -= 255;
        }
        segs.push(rem as u8);
        dst.push(segs.len() as u8);
        dst.extend_from_slice(&segs);
        dst.extend_from_slice(body);
    };

    push_page(&mut out, 0x02, 0, 0, &id_pkt);
    let mid_payload = vec![0xAAu8; 4096];
    for i in 0..padding_pages {
        push_page(
            &mut out,
            0x00,
            (i as i64 + 1) * 1024,
            (i + 1) as u32,
            &mid_payload,
        );
    }
    push_page(
        &mut out,
        0x04,
        total_samples,
        (padding_pages + 1) as u32,
        &[0, 0, 0, 0],
    );
    out
}

#[test]
fn parse_wav_flac_ogg_headers_and_errors() {
    let dir = TempDir::new("headers");

    // 16-bit stereo WAV with odd JUNK padding and smpl loop chunk.
    let s16 = make_sine(441, 44_100, 100.0, 0.5, 0.0, 2);
    let p16 = write_bytes(
        &dir.path().join("stereo16.wav"),
        &pack_wav(&s16, 44_100, 16, false, &[(10, 400)], false, true),
    );
    let info16 = load_audio_header(&p16).expect("parse 16-bit wav");
    assert_eq!(info16.format, AudioFormat::Wav);
    assert_eq!(info16.sample_rate, 44_100);
    assert_eq!(info16.channels, 2);
    assert_eq!(info16.bit_depth, Some(16));
    assert_eq!(
        info16.loops,
        vec![LoopRegion {
            start_sample: 10,
            end_sample: 400
        }]
    );

    // 24-bit WAVE_FORMAT_EXTENSIBLE WAV.
    let s24 = vec![vec![-0.75, -0.25, 0.0, 0.25, 0.75]];
    let p24 = write_bytes(
        &dir.path().join("mono24_ext.wav"),
        &pack_wav(&s24, 48_000, 24, false, &[], true, false),
    );
    let info24 = load_audio_header(&p24).expect("parse 24-bit extensible wav");
    assert_eq!(info24.bit_depth, Some(24));
    assert_eq!(info24.sample_rate, 48_000);

    // 8-bit PCM & 32-bit IEEE float.
    let p8 = write_bytes(
        &dir.path().join("mono8.wav"),
        &pack_wav(&[vec![0.0, 0.5, -0.5]], 22_050, 8, false, &[], false, false),
    );
    assert_eq!(
        load_audio_header(&p8).expect("parse 8-bit").bit_depth,
        Some(8)
    );

    let p32 = write_bytes(
        &dir.path().join("float32.wav"),
        &pack_wav(&[vec![0.0, 0.5, -0.5]], 48_000, 32, true, &[], false, false),
    );
    assert_eq!(
        load_audio_header(&p32).expect("parse float32").bit_depth,
        Some(32)
    );

    // FLAC header (with trailing payload bytes ignored by O(1) reader).
    let mut flac_bytes = pack_flac(48_000, 2, 24, 96_000);
    flac_bytes.extend_from_slice(&vec![0u8; 8192]);
    let flac_path = write_bytes(&dir.path().join("theme.flac"), &flac_bytes);
    let flac = load_audio_header(&flac_path).expect("parse flac");
    assert_eq!(flac.format, AudioFormat::Flac);
    assert_eq!(flac.sample_rate, 48_000);
    assert_eq!(flac.channels, 2);
    assert_eq!(flac.bit_depth, Some(24));
    assert!((flac.duration_seconds.unwrap() - 2.0).abs() < 1e-6);

    // OGG Vorbis > 80 KiB exercises RFC 3533 trailing reverse-seek window.
    let ogg_path = write_bytes(
        &dir.path().join("ambience.ogg"),
        &pack_ogg_vorbis(44_100, 1, 128_000, 88_200, 24),
    );
    let ogg = load_audio_header(&ogg_path).expect("parse ogg");
    assert_eq!(ogg.format, AudioFormat::Ogg);
    assert_eq!(ogg.sample_rate, 44_100);
    assert_eq!(ogg.channels, 1);
    assert_eq!(ogg.nominal_bitrate, Some(128_000));
    assert!((ogg.duration_seconds.unwrap() - 2.0).abs() < 1e-6);

    // Error cases.
    let bad_wav = write_bytes(&dir.path().join("bad.wav"), b"NOT_RIFF_AT_ALL!!");
    assert!(load_audio_header(&bad_wav).is_err());

    let bad_flac = write_bytes(&dir.path().join("bad.flac"), &[0u8; 48]);
    assert!(load_audio_header(&bad_flac).is_err());

    let bad_ogg = write_bytes(&dir.path().join("bad.ogg"), &[0u8; 64]);
    assert!(load_audio_header(&bad_ogg).is_err());

    let unsupported = write_bytes(&dir.path().join("clip.mp3"), b"ID3");
    assert!(load_audio_header(&unsupported).is_err());
}

#[test]
fn dsp_rules_ag201_to_ag204_streaming_accuracy() {
    let dir = TempDir::new("dsp");

    // Continuous periodic loop crossing the 64 KiB streaming chunk boundary (50,000 frames = 100 KB).
    let periodic = make_sine(50_000, 44_100, 441.0, 0.5, 0.0, 1);
    let clean_loop = write_bytes(
        &dir.path().join("ambience_loop.wav"),
        &pack_wav(&periodic, 44_100, 16, false, &[], false, false),
    );
    let clean_findings = evaluate_audio(
        &load_audio_header(&clean_loop).unwrap(),
        &RuleConfig::default(),
        "ambience_loop.wav",
    )
    .unwrap();
    assert!(
        clean_findings.is_empty(),
        "unexpected findings: {clean_findings:?}"
    );

    // AG201: sustained clipping in 16-bit PCM and NaN in 32-bit float.
    let clipped = make_sine(2000, 44_100, 100.0, 1.5, 0.0, 1);
    let clip_path = write_bytes(
        &dir.path().join("clipped.wav"),
        &pack_wav(&clipped, 44_100, 16, false, &[], false, false),
    );
    let clip_res = evaluate_audio(
        &load_audio_header(&clip_path).unwrap(),
        &RuleConfig::default(),
        "clipped.wav",
    )
    .unwrap();
    assert!(clip_res.iter().any(|f| f.rule_id == "AG201"));

    let nan_path = write_bytes(
        &dir.path().join("nan32.wav"),
        &pack_wav(
            &[vec![0.0, 0.2, f32::NAN, 0.1]],
            44_100,
            32,
            true,
            &[],
            false,
            false,
        ),
    );
    let nan_res = evaluate_audio(
        &load_audio_header(&nan_path).unwrap(),
        &RuleConfig {
            max_bit_depth: 32,
            ..RuleConfig::default()
        },
        "nan32.wav",
    )
    .unwrap();
    assert!(nan_res
        .iter()
        .any(|f| f.rule_id == "AG201" && f.message.contains("non-finite")));

    // AG202: DC offset drift on 24-bit stereo WAV.
    let biased = make_sine(4410, 44_100, 220.0, 0.4, 0.08, 2);
    let dc_path = write_bytes(
        &dir.path().join("biased24.wav"),
        &pack_wav(&biased, 44_100, 24, false, &[], false, false),
    );
    let dc_res = evaluate_audio(
        &load_audio_header(&dc_path).unwrap(),
        &RuleConfig::default(),
        "biased24.wav",
    )
    .unwrap();
    assert_eq!(dc_res.iter().filter(|f| f.rule_id == "AG202").count(), 2);

    // AG203: leading + trailing dead silence, plus all-silent file.
    let sr = 10_000;
    let tone = make_sine(1000, sr, 200.0, 0.4, 0.0, 1).pop().unwrap();
    let mut padded = vec![0.0f32; 1500];
    padded.extend_from_slice(&tone);
    padded.resize(padded.len() + 3000, 0.0);
    let pad_path = write_bytes(
        &dir.path().join("padded.wav"),
        &pack_wav(&[padded], sr, 16, false, &[], false, false),
    );
    let pad_res = evaluate_audio(
        &load_audio_header(&pad_path).unwrap(),
        &RuleConfig::default(),
        "padded.wav",
    )
    .unwrap();
    assert_eq!(pad_res.iter().filter(|f| f.rule_id == "AG203").count(), 2);

    let dead_path = write_bytes(
        &dir.path().join("dead.wav"),
        &pack_wav(&[vec![0.0f32; 2000]], sr, 16, false, &[], false, false),
    );
    let dead_res = evaluate_audio(
        &load_audio_header(&dead_path).unwrap(),
        &RuleConfig::default(),
        "dead.wav",
    )
    .unwrap();
    assert_eq!(dead_res.iter().filter(|f| f.rule_id == "AG203").count(), 1);

    // AG204: hard-cut quarter-cycle sine triggers on filename loop and smpl chunk, not oneshot.
    let hard_cut = make_sine(25, 44_100, 441.0, 0.6, 0.0, 1);
    let loop_path = write_bytes(
        &dir.path().join("engine_loop.wav"),
        &pack_wav(&hard_cut, 44_100, 16, false, &[], false, false),
    );
    let loop_res = evaluate_audio(
        &load_audio_header(&loop_path).unwrap(),
        &RuleConfig::default(),
        "engine_loop.wav",
    )
    .unwrap();
    assert!(loop_res
        .iter()
        .any(|f| f.rule_id == "AG204" && f.message.contains("filename")));

    let oneshot_path = write_bytes(
        &dir.path().join("bloop.wav"),
        &pack_wav(&hard_cut, 44_100, 16, false, &[], false, false),
    );
    let oneshot_res = evaluate_audio(
        &load_audio_header(&oneshot_path).unwrap(),
        &RuleConfig::default(),
        "bloop.wav",
    )
    .unwrap();
    assert!(!oneshot_res.iter().any(|f| f.rule_id == "AG204"));

    let smpl_path = write_bytes(
        &dir.path().join("pad_note.wav"),
        &pack_wav(&hard_cut, 44_100, 16, false, &[(0, 24)], false, false),
    );
    let smpl_res = evaluate_audio(
        &load_audio_header(&smpl_path).unwrap(),
        &RuleConfig::default(),
        "pad_note.wav",
    )
    .unwrap();
    assert!(smpl_res
        .iter()
        .any(|f| f.rule_id == "AG204" && f.message.contains("smpl")));
}

#[test]
fn format_rules_presets_toml_and_parallel_determinism() {
    let dir = TempDir::new("rules");

    // AG101 + AG102 + AG103 + AG104 on stereo 96 kHz 24-bit 20s SFX FLAC.
    let bad_sfx = write_bytes(
        &dir.path().join("sfx").join("footstep_3d.flac"),
        &pack_flac(96_000, 2, 24, 96_000 * 20),
    );
    let cfg = RuleConfig {
        max_duration_seconds: 10.0,
        ..RuleConfig::default()
    };
    let findings = evaluate_audio(
        &load_audio_header(&bad_sfx).unwrap(),
        &cfg,
        "sfx/footstep_3d.flac",
    )
    .unwrap();
    let ids: Vec<&str> = findings.iter().map(|f| f.rule_id).collect();
    assert!(ids.contains(&"AG101"));
    assert!(ids.contains(&"AG102"));
    assert!(ids.contains(&"AG103"));
    assert!(ids.contains(&"AG104"));

    // Non-standard rate OGG passes AG103 under default, fails AG103 under spatial-sfx.
    let odd_ogg = write_bytes(
        &dir.path().join("music").join("boss.ogg"),
        &pack_ogg_vorbis(37_000, 2, 160_000, 37_000, 0),
    );
    let def_res = evaluate_audio(
        &load_audio_header(&odd_ogg).unwrap(),
        &RuleConfig::default(),
        "music/boss.ogg",
    )
    .unwrap();
    assert_eq!(def_res.len(), 1);
    assert_eq!(def_res[0].rule_id, "AG101");

    let spatial_res = evaluate_audio(
        &load_audio_header(&odd_ogg).unwrap(),
        &get_preset("spatial-sfx").unwrap(),
        "music/boss.ogg",
    )
    .unwrap();
    assert!(spatial_res.iter().any(|f| f.rule_id == "AG103"));

    // TOML parser & config override precedence.
    let toml_text = r#"
# Audio CI overrides
preset = "mobile"

[thresholds]
max_sample_rate = 48_000
max_leading_silence_ms = 75.5
require_mono = true

[rules]
disabled = [
    "AG203", # ignore silence on ambient stems
]

[rules.severity]
AG102 = "error"
"#;
    let parsed = parse_toml(toml_text).expect("parse valid toml");
    assert_eq!(parsed.get("preset"), Some(&TomlValue::Str("mobile".into())));

    let cfg_file = write_bytes(&dir.path().join("audiogate.toml"), toml_text.as_bytes());
    let loaded = load_config(None, Some(&cfg_file), dir.path()).expect("load toml config");
    assert_eq!(loaded.preset, "mobile");
    assert_eq!(loaded.max_sample_rate, 48_000);
    assert!((loaded.max_leading_silence_ms - 75.5).abs() < 1e-6);
    assert!(loaded.require_mono);
    assert!(!loaded.is_enabled("AG203"));
    assert_eq!(
        loaded.severity_for("AG102", Severity::Warning),
        Severity::Error
    );

    // Parallel jobs=4 produces byte-identical output to jobs=1.
    for i in 0..8 {
        let s = make_sine(2205, 44_100, 220.0 + (i as f64) * 10.0, 0.4, 0.0, 1);
        write_bytes(
            &dir.path().join("batch").join(format!("clip_{i:02}.wav")),
            &pack_wav(&s, 44_100, 16, false, &[], false, false),
        );
    }
    let r1 = validate_paths(
        &[dir.path().to_path_buf()],
        &RuleConfig::default(),
        dir.path(),
        Some(1),
    )
    .unwrap();
    let r4 = validate_paths(
        &[dir.path().to_path_buf()],
        &RuleConfig::default(),
        dir.path(),
        Some(4),
    )
    .unwrap();
    assert_eq!(format_json(&r1), format_json(&r4));
    assert_eq!(format_text(&r1, false), format_text(&r4, false));

    let sarif = format_sarif(&r1);
    assert!(sarif.contains(SARIF_SCHEMA));
    assert!(sarif.contains(SARIF_VERSION));
    assert_eq!(RULE_REGISTRY.len(), 8);
}

#[test]
fn cli_binary_exit_codes_and_output_formats() {
    let bin = env!("CARGO_BIN_EXE_audiogate");
    let dir = TempDir::new("cli");

    let clean = write_bytes(
        &dir.path().join("music").join("clean.wav"),
        &pack_wav(
            &make_sine(4410, 44_100, 220.0, 0.5, 0.0, 2),
            44_100,
            16,
            false,
            &[],
            false,
            false,
        ),
    );
    let out_clean = Command::new(bin)
        .arg(&clean)
        .output()
        .expect("run audiogate");
    assert_eq!(out_clean.status.code(), Some(0));
    let stdout_clean = String::from_utf8_lossy(&out_clean.stdout);
    assert!(stdout_clean.contains("Checked 1 file: 0 errors, 0 warnings, 0 info"));

    // Warning-only file (48 kHz under mobile 44.1 kHz): exit 0 on error, exit 1 on warning.
    let warn_file = write_bytes(
        &dir.path().join("music").join("hi_sr.wav"),
        &pack_wav(
            &make_sine(4800, 48_000, 200.0, 0.5, 0.0, 1),
            48_000,
            16,
            false,
            &[],
            false,
            false,
        ),
    );
    let out_w0 = Command::new(bin)
        .args(["--preset", "mobile", "--fail-on", "error"])
        .arg(&warn_file)
        .output()
        .unwrap();
    assert_eq!(out_w0.status.code(), Some(0));

    let out_w1 = Command::new(bin)
        .args(["--preset", "mobile", "--fail-on", "warning"])
        .arg(&warn_file)
        .output()
        .unwrap();
    assert_eq!(out_w1.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out_w1.stdout).contains("AG101"));

    // Error file: stereo spatial SFX -> exit 1 with default --fail-on error.
    let bad_sfx = write_bytes(
        &dir.path().join("sfx").join("laser.wav"),
        &pack_wav(
            &make_sine(2205, 44_100, 400.0, 0.5, 0.0, 2),
            44_100,
            16,
            false,
            &[],
            false,
            false,
        ),
    );
    let out_json = Command::new(bin)
        .current_dir(dir.path())
        .args(["--format", "json"])
        .arg(&bad_sfx)
        .output()
        .unwrap();
    assert_eq!(out_json.status.code(), Some(1));
    let json_str = String::from_utf8_lossy(&out_json.stdout);
    assert!(json_str.contains("\"tool\": \"audiogate\""));
    assert!(json_str.contains("\"rule_id\": \"AG103\""));

    let out_sarif = Command::new(bin)
        .current_dir(dir.path())
        .args(["--format", "sarif"])
        .arg(&bad_sfx)
        .output()
        .unwrap();
    assert_eq!(out_sarif.status.code(), Some(1));
    let sarif_str = String::from_utf8_lossy(&out_sarif.stdout);
    assert!(sarif_str.contains("\"version\": \"2.1.0\""));
    assert!(sarif_str.contains("\"ruleId\": \"AG103\""));

    // Corrupt file and missing path -> exit code 2.
    let corrupt = write_bytes(&dir.path().join("corrupt.wav"), b"BAD");
    let out_corrupt = Command::new(bin).arg(&corrupt).output().unwrap();
    assert_eq!(out_corrupt.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out_corrupt.stderr).contains("error:"));

    let out_missing = Command::new(bin)
        .arg(dir.path().join("nope.wav"))
        .output()
        .unwrap();
    assert_eq!(out_missing.status.code(), Some(2));

    // Version flag.
    let out_ver = Command::new(bin).arg("--version").output().unwrap();
    assert_eq!(out_ver.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out_ver.stdout).trim(),
        "audiogate 0.1.0"
    );
}

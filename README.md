# audiogate

Headless WAV, FLAC, and OGG Vorbis audio asset linter and loop integrity CLI for game CI/CD pipelines.

## Why

Audio export mistakes routinely break spatialization, loop continuity, and memory budgets in Unity, Unreal, Godot, FMOD, Wwise, and Roblox builds. `audiogate` is a zero-dependency Rust CLI built on O(1) header-only parsing for FLAC (`STREAMINFO`) and OGG Vorbis (RFC 3533 trailing granule seek), a fused single-pass streaming DSP analyzer for WAV PCM (`O(1)` memory per worker), and scoped multi-core directory scanning.

## Installation

Requires Rust 1.75 or newer:

```bash
cargo install --git https://github.com/barkns/audiogate.git
```

Build from source:

```bash
git clone https://github.com/barkns/audiogate.git
cd audiogate
cargo build --release
```

The release binary is written to `target/release/audiogate` (or `target\release\audiogate.exe` on Windows).

## Usage

```bash
audiogate audio/
audiogate audio/ --preset mobile --fail-on warning
audiogate audio/ --format json
audiogate audio/ --format sarif > audiogate.sarif
```

Captured terminal output from scanning a directory containing clean music, a clipped stereo 3D loop, and a 96 kHz 24-bit SFX file under `--preset mobile`:

```text
$ audiogate audio --preset mobile
audio/sfx/engine_3d_loop.wav (WAV, 48000 Hz, 2 ch, 16-bit)
  ERROR    AG103  Expected mono (1 ch) for 3D spatial SFX path, found 2 channels
  ERROR    AG201  Digital clipping on channel 0: 27 consecutive full-scale samples (peak=1.0000)
  ERROR    AG201  Digital clipping on channel 1: 27 consecutive full-scale samples (peak=1.0000)
  WARNING  AG101  Sample rate 48000 Hz exceeds limit (44100 Hz)
  WARNING  AG204  Loop seam discontinuity on channel 0 [0..4824] (filename): delta=1.0404 (limit: 0.0150)

audio/sfx/footstep_gravel.flac (FLAC, 96000 Hz, 1 ch, 24-bit)
  WARNING  AG101  Sample rate 96000 Hz exceeds limit (44100 Hz)
  WARNING  AG102  Bit depth 24-bit exceeds SFX limit (16-bit)

Checked 3 files: 3 errors, 4 warnings, 0 info
```

### CLI Options

| Flag | Description |
| --- | --- |
| `--preset {default,mobile,spatial-sfx,strict}` | Built-in budget and severity preset |
| `--config PATH` | Explicit path to `audiogate.toml` (auto-loaded from cwd if present) |
| `--format {text,json,sarif}` | Output format (`text` by default) |
| `--fail-on {error,warning}` | Minimum severity returning exit code `1` (`error` by default) |
| `-j`, `--jobs N` | Parallel worker thread count (defaults to available CPU cores) |
| `-q`, `--quiet` | Omit summary line in `text` mode; print nothing when clean |
| `-V`, `--version` | Print version and exit |

### Exit Codes

- `0`: All files parsed and no findings met or exceeded `--fail-on`.
- `1`: One or more findings met or exceeded `--fail-on`.
- `2`: CLI usage error, invalid `audiogate.toml`, missing path, or malformed audio container.

## Presets and Configuration

| Preset | Max Sample Rate | Max Bit Depth | Mono Only | Max Size | Max Duration | Notes |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| `default` | 48,000 Hz | 24-bit (16-bit SFX) | Spatial paths | 10 MiB | 300s | Default severities |
| `mobile` | 44,100 Hz | 16-bit | Spatial paths | 2 MiB | 120s | Tighter silence and loop thresholds |
| `spatial-sfx` | 48,000 Hz | 16-bit | All files | 1 MiB | 15s | Enforces mono across all scanned assets |
| `strict` | 48,000 Hz | 16-bit | Spatial paths | 5 MiB | 180s | Promotes all warnings to errors |

Place an `audiogate.toml` file in your project root (or pass `--config`) to override thresholds or severities:

```toml
preset = "mobile"

[thresholds]
max_sample_rate = 48000
max_bit_depth = 16
max_sfx_bit_depth = 16
require_mono = false
max_file_bytes = 2097152
max_duration_seconds = 120.0
clip_consecutive_samples = 3
max_dc_offset = 0.01
max_leading_silence_ms = 50.0
max_trailing_silence_ms = 150.0
max_loop_seam_delta = 0.015

[rules]
disabled = ["AG203"]

[rules.severity]
AG101 = "error"
AG204 = "error"
```

## Rule Reference

| Rule | Category | Default | Formats | Description |
| --- | --- | --- | --- | --- |
| `AG101` | Format | `warning` | WAV, FLAC, OGG | Sample rate exceeds preset limit or is non-standard |
| `AG102` | Format | `warning` | WAV, FLAC | Bit depth exceeds SFX (16-bit) or general audio limit |
| `AG103` | Format | `error` | WAV, FLAC, OGG | Multi-channel audio on a 3D spatial SFX path or mono-only preset |
| `AG104` | Budget | `warning` | WAV, FLAC, OGG | File byte size or duration exceeds configured limit |
| `AG201` | DSP | `error` | WAV | Consecutive full-scale clipped samples or non-finite IEEE float values |
| `AG202` | DSP | `warning` | WAV | Per-channel DC offset mean exceeds threshold |
| `AG203` | DSP | `warning` | WAV | Leading or trailing dead silence exceeds millisecond budget |
| `AG204` | DSP | `warning` | WAV | Loop seam amplitude discontinuity on `*_loop.wav` or `smpl` loop regions |

## GitHub Actions

```yaml
name: Validate Audio Assets

on: [push, pull_request]

jobs:
  audiogate:
    runs-on: ubuntu-latest
    permissions:
      security-events: write
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - run: cargo install --git https://github.com/barkns/audiogate.git
      - name: Lint audio assets
        run: audiogate audio/ --preset mobile --format sarif > audiogate.sarif
      - name: Upload SARIF report
        if: always()
        uses: github/codeql-action/upload-sarif@v3
        with:
          sarif_file: audiogate.sarif
```

## License

MIT License. See [LICENSE](LICENSE).

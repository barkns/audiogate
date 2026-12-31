# Changelog

All notable changes to this project will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-31

### Added

- Zero-dependency Rust CLI and library (`audiogate`) with no external runtime crates.
- O(1) header-only binary parsers for WAV (`RIFF`/`WAVE`, `fmt `, `WAVE_FORMAT_EXTENSIBLE`, `smpl` loop regions, `data` span), FLAC (`fLaC` + 34-byte `STREAMINFO`), and OGG Vorbis (`OggS` page 0 + RFC 3533 trailing 65,307-byte granule seek).
- Fused single-pass streaming WAV PCM DSP analyzer (`O(1)` memory per worker) supporting 8/16/24-bit PCM and 32-bit IEEE float for clipping (`AG201`), DC offset (`AG202`), leading/trailing silence (`AG203`), and slope-compensated loop seam discontinuities (`AG204`).
- Format and budget validation rules (`AG101`-`AG104`) across WAV, FLAC, and OGG with lock-free parallel directory scanning via `std::thread::scope`.
- Built-in presets (`default`, `mobile`, `spatial-sfx`, `strict`), zero-dependency `audiogate.toml` override parser, and `text`, `json`, and SARIF 2.1.0 reporters.

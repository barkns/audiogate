use std::path::PathBuf;
use std::process::ExitCode;

use audiogate::presets::{load_config, PRESET_NAMES};
use audiogate::reporters::{render_report, OutputFormat};
use audiogate::rules::{validate_paths, Severity};
use audiogate::VERSION;

const HELP_TEXT: &str = "\
Usage: audiogate [OPTIONS] <PATHS>...

Headless WAV/FLAC/OGG audio asset linter and loop integrity CLI.

Arguments:
  <PATHS>...                 One or more .wav/.flac/.ogg files or directories

Options:
  --preset <NAME>            Preset: default, mobile, spatial-sfx, strict
  --config <PATH>            Path to audiogate.toml (auto-detected in cwd if omitted)
  --format <FMT>             Output format: text, json, sarif [default: text]
  --fail-on <LEVEL>          Minimum severity for exit code 1: error, warning [default: error]
  -j, --jobs <N>             Parallel worker threads [default: available CPU cores]
  -q, --quiet                Suppress summary line in text mode; print nothing when clean
  -V, --version              Print version and exit
  -h, --help                 Print this help message and exit";

struct CliArgs {
    paths: Vec<PathBuf>,
    preset: Option<String>,
    config: Option<PathBuf>,
    format: OutputFormat,
    fail_on: Severity,
    jobs: Option<usize>,
    quiet: bool,
}

enum ParseOutcome {
    Run(CliArgs),
    ExitZero(String),
    Error(String),
}

fn parse_args(args: &[String]) -> ParseOutcome {
    let mut paths = Vec::new();
    let mut preset = None;
    let mut config = None;
    let mut format = OutputFormat::Text;
    let mut fail_on = Severity::Error;
    let mut jobs = None;
    let mut quiet = false;

    let mut idx = 0usize;
    let mut literal_only = false;
    while idx < args.len() {
        let arg = &args[idx];
        if literal_only {
            paths.push(PathBuf::from(arg));
            idx += 1;
            continue;
        }
        match arg.as_str() {
            "--" => literal_only = true,
            "-h" | "--help" => return ParseOutcome::ExitZero(HELP_TEXT.to_string()),
            "-V" | "--version" => return ParseOutcome::ExitZero(format!("audiogate {VERSION}")),
            "-q" | "--quiet" => quiet = true,
            "--preset" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return ParseOutcome::Error("--preset requires a value".into());
                };
                if !PRESET_NAMES.contains(&val.as_str()) {
                    return ParseOutcome::Error(format!(
                        "Invalid --preset '{val}' (expected: {})",
                        PRESET_NAMES.join(", ")
                    ));
                }
                preset = Some(val.clone());
            }
            "--config" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return ParseOutcome::Error("--config requires a path".into());
                };
                config = Some(PathBuf::from(val));
            }
            "--format" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return ParseOutcome::Error("--format requires a value".into());
                };
                let Some(parsed) = OutputFormat::from_name(val) else {
                    return ParseOutcome::Error(format!(
                        "Invalid --format '{val}' (expected: text, json, sarif)"
                    ));
                };
                format = parsed;
            }
            "--fail-on" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return ParseOutcome::Error("--fail-on requires a value".into());
                };
                fail_on = match val.as_str() {
                    "error" => Severity::Error,
                    "warning" => Severity::Warning,
                    _ => {
                        return ParseOutcome::Error(format!(
                            "Invalid --fail-on '{val}' (expected: error, warning)"
                        ))
                    }
                };
            }
            "-j" | "--jobs" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return ParseOutcome::Error("--jobs requires a positive integer".into());
                };
                let Ok(n) = val.parse::<usize>() else {
                    return ParseOutcome::Error(format!("Invalid --jobs value '{val}'"));
                };
                if n == 0 {
                    return ParseOutcome::Error("--jobs must be >= 1".into());
                }
                jobs = Some(n);
            }
            other if other.starts_with('-') => {
                return ParseOutcome::Error(format!("Unknown flag '{other}' (try --help)"));
            }
            path => paths.push(PathBuf::from(path)),
        }
        idx += 1;
    }

    if paths.is_empty() {
        return ParseOutcome::Error("At least one file or directory path is required".into());
    }

    ParseOutcome::Run(CliArgs {
        paths,
        preset,
        config,
        format,
        fail_on,
        jobs,
        quiet,
    })
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_args(&raw_args) {
        ParseOutcome::ExitZero(text) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        ParseOutcome::Error(msg) => {
            eprintln!("audiogate: error: {msg}");
            return ExitCode::from(2);
        }
        ParseOutcome::Run(cli) => cli,
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("audiogate: error: failed to determine cwd: {err}");
            return ExitCode::from(2);
        }
    };

    let config = match load_config(parsed.preset.as_deref(), parsed.config.as_deref(), &cwd) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("audiogate: error: {err}");
            return ExitCode::from(2);
        }
    };

    let report = match validate_paths(&parsed.paths, &config, &cwd, parsed.jobs) {
        Ok(rep) => rep,
        Err(err) => {
            eprintln!("audiogate: error: {err}");
            return ExitCode::from(2);
        }
    };

    let rendered = render_report(&report, parsed.format, parsed.quiet);
    if !rendered.is_empty() {
        println!("{rendered}");
    }

    if report.exceeds_threshold(parsed.fail_on) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

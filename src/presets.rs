use std::collections::BTreeMap;
use std::path::Path;

use crate::headers::AudioGateError;
use crate::rules::{is_known_rule, RuleConfig, Severity};

pub const PRESET_NAMES: &[&str] = &["default", "mobile", "spatial-sfx", "strict"];

const STRICT_PROMOTED_RULES: &[&str] = &["AG101", "AG102", "AG104", "AG202", "AG203", "AG204"];

pub fn get_preset(name: &str) -> Result<RuleConfig, AudioGateError> {
    match name {
        "default" => Ok(RuleConfig::default()),
        "mobile" => Ok(RuleConfig {
            preset: "mobile".into(),
            max_sample_rate: 44_100,
            max_bit_depth: 16,
            max_sfx_bit_depth: 16,
            max_file_bytes: 2 * 1024 * 1024,
            max_duration_seconds: 120.0,
            max_leading_silence_ms: 50.0,
            max_trailing_silence_ms: 150.0,
            max_loop_seam_delta: 0.015,
            ..RuleConfig::default()
        }),
        "spatial-sfx" => Ok(RuleConfig {
            preset: "spatial-sfx".into(),
            max_sample_rate: 48_000,
            max_bit_depth: 16,
            max_sfx_bit_depth: 16,
            require_mono: true,
            max_file_bytes: 1024 * 1024,
            max_duration_seconds: 15.0,
            max_leading_silence_ms: 25.0,
            max_trailing_silence_ms: 100.0,
            max_loop_seam_delta: 0.01,
            ..RuleConfig::default()
        }),
        "strict" => {
            let mut overrides = BTreeMap::new();
            for &id in STRICT_PROMOTED_RULES {
                overrides.insert(id.to_string(), Severity::Error);
            }
            Ok(RuleConfig {
                preset: "strict".into(),
                max_sample_rate: 48_000,
                max_bit_depth: 16,
                max_sfx_bit_depth: 16,
                max_file_bytes: 5 * 1024 * 1024,
                max_duration_seconds: 180.0,
                max_leading_silence_ms: 50.0,
                max_trailing_silence_ms: 150.0,
                max_loop_seam_delta: 0.01,
                severity_overrides: overrides,
                ..RuleConfig::default()
            })
        }
        _ => Err(AudioGateError::Config(format!(
            "Unknown preset '{name}' (expected one of: {})",
            PRESET_NAMES.join(", ")
        ))),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<TomlValue>),
    Table(BTreeMap<String, TomlValue>),
}

pub fn load_config(
    preset: Option<&str>,
    config_path: Option<&Path>,
    cwd: &Path,
) -> Result<RuleConfig, AudioGateError> {
    let resolved = match config_path {
        Some(p) => {
            if !p.is_file() {
                return Err(AudioGateError::Config(format!(
                    "Config file not found: {}",
                    p.display()
                )));
            }
            Some(p.to_path_buf())
        }
        None => {
            let candidate = cwd.join("audiogate.toml");
            candidate.is_file().then_some(candidate)
        }
    };

    let root = if let Some(path) = resolved {
        let text = std::fs::read_to_string(&path).map_err(|e| {
            AudioGateError::Config(format!("Failed reading config {}: {e}", path.display()))
        })?;
        let parsed = parse_toml(&text)?;
        for key in parsed.keys() {
            if !matches!(key.as_str(), "preset" | "thresholds" | "rules") {
                return Err(AudioGateError::Config(format!(
                    "Unknown top-level key '{key}' in {}",
                    path.display()
                )));
            }
        }
        Some(parsed)
    } else {
        None
    };

    let file_preset = match root.as_ref().and_then(|m| m.get("preset")) {
        Some(TomlValue::Str(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(AudioGateError::Config(
                "'preset' in audiogate.toml must be a string".into(),
            ))
        }
        None => None,
    };

    let mut cfg = get_preset(preset.or(file_preset).unwrap_or("default"))?;
    if let Some(table) = root {
        apply_overrides(&mut cfg, &table)?;
    }
    Ok(cfg)
}

fn apply_overrides(
    cfg: &mut RuleConfig,
    root: &BTreeMap<String, TomlValue>,
) -> Result<(), AudioGateError> {
    if let Some(val) = root.get("thresholds") {
        let TomlValue::Table(thresholds) = val else {
            return Err(AudioGateError::Config(
                "[thresholds] section must be a table".into(),
            ));
        };
        for (key, v) in thresholds {
            match key.as_str() {
                "max_sample_rate" => cfg.max_sample_rate = expect_u32(key, v, 1)?,
                "max_bit_depth" => cfg.max_bit_depth = expect_u16(key, v, 8)?,
                "max_sfx_bit_depth" => cfg.max_sfx_bit_depth = expect_u16(key, v, 8)?,
                "max_file_bytes" => cfg.max_file_bytes = expect_u64(key, v, 1)?,
                "clip_consecutive_samples" => cfg.clip_consecutive_samples = expect_u32(key, v, 1)?,
                "max_duration_seconds" => cfg.max_duration_seconds = expect_f64(key, v, 0.0)?,
                "clip_threshold" => cfg.clip_threshold = expect_f64(key, v, 0.0)? as f32,
                "max_dc_offset" => cfg.max_dc_offset = expect_f64(key, v, 0.0)?,
                "silence_threshold" => cfg.silence_threshold = expect_f64(key, v, 0.0)? as f32,
                "max_leading_silence_ms" => cfg.max_leading_silence_ms = expect_f64(key, v, 0.0)?,
                "max_trailing_silence_ms" => cfg.max_trailing_silence_ms = expect_f64(key, v, 0.0)?,
                "max_loop_seam_delta" => cfg.max_loop_seam_delta = expect_f64(key, v, 0.0)? as f32,
                "require_mono" => {
                    let TomlValue::Bool(b) = v else {
                        return Err(AudioGateError::Config(
                            "Threshold 'require_mono' must be a boolean".into(),
                        ));
                    };
                    cfg.require_mono = *b;
                }
                _ => {
                    return Err(AudioGateError::Config(format!(
                        "Unknown threshold key '{key}'"
                    )))
                }
            }
        }
    }

    if let Some(val) = root.get("rules") {
        let TomlValue::Table(rules) = val else {
            return Err(AudioGateError::Config(
                "[rules] section must be a table".into(),
            ));
        };
        for (key, v) in rules {
            match key.as_str() {
                "disabled" => {
                    let TomlValue::Array(items) = v else {
                        return Err(AudioGateError::Config(
                            "rules.disabled must be an array of rule ID strings".into(),
                        ));
                    };
                    for item in items {
                        let TomlValue::Str(id) = item else {
                            return Err(AudioGateError::Config(
                                "rules.disabled elements must be strings".into(),
                            ));
                        };
                        if !is_known_rule(id) {
                            return Err(AudioGateError::Config(format!(
                                "Unknown rule ID in rules.disabled: '{id}'"
                            )));
                        }
                        cfg.disabled_rules.insert(id.clone());
                    }
                }
                "severity" => {
                    let TomlValue::Table(sev_map) = v else {
                        return Err(AudioGateError::Config(
                            "[rules.severity] must be a table".into(),
                        ));
                    };
                    for (rule_id, sev_val) in sev_map {
                        if !is_known_rule(rule_id) {
                            return Err(AudioGateError::Config(format!(
                                "Unknown rule ID in [rules.severity]: '{rule_id}'"
                            )));
                        }
                        let TomlValue::Str(raw) = sev_val else {
                            return Err(AudioGateError::Config(format!(
                                "Severity for '{rule_id}' must be a string"
                            )));
                        };
                        let parsed = Severity::from_name(raw).ok_or_else(|| {
                            AudioGateError::Config(format!(
                                "Invalid severity '{raw}' for '{rule_id}' (expected error, warning, or info)"
                            ))
                        })?;
                        cfg.severity_overrides.insert(rule_id.clone(), parsed);
                    }
                }
                _ => {
                    return Err(AudioGateError::Config(format!(
                        "Unknown key '{key}' in [rules]"
                    )))
                }
            }
        }
    }
    Ok(())
}

fn expect_u64(key: &str, v: &TomlValue, min: u64) -> Result<u64, AudioGateError> {
    match v {
        TomlValue::Int(n) if *n >= 0 && (*n as u64) >= min => Ok(*n as u64),
        _ => Err(AudioGateError::Config(format!(
            "Threshold '{key}' must be an integer >= {min}"
        ))),
    }
}

fn expect_u32(key: &str, v: &TomlValue, min: u32) -> Result<u32, AudioGateError> {
    let n = expect_u64(key, v, u64::from(min))?;
    u32::try_from(n).map_err(|_| AudioGateError::Config(format!("Threshold '{key}' out of range")))
}

fn expect_u16(key: &str, v: &TomlValue, min: u16) -> Result<u16, AudioGateError> {
    let n = expect_u64(key, v, u64::from(min))?;
    u16::try_from(n).map_err(|_| AudioGateError::Config(format!("Threshold '{key}' out of range")))
}

fn expect_f64(key: &str, v: &TomlValue, min: f64) -> Result<f64, AudioGateError> {
    let val = match v {
        TomlValue::Float(f) => *f,
        TomlValue::Int(n) => *n as f64,
        _ => {
            return Err(AudioGateError::Config(format!(
                "Threshold '{key}' must be a number >= {min}"
            )))
        }
    };
    if !val.is_finite() || val < min {
        return Err(AudioGateError::Config(format!(
            "Threshold '{key}' must be a finite number >= {min}"
        )));
    }
    Ok(val)
}

/// Zero-dependency TOML subset parser for `audiogate.toml`.
pub fn parse_toml(text: &str) -> Result<BTreeMap<String, TomlValue>, AudioGateError> {
    let mut root = BTreeMap::new();
    let mut section_path: Vec<String> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut idx = 0;

    while idx < lines.len() {
        let mut line = strip_comment(lines[idx]).trim().to_string();
        idx += 1;
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            if !line.ends_with(']') || line.starts_with("[[") {
                return Err(AudioGateError::Config(format!(
                    "Invalid TOML section header: '{line}'"
                )));
            }
            let inner = &line[1..line.len() - 1];
            let segs = split_top_level(inner, '.')?;
            let mut keys = Vec::with_capacity(segs.len());
            for seg in segs {
                keys.push(parse_key(&seg)?);
            }
            ensure_table_path(&mut root, &keys)?;
            section_path = keys;
            continue;
        }

        while bracket_balance(&line) > 0 {
            if idx >= lines.len() {
                return Err(AudioGateError::Config(format!(
                    "Unterminated TOML array: '{line}'"
                )));
            }
            let cont = strip_comment(lines[idx]).trim();
            idx += 1;
            if !cont.is_empty() {
                line.push(' ');
                line.push_str(cont);
            }
        }

        let parts = split_top_level(&line, '=')?;
        if parts.len() != 2 {
            return Err(AudioGateError::Config(format!(
                "Invalid TOML assignment: '{line}'"
            )));
        }
        let key = parse_key(&parts[0])?;
        let val = parse_value(&parts[1])?;
        let target = ensure_table_path(&mut root, &section_path)?;
        if target.contains_key(&key) {
            return Err(AudioGateError::Config(format!(
                "Duplicate TOML key '{key}'"
            )));
        }
        target.insert(key, val);
    }

    Ok(root)
}

fn ensure_table_path<'a>(
    mut current: &'a mut BTreeMap<String, TomlValue>,
    path: &[String],
) -> Result<&'a mut BTreeMap<String, TomlValue>, AudioGateError> {
    for key in path {
        let entry = current
            .entry(key.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        let TomlValue::Table(next) = entry else {
            return Err(AudioGateError::Config(format!(
                "TOML table '{key}' conflicts with scalar value"
            )));
        };
        current = next;
    }
    Ok(current)
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn bracket_balance(line: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '[' {
            depth += 1;
        } else if ch == ']' {
            depth -= 1;
        }
    }
    depth
}

fn split_top_level(text: &str, sep: char) -> Result<Vec<String>, AudioGateError> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut sq = 0i32;
    let mut curly = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (idx, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '[' {
            sq += 1;
        } else if ch == ']' {
            sq -= 1;
        } else if ch == '{' {
            curly += 1;
        } else if ch == '}' {
            curly -= 1;
        } else if ch == sep && sq == 0 && curly == 0 {
            out.push(text[start..idx].to_string());
            start = idx + ch.len_utf8();
        }
    }

    if in_double || in_single || sq != 0 || curly != 0 {
        return Err(AudioGateError::Config(format!(
            "Unterminated TOML literal or container: '{text}'"
        )));
    }
    out.push(text[start..].to_string());
    Ok(out)
}

fn parse_key(raw: &str) -> Result<String, AudioGateError> {
    let k = raw.trim();
    if k.is_empty() {
        return Err(AudioGateError::Config("Empty TOML key".into()));
    }
    if (k.starts_with('"') && k.ends_with('"')) || (k.starts_with('\'') && k.ends_with('\'')) {
        return parse_string(k);
    }
    if !k
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(AudioGateError::Config(format!("Invalid TOML key: '{k}'")));
    }
    Ok(k.to_string())
}

fn parse_string(raw: &str) -> Result<String, AudioGateError> {
    if raw.len() < 2 {
        return Err(AudioGateError::Config(format!(
            "Invalid TOML string: '{raw}'"
        )));
    }
    if raw.starts_with('\'') && raw.ends_with('\'') {
        return Ok(raw[1..raw.len() - 1].to_string());
    }
    if !(raw.starts_with('"') && raw.ends_with('"')) {
        return Err(AudioGateError::Config(format!(
            "Invalid TOML string: '{raw}'"
        )));
    }
    let body = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            _ => {
                return Err(AudioGateError::Config(format!(
                    "Unsupported escape in TOML string: '{raw}'"
                )))
            }
        }
    }
    Ok(out)
}

fn parse_value(raw: &str) -> Result<TomlValue, AudioGateError> {
    let val = raw.trim();
    if val.is_empty() {
        return Err(AudioGateError::Config(
            "Missing value in TOML assignment".into(),
        ));
    }
    if (val.starts_with('"') && val.ends_with('"'))
        || (val.starts_with('\'') && val.ends_with('\''))
    {
        return Ok(TomlValue::Str(parse_string(val)?));
    }
    if val == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if val == "false" {
        return Ok(TomlValue::Bool(false));
    }
    if val.starts_with('[') && val.ends_with(']') {
        let inner = val[1..val.len() - 1].trim();
        if inner.is_empty() {
            return Ok(TomlValue::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for elem in split_top_level(inner, ',')? {
            if !elem.trim().is_empty() {
                items.push(parse_value(&elem)?);
            }
        }
        return Ok(TomlValue::Array(items));
    }
    if val.starts_with('{') && val.ends_with('}') {
        let inner = val[1..val.len() - 1].trim();
        let mut map = BTreeMap::new();
        if !inner.is_empty() {
            for entry in split_top_level(inner, ',')? {
                if entry.trim().is_empty() {
                    continue;
                }
                let eq = split_top_level(&entry, '=')?;
                if eq.len() != 2 {
                    return Err(AudioGateError::Config(format!(
                        "Invalid TOML inline table entry: '{entry}'"
                    )));
                }
                map.insert(parse_key(&eq[0])?, parse_value(&eq[1])?);
            }
        }
        return Ok(TomlValue::Table(map));
    }
    let clean = val.replace('_', "");
    if !clean.contains('.') && !clean.contains('e') && !clean.contains('E') {
        if let Ok(n) = clean.parse::<i64>() {
            return Ok(TomlValue::Int(n));
        }
    }
    if let Ok(f) = clean.parse::<f64>() {
        if f.is_finite() {
            return Ok(TomlValue::Float(f));
        }
    }
    Err(AudioGateError::Config(format!(
        "Unsupported or invalid TOML value: '{val}'"
    )))
}

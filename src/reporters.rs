use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::rules::{DetailValue, Severity, ValidationReport, RULE_REGISTRY};
use crate::VERSION;

pub const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";
pub const SARIF_VERSION: &str = "2.1.0";
const TOOL_INFO_URI: &str = "https://github.com/barkns/audiogate";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
    Sarif,
}

impl OutputFormat {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            "sarif" => Some(Self::Sarif),
            _ => None,
        }
    }
}

fn plural(count: usize, singular: &str) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {singular}s")
    }
}

pub fn format_text(report: &ValidationReport, quiet: bool) -> String {
    let mut out = String::new();
    for result in &report.results {
        if result.findings.is_empty() {
            continue;
        }
        let bit_str = match result.bit_depth {
            Some(bits) => format!(", {bits}-bit"),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "{} ({}, {} Hz, {} ch{bit_str})",
            result.file_path,
            result.format.as_str().to_ascii_uppercase(),
            result.sample_rate,
            result.channels
        );
        for finding in &result.findings {
            let sev = finding.severity.as_str().to_ascii_uppercase();
            let _ = writeln!(out, "  {sev:<7}  {}  {}", finding.rule_id, finding.message);
        }
        out.push('\n');
    }

    if quiet {
        return out.trim_end().to_string();
    }

    let _ = write!(
        out,
        "Checked {}: {}, {}, {} info",
        plural(report.results.len(), "file"),
        plural(report.count_severity(Severity::Error), "error"),
        plural(report.count_severity(Severity::Warning), "warning"),
        report.count_severity(Severity::Info),
    );
    out
}

pub fn format_json(report: &ValidationReport) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("{\n");
    let _ = writeln!(out, "  \"tool\": \"audiogate\",");
    let _ = writeln!(out, "  \"version\": \"{}\",", escape_json(VERSION));
    let _ = writeln!(out, "  \"preset\": \"{}\",", escape_json(&report.preset));
    out.push_str("  \"summary\": {\n");
    let _ = writeln!(out, "    \"files_checked\": {},", report.results.len());
    let _ = writeln!(
        out,
        "    \"files_with_findings\": {},",
        report.files_with_findings()
    );
    let _ = writeln!(
        out,
        "    \"errors\": {},",
        report.count_severity(Severity::Error)
    );
    let _ = writeln!(
        out,
        "    \"warnings\": {},",
        report.count_severity(Severity::Warning)
    );
    let _ = writeln!(
        out,
        "    \"info\": {}",
        report.count_severity(Severity::Info)
    );
    out.push_str("  },\n");
    out.push_str("  \"files\": [");

    for (f_idx, file) in report.results.iter().enumerate() {
        if f_idx == 0 {
            out.push('\n');
        } else {
            out.push_str(",\n");
        }
        out.push_str("    {\n");
        let _ = writeln!(out, "      \"path\": \"{}\",", escape_json(&file.file_path));
        let _ = writeln!(out, "      \"format\": \"{}\",", file.format.as_str());
        out.push_str("      \"metadata\": {\n");
        let _ = writeln!(out, "        \"sample_rate\": {},", file.sample_rate);
        let _ = writeln!(out, "        \"channels\": {},", file.channels);
        if let Some(bits) = file.bit_depth {
            let _ = writeln!(out, "        \"bit_depth\": {bits},");
        }
        if let Some(dur) = file.duration_seconds {
            let _ = writeln!(out, "        \"duration_seconds\": {dur},");
        }
        if let Some(br) = file.nominal_bitrate {
            let _ = writeln!(out, "        \"nominal_bitrate\": {br},");
        }
        let _ = writeln!(out, "        \"file_bytes\": {}", file.file_bytes);
        out.push_str("      },\n");
        out.push_str("      \"findings\": [");
        for (i, finding) in file.findings.iter().enumerate() {
            if i == 0 {
                out.push('\n');
            } else {
                out.push_str(",\n");
            }
            out.push_str("        {\n");
            let _ = writeln!(out, "          \"rule_id\": \"{}\",", finding.rule_id);
            let _ = writeln!(
                out,
                "          \"severity\": \"{}\",",
                finding.severity.as_str()
            );
            if finding.details.is_empty() {
                let _ = writeln!(
                    out,
                    "          \"message\": \"{}\"",
                    escape_json(&finding.message)
                );
            } else {
                let _ = writeln!(
                    out,
                    "          \"message\": \"{}\",",
                    escape_json(&finding.message)
                );
                out.push_str("          \"details\": ");
                write_details_object(&mut out, &finding.details, 10);
                out.push('\n');
            }
            out.push_str("        }");
        }
        if !file.findings.is_empty() {
            out.push_str("\n      ");
        }
        out.push_str("]\n    }");
    }
    if !report.results.is_empty() {
        out.push_str("\n  ");
    }
    out.push_str("]\n}");
    out
}

pub fn format_sarif(report: &ValidationReport) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("{\n");
    let _ = writeln!(out, "  \"$schema\": \"{SARIF_SCHEMA}\",");
    let _ = writeln!(out, "  \"version\": \"{SARIF_VERSION}\",");
    out.push_str("  \"runs\": [\n    {\n      \"tool\": {\n        \"driver\": {\n");
    let _ = writeln!(out, "          \"name\": \"audiogate\",");
    let _ = writeln!(out, "          \"version\": \"{}\",", escape_json(VERSION));
    let _ = writeln!(out, "          \"informationUri\": \"{TOOL_INFO_URI}\",");
    out.push_str("          \"rules\": [\n");
    for (idx, meta) in RULE_REGISTRY.iter().enumerate() {
        if idx > 0 {
            out.push_str(",\n");
        }
        out.push_str("            {\n");
        let _ = writeln!(out, "              \"id\": \"{}\",", meta.rule_id);
        let _ = writeln!(out, "              \"name\": \"{}\",", meta.name);
        let _ = writeln!(
            out,
            "              \"shortDescription\": {{\"text\": \"{}\"}},",
            escape_json(meta.description)
        );
        let _ = writeln!(
            out,
            "              \"defaultConfiguration\": {{\"level\": \"{}\"}},",
            sarif_level(meta.default_severity)
        );
        let _ = writeln!(
            out,
            "              \"properties\": {{\"category\": \"{}\"}}",
            meta.category
        );
        out.push_str("            }");
    }
    out.push_str("\n          ]\n        }\n      },\n      \"results\": [");

    let mut first = true;
    for file in &report.results {
        let uri = percent_encode_uri(&file.file_path);
        for finding in &file.findings {
            if first {
                out.push('\n');
                first = false;
            } else {
                out.push_str(",\n");
            }
            let fp = fnv1a_hex(&format!("{uri}\0{}\0{}", finding.rule_id, finding.message));
            out.push_str("        {\n");
            let _ = writeln!(out, "          \"ruleId\": \"{}\",", finding.rule_id);
            let _ = writeln!(
                out,
                "          \"level\": \"{}\",",
                sarif_level(finding.severity)
            );
            let _ = writeln!(
                out,
                "          \"message\": {{\"text\": \"{}\"}},",
                escape_json(&finding.message)
            );
            out.push_str("          \"locations\": [\n            {\n");
            out.push_str("              \"physicalLocation\": {\n");
            let _ = writeln!(
                out,
                "                \"artifactLocation\": {{\"uri\": \"{}\"}}",
                escape_json(&uri)
            );
            out.push_str("              }\n            }\n          ],\n");
            if finding.details.is_empty() {
                let _ = writeln!(
                    out,
                    "          \"partialFingerprints\": {{\"audiogate/v1\": \"{fp}\"}}"
                );
            } else {
                let _ = writeln!(
                    out,
                    "          \"partialFingerprints\": {{\"audiogate/v1\": \"{fp}\"}},"
                );
                out.push_str("          \"properties\": ");
                write_details_object(&mut out, &finding.details, 10);
                out.push('\n');
            }
            out.push_str("        }");
        }
    }
    if !first {
        out.push_str("\n      ");
    }
    out.push_str("]\n    }\n  ]\n}");
    out
}

pub fn render_report(report: &ValidationReport, format: OutputFormat, quiet: bool) -> String {
    match format {
        OutputFormat::Text => format_text(report, quiet),
        OutputFormat::Json => format_json(report),
        OutputFormat::Sarif => format_sarif(report),
    }
}

fn sarif_level(sev: Severity) -> &'static str {
    match sev {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "note",
    }
}

fn write_details_object(out: &mut String, details: &BTreeMap<String, DetailValue>, indent: usize) {
    out.push_str("{\n");
    let pad = " ".repeat(indent + 2);
    let close_pad = " ".repeat(indent);
    for (i, (k, v)) in details.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        let _ = write!(out, "{pad}\"{}\": ", escape_json(k));
        match v {
            DetailValue::Int(n) => {
                let _ = write!(out, "{n}");
            }
            DetailValue::Uint(n) => {
                let _ = write!(out, "{n}");
            }
            DetailValue::Float(f) if f.is_finite() => {
                let _ = write!(out, "{f}");
            }
            DetailValue::Float(_) => out.push_str("null"),
            DetailValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            DetailValue::Str(s) => {
                let _ = write!(out, "\"{}\"", escape_json(s));
            }
        }
    }
    let _ = write!(out, "\n{close_pad}}}");
}

fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn percent_encode_uri(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut out = String::with_capacity(normalized.len());
    for b in normalized.bytes() {
        let safe =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn fnv1a_hex(data: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

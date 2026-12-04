//! Spectrum editing commands (WM-0603).
//!
//! Validation reuses wm-core's `SpectrumConfig::validate` — the same
//! engine behind `wm validate` — so the desktop report can never drift
//! from the CLI. YAML parse failures are surfaced as a `parse_error`
//! string; field validation only runs on a parseable config (same
//! ordering as `wm validate`).

use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use tauri::{AppHandle, State};
use wm_core::spectrum::{Severity, SpectrumConfig};

use crate::authz::Action;
use crate::users::{self, AuthzState};

/// One explainable validation issue, serialized for the webview.
#[derive(Debug, PartialEq, Serialize)]
pub struct ValidationIssue {
    /// "error" or "warning".
    pub severity: &'static str,
    /// Stable machine-readable code, e.g. `E_ARRIVAL_MISSING`.
    pub code: String,
    /// Field path the issue refers to, e.g. `arrival.ramp.from_per_second`.
    pub field: String,
    pub message: String,
}

/// Result of validating one spectrum document.
#[derive(Debug, PartialEq, Serialize)]
pub struct ValidationReport {
    /// True when the config parsed and no error-severity issue remains.
    pub ok: bool,
    /// YAML parse failure; field validation is skipped when set.
    pub parse_error: Option<String>,
    pub issues: Vec<ValidationIssue>,
}

#[tauri::command]
pub fn validate_spectrum(content: String) -> ValidationReport {
    let cfg: SpectrumConfig = match serde_yaml::from_str(&content) {
        Ok(cfg) => cfg,
        Err(err) => {
            return ValidationReport {
                ok: false,
                parse_error: Some(err.to_string()),
                issues: Vec::new(),
            }
        }
    };
    let issues = cfg
        .validate()
        .into_iter()
        .map(|v| ValidationIssue {
            severity: match v.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            },
            code: v.code.to_string(),
            field: v.field.to_string(),
            message: v.message,
        })
        .collect();
    ValidationReport {
        ok: cfg.is_valid(),
        parse_error: None,
        issues,
    }
}

/// Spectra live in `<app data>/spectra`. Both load and save go through
/// this single chokepoint: an arbitrary path from the webview can never
/// reach users.json, audit.jsonl or any other file in the app data dir.
fn spectrum_root(app: &AppHandle) -> Result<PathBuf, String> {
    let root = users::app_data_dir(app)?.join("spectra");
    std::fs::create_dir_all(&root)
        .map_err(|e| users::internal_error("SPECTRUM_ROOT_UNAVAILABLE", e))?;
    Ok(root)
}

/// Resolve a user-supplied (relative or absolute) spectrum path inside
/// `root`. Canonicalizing the nearest existing ancestor also resolves
/// symlinks, so a link pointing outside the root is rejected. Pure so
/// the security boundary is unit-testable without a Tauri AppHandle.
pub(crate) fn resolve_spectrum_path(root: &Path, supplied: &str) -> Result<PathBuf, String> {
    let invalid = || "SPECTRUM_INVALID_PATH".to_string();
    if supplied.trim().is_empty() || supplied.chars().any(|c| c.is_control()) {
        return Err(invalid());
    }
    let input = Path::new(supplied);
    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        root.join(input)
    };
    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(invalid());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let root_canon = root
        .canonicalize()
        .map_err(|e| users::internal_error("SPECTRUM_ROOT_UNAVAILABLE", e))?;
    let mut probe = normalized.as_path();
    let mut missing = Vec::new();
    while !probe.exists() {
        let name = probe.file_name().ok_or_else(invalid)?;
        missing.push(name.to_os_string());
        probe = probe.parent().ok_or_else(invalid)?;
    }
    let mut resolved = probe
        .canonicalize()
        .map_err(|e| users::internal_error("SPECTRUM_PATH_UNAVAILABLE", e))?;
    for part in missing.iter().rev() {
        resolved.push(part);
    }
    if resolved == root_canon || !resolved.starts_with(&root_canon) {
        return Err(invalid());
    }
    match resolved.extension().and_then(|e| e.to_str()) {
        Some("yaml" | "yml") => Ok(resolved),
        _ => Err(invalid()),
    }
}

#[tauri::command]
pub fn load_spectrum_file(
    app: AppHandle,
    state: State<'_, AuthzState>,
    path: String,
) -> Result<String, String> {
    crate::users::authorize(
        &app,
        &state,
        Action::View,
        &format!("load spectrum {}", display_path(&path)),
    )?;
    let resolved = resolve_spectrum_path(&spectrum_root(&app)?, &path)?;
    std::fs::read_to_string(&resolved).map_err(|e| users::internal_error("SPECTRUM_READ_FAILED", e))
}

/// Saving a spectrum is `edit_config` in the ADR-009 matrix — admin
/// only. The gate lives HERE, on the shell command, because the Rust
/// side is the trust boundary; the UI's disabled buttons are presentation
/// only. The attempt (allowed or denied) is recorded in the audit trail
/// (WM-0608). Reading (load) is open to every logged-in role.
#[tauri::command]
pub fn save_spectrum_file(
    app: AppHandle,
    state: State<'_, AuthzState>,
    path: String,
    content: String,
) -> Result<(), String> {
    crate::users::authorize(
        &app,
        &state,
        Action::EditConfig,
        &format!("save spectrum {}", display_path(&path)),
    )?;
    let resolved = resolve_spectrum_path(&spectrum_root(&app)?, &path)?;
    write_spectrum_file(&resolved, &content)
}

/// Only the file name is kept in the audit trail; a caller-supplied
/// absolute path never becomes a stable audit record.
///
/// Backslashes are normalized first so a Windows-style path is stripped
/// on every host OS, not just on Windows: `Path::file_name` only knows the
/// native separator, so a Linux desktop would otherwise record the whole
/// `C:\Users\...` string as a single component.
fn display_path(path: &str) -> String {
    Path::new(&path.replace('\\', "/"))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<invalid>".to_string())
}

fn write_spectrum_file(path: &Path, content: &str) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}.{}", std::process::id(), seq));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, content).map_err(|e| users::internal_error("SPECTRUM_WRITE_FAILED", e))?;
    std::fs::rename(&tmp, path).map_err(|e| users::internal_error("SPECTRUM_WRITE_FAILED", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE: &str = "arrival:\n  ramp:\n    from_per_second: 1\n    to_per_second: 20\n    duration_secs: 600\nlifetime:\n  distribution: fixed\n  mean_secs: 900\nconcurrency:\n  target: 5000\n  max: 5000\nsaturation_policy: queue\n";

    #[test]
    fn reference_scenario_is_ok_with_the_naive_deviation_warning() {
        let report = validate_spectrum(REFERENCE.into());
        assert!(report.ok);
        assert!(report.parse_error.is_none());
        assert!(report
            .issues
            .iter()
            .any(|i| i.severity == "warning" && i.code == "W_TARGET_NAIVE_LITTLE_DEVIATION"));
    }

    #[test]
    fn missing_arrival_maps_to_error_issue() {
        let report =
            validate_spectrum("lifetime:\n  distribution: fixed\n  mean_secs: 900\n".into());
        assert!(!report.ok);
        assert!(report.issues.iter().any(|i| i.severity == "error"
            && i.code == "E_ARRIVAL_MISSING"
            && i.field == "arrival"));
    }

    #[test]
    fn parse_failure_is_reported_not_panicked() {
        let report = validate_spectrum("arrival: [unclosed".into());
        assert!(!report.ok);
        assert!(report.parse_error.is_some());
        assert!(report.issues.is_empty());
    }

    #[test]
    fn empty_document_reports_missing_fields() {
        let report = validate_spectrum(String::new());
        assert!(!report.ok);
        assert!(report.issues.iter().any(|i| i.code == "E_ARRIVAL_MISSING"));
    }

    #[test]
    fn load_and_save_roundtrip_through_the_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("spectra");
        std::fs::create_dir_all(&root).unwrap();
        let resolved = resolve_spectrum_path(&root, "scenario.yaml").unwrap();

        write_spectrum_file(&resolved, REFERENCE).unwrap();
        assert_eq!(std::fs::read_to_string(&resolved).unwrap(), REFERENCE);
    }

    #[test]
    fn paths_are_confined_to_the_spectra_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("spectra");
        std::fs::create_dir_all(&root).unwrap();
        for escape in [
            "../users.json",
            "../../etc/passwd",
            "sub/../../outside.yaml",
        ] {
            assert_eq!(
                resolve_spectrum_path(&root, escape).unwrap_err(),
                "SPECTRUM_INVALID_PATH"
            );
        }
        assert_eq!(
            resolve_spectrum_path(&root, "notes.txt").unwrap_err(),
            "SPECTRUM_INVALID_PATH"
        );
        assert!(resolve_spectrum_path(&root, "nested/scenario.yml").is_ok());
    }

    #[test]
    fn absolute_paths_outside_the_root_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("spectra");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside.yaml");
        std::fs::write(&outside, REFERENCE).unwrap();
        assert_eq!(
            resolve_spectrum_path(&root, &outside.display().to_string()).unwrap_err(),
            "SPECTRUM_INVALID_PATH"
        );
    }

    #[test]
    fn display_path_does_not_echo_directories() {
        assert_eq!(display_path("C:\\Users\\alice\\.ssh\\id_rsa"), "id_rsa");
        assert_eq!(display_path("/etc/passwd"), "passwd");
    }
}

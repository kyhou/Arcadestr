//! Release update checks: user preferences and the decision whether the
//! published release manifest (`latest.json`, also read by the in-app updater)
//! offers a newer stable version than the running one.
//!
//! The manifest is untrusted network data. Only its version and notes are
//! used here; the release page link is built locally from the validated
//! version, so a tampered manifest can never make the app open another URL.
//! Installing an update additionally requires the updater's signature check.

use serde::{Deserialize, Serialize};

/// Public repository that publishes Arcadestr releases.
pub const RELEASE_REPOSITORY_URL: &str = "https://github.com/kyhou/Arcadestr";
/// Manifest of the latest stable release. GitHub's `latest` alias never
/// points at drafts or pre-releases.
pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/kyhou/Arcadestr/releases/latest/download/latest.json";
/// Largest manifest accepted; the real one is a few kilobytes.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Time between automatic checks while the app keeps running.
pub const CHECK_INTERVAL_SECS: u64 = 12 * 60 * 60;
/// Release notes longer than this are cut; the release page has the rest.
const MAX_NOTES_CHARS: usize = 2_000;

/// What the user chose about update checks. Missing fields take the defaults,
/// so a settings file from an older build still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatePreferences {
    /// Automatic checks are on by default, but only start after the user has
    /// seen the first-run notice (`notice_acknowledged`).
    pub checks_enabled: bool,
    /// The first-run notice about contacting GitHub was answered.
    pub notice_acknowledged: bool,
    /// A version the user chose to skip; never announced again.
    pub skipped_version: Option<String>,
}

impl Default for UpdatePreferences {
    fn default() -> Self {
        Self {
            checks_enabled: true,
            notice_acknowledged: false,
            skipped_version: None,
        }
    }
}

impl UpdatePreferences {
    /// Automatic checks contact GitHub only after the user has answered the
    /// first-run notice and left checks enabled.
    pub fn allows_automatic_checks(&self) -> bool {
        self.notice_acknowledged && self.checks_enabled
    }
}

/// A newer stable release than the running build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableUpdate {
    /// Plain `X.Y.Z`, without a leading `v`.
    pub version: String,
    /// Release notes as plain text, possibly shortened.
    pub notes: String,
    /// The release page, built locally from `version`.
    pub release_url: String,
}

/// How this build can be updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    /// Signed in-app update (Windows installers, macOS app bundle).
    InApp,
    /// Debian package: install the new `.deb` over this one.
    Deb,
    /// RPM package: install the new `.rpm` over this one.
    Rpm,
    /// Anything else (Arch package, development builds): download manually.
    Manual,
}

/// Update state shared between the desktop backend and the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub checks_enabled: bool,
    pub notice_acknowledged: bool,
    pub install_kind: InstallKind,
    pub available: Option<AvailableUpdate>,
}

/// Download progress of an in-app update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInstallProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Frontend event: [`UpdateStatus`] changed (a new release was found).
pub const UPDATE_STATUS_EVENT: &str = "update-status-changed";
/// Frontend event: [`UpdateInstallProgress`] while an update downloads.
pub const UPDATE_PROGRESS_EVENT: &str = "update-install-progress";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateCheckError {
    #[error("the update information is larger than expected")]
    TooLarge,
    #[error("the update information could not be read")]
    Malformed,
    #[error("the update information has an invalid version")]
    InvalidVersion,
    #[error("this build has an invalid version")]
    InvalidCurrentVersion,
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: Option<String>,
}

/// Parses a stable `X.Y.Z` (an optional leading `v` is accepted). Pre-release
/// and build-metadata versions are rejected: releases are always plain.
fn parse_stable(version: &str) -> Option<semver::Version> {
    let version = version.trim();
    let version = version.strip_prefix('v').unwrap_or(version);
    let parsed = semver::Version::parse(version).ok()?;
    (parsed.pre.is_empty() && parsed.build.is_empty()).then_some(parsed)
}

/// The release page for a validated version.
pub fn release_page_url(version: &str) -> String {
    format!("{RELEASE_REPOSITORY_URL}/releases/tag/v{version}")
}

/// Keeps line breaks and tabs, drops other control characters, and caps the
/// length on a character boundary.
fn sanitize_notes(notes: &str) -> String {
    let mut cleaned: String = notes
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .take(MAX_NOTES_CHARS + 1)
        .collect();
    if cleaned.chars().count() > MAX_NOTES_CHARS {
        cleaned = cleaned.chars().take(MAX_NOTES_CHARS).collect();
        cleaned.push('…');
    }
    cleaned.trim().to_string()
}

/// Decides whether `manifest` announces a stable release newer than
/// `current_version` that the user has not skipped. `Ok(None)` means there is
/// nothing to announce, including a manifest for a pre-release.
pub fn evaluate_manifest(
    manifest: &[u8],
    current_version: &str,
    skipped_version: Option<&str>,
) -> Result<Option<AvailableUpdate>, UpdateCheckError> {
    if manifest.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateCheckError::TooLarge);
    }
    let current = parse_stable(current_version).ok_or(UpdateCheckError::InvalidCurrentVersion)?;
    let manifest: Manifest =
        serde_json::from_slice(manifest).map_err(|_| UpdateCheckError::Malformed)?;
    let trimmed = manifest.version.trim();
    let raw = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let latest = match semver::Version::parse(raw) {
        Ok(version) if version.pre.is_empty() && version.build.is_empty() => version,
        // A well-formed pre-release is simply not announced.
        Ok(_) => return Ok(None),
        Err(_) => return Err(UpdateCheckError::InvalidVersion),
    };
    if latest <= current {
        return Ok(None);
    }
    let version = latest.to_string();
    let skipped = skipped_version
        .and_then(parse_stable)
        .is_some_and(|skipped| skipped == latest);
    if skipped {
        return Ok(None);
    }
    Ok(Some(AvailableUpdate {
        release_url: release_page_url(&version),
        notes: sanitize_notes(manifest.notes.as_deref().unwrap_or_default()),
        version,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str) -> Vec<u8> {
        serde_json::json!({
            "version": version,
            "notes": "Fixes",
            "pub_date": "2026-12-01T00:00:00Z",
            "platforms": {}
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn newer_stable_release_is_announced_with_a_local_release_url() {
        let update = evaluate_manifest(&manifest("0.6.0"), "0.5.6", None)
            .expect("valid manifest")
            .expect("newer version");
        assert_eq!(update.version, "0.6.0");
        assert_eq!(update.notes, "Fixes");
        assert_eq!(
            update.release_url,
            "https://github.com/kyhou/Arcadestr/releases/tag/v0.6.0"
        );
    }

    #[test]
    fn leading_v_is_accepted_and_normalized() {
        let update = evaluate_manifest(&manifest("v0.5.7"), "0.5.6", None)
            .expect("valid manifest")
            .expect("newer version");
        assert_eq!(update.version, "0.5.7");
    }

    #[test]
    fn same_or_older_versions_are_not_announced() {
        for version in ["0.5.6", "0.5.5", "0.1.0"] {
            assert_eq!(
                evaluate_manifest(&manifest(version), "0.5.6", None),
                Ok(None),
                "{version}"
            );
        }
    }

    #[test]
    fn versions_compare_numerically_not_lexically() {
        assert!(evaluate_manifest(&manifest("0.10.0"), "0.9.9", None)
            .expect("valid")
            .is_some());
    }

    #[test]
    fn pre_releases_are_ignored() {
        assert_eq!(
            evaluate_manifest(&manifest("0.6.0-beta.1"), "0.5.6", None),
            Ok(None)
        );
        assert_eq!(
            evaluate_manifest(&manifest("0.6.0+build.5"), "0.5.6", None),
            Ok(None)
        );
    }

    #[test]
    fn skipped_version_is_not_announced_but_a_later_one_is() {
        assert_eq!(
            evaluate_manifest(&manifest("0.6.0"), "0.5.6", Some("0.6.0")),
            Ok(None)
        );
        assert!(
            evaluate_manifest(&manifest("0.6.1"), "0.5.6", Some("0.6.0"))
                .expect("valid")
                .is_some()
        );
    }

    #[test]
    fn malformed_manifests_are_rejected() {
        assert_eq!(
            evaluate_manifest(b"not json", "0.5.6", None),
            Err(UpdateCheckError::Malformed)
        );
        assert_eq!(
            evaluate_manifest(br#"{"notes":"no version"}"#, "0.5.6", None),
            Err(UpdateCheckError::Malformed)
        );
        assert_eq!(
            evaluate_manifest(br#"{"version":7}"#, "0.5.6", None),
            Err(UpdateCheckError::Malformed)
        );
        for version in ["", "latest", "1.2", "../../evil", "1.2.3/../../x"] {
            assert_eq!(
                evaluate_manifest(&manifest(version), "0.5.6", None),
                Err(UpdateCheckError::InvalidVersion),
                "{version}"
            );
        }
    }

    #[test]
    fn oversized_manifest_is_rejected_before_parsing() {
        let body = vec![b' '; MAX_MANIFEST_BYTES + 1];
        assert_eq!(
            evaluate_manifest(&body, "0.5.6", None),
            Err(UpdateCheckError::TooLarge)
        );
    }

    #[test]
    fn invalid_running_version_is_an_error() {
        assert_eq!(
            evaluate_manifest(&manifest("0.6.0"), "dev", None),
            Err(UpdateCheckError::InvalidCurrentVersion)
        );
    }

    #[test]
    fn notes_are_stripped_of_control_characters_and_capped() {
        let body = serde_json::json!({
            "version": "0.6.0",
            "notes": format!("line\u{1b}[31m one\nline two\u{0}{}", "x".repeat(5_000)),
        })
        .to_string();
        let update = evaluate_manifest(body.as_bytes(), "0.5.6", None)
            .expect("valid")
            .expect("newer");
        assert!(update.notes.starts_with("line[31m one\nline two"));
        assert!(!update.notes.chars().any(|c| c == '\u{1b}' || c == '\u{0}'));
        assert_eq!(update.notes.chars().count(), MAX_NOTES_CHARS + 1);
        assert!(update.notes.ends_with('…'));
    }

    #[test]
    fn missing_notes_are_empty() {
        let update = evaluate_manifest(br#"{"version":"0.6.0"}"#, "0.5.6", None)
            .expect("valid")
            .expect("newer");
        assert_eq!(update.notes, "");
    }

    #[test]
    fn preferences_default_to_enabled_but_wait_for_the_notice() {
        let preferences = UpdatePreferences::default();
        assert!(preferences.checks_enabled);
        assert!(!preferences.allows_automatic_checks());
        let acknowledged = UpdatePreferences {
            notice_acknowledged: true,
            ..preferences.clone()
        };
        assert!(acknowledged.allows_automatic_checks());
        let disabled = UpdatePreferences {
            checks_enabled: false,
            ..acknowledged
        };
        assert!(!disabled.allows_automatic_checks());
    }

    #[test]
    fn preferences_load_from_partial_files() {
        let preferences: UpdatePreferences =
            serde_json::from_str(r#"{"notice_acknowledged":true}"#).expect("partial file");
        assert!(preferences.checks_enabled);
        assert!(preferences.allows_automatic_checks());
        assert_eq!(preferences.skipped_version, None);
    }
}

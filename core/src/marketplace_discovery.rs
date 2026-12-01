//! Eligibility for the default ADP storefront, not authorization to download or play.

use crate::canonical_hex::is_canonical_sha256;
use serde::{Deserialize, Serialize};

/// Display projection of one valid listing artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListingArtifactSummary {
    pub id: String,
    /// Canonical lowercase SHA-256 of the archive.
    pub digest: String,
    /// Package format token exactly as signed.
    pub format: String,
    /// Recognized targets in canonical `<os>-<arch>` spelling.
    pub targets: Vec<String>,
}

impl ListingArtifactSummary {
    /// Projects a listing's artifacts; an invalid artifact set projects to none.
    pub fn from_tags<'a>(tags: impl IntoIterator<Item = &'a [String]>) -> Vec<Self> {
        crate::distribution::ListingArtifacts::parse(tags)
            .map(|artifacts| {
                artifacts
                    .artifacts
                    .into_iter()
                    .map(|artifact| Self {
                        id: artifact.id.as_str().to_owned(),
                        digest: artifact.digest.as_str().to_owned(),
                        format: artifact.raw_format,
                        targets: artifact
                            .targets
                            .iter()
                            .map(crate::distribution::canonical_target)
                            .collect(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Valid artifacts projected into a listing's `("artifact", json)` specs.
pub fn artifacts_from_specs(specs: &[(String, String)]) -> Vec<ListingArtifactSummary> {
    specs
        .iter()
        .filter(|(key, _)| key == "artifact")
        .filter_map(|(_, value)| serde_json::from_str::<ListingArtifactSummary>(value).ok())
        .filter(|artifact| is_canonical_sha256(&artifact.digest))
        .collect()
}

/// Check the distribution metadata projected from a NIP-99 listing.
/// This is deliberately offline and independent of launch and acquisition policy.
pub fn has_adp_distribution_metadata(specs: &[(String, String)]) -> bool {
    !artifacts_from_specs(specs).is_empty()
        && specs
            .iter()
            .any(|(key, value)| key == "server" && is_distribution_url(value))
}

fn is_distribution_url(value: &str) -> bool {
    let Some((scheme, authority)) = value.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https")
        && !authority.is_empty()
        && !authority.starts_with(['/', '\\'])
        && url::Url::parse(value).is_ok_and(|url| {
            url.has_host() && url.username().is_empty() && url.password().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(digest: &str) -> (String, String) {
        (
            "artifact".into(),
            serde_json::json!({
                "id": "linux",
                "digest": digest,
                "format": "zip",
                "targets": ["linux-x86_64"],
            })
            .to_string(),
        )
    }

    #[test]
    fn storefront_requires_a_canonical_artifact_and_at_least_one_distribution_url() {
        let artifact_spec = artifact(&"ab".repeat(32));
        let server = ("server".into(), "https://independent.example/adp".into());
        assert!(has_adp_distribution_metadata(&[
            artifact_spec.clone(),
            server.clone()
        ]));
        assert!(!has_adp_distribution_metadata(&[]));
        assert!(!has_adp_distribution_metadata(std::slice::from_ref(
            &artifact_spec
        )));
        assert!(!has_adp_distribution_metadata(std::slice::from_ref(
            &server
        )));
        assert!(!has_adp_distribution_metadata(&[
            artifact(&"AB".repeat(32)),
            server.clone(),
        ]));
        assert!(!has_adp_distribution_metadata(&[
            ("file_hash".into(), "ab".repeat(32)),
            server.clone(),
        ]));
        assert!(!has_adp_distribution_metadata(&[
            ("artifact".into(), "not json".into()),
            server.clone(),
        ]));
        for invalid in ["not a URL", "ftp://example.com", "https:///example.com"] {
            let bad_server = ("server".into(), invalid.into());
            assert!(!has_adp_distribution_metadata(&[
                artifact_spec.clone(),
                bad_server.clone()
            ]));
            assert!(has_adp_distribution_metadata(&[
                artifact_spec.clone(),
                bad_server,
                server.clone()
            ]));
        }
    }
}

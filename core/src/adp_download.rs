//! Authorized, artifact-pinned failover over the existing ADP/HTTP verifier.
use crate::{
    adp_client::{AdpClient, AdpClientError, DownloadAuth, RetainedDownloadOutcome},
    distribution::{PackageFormat, Sha256Digest},
    http_client::{HttpClient, HttpClientError},
    package_extraction::{ExtractionError, VerifiedPackage},
    signers::NostrSigner,
};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    sync::Arc,
};

/// Who is downloading. `Anonymous` is used only when no account is signed in
/// and the current signed listing grants public or active timed access.
#[derive(Clone, Copy)]
pub enum DownloadIdentity<'a> {
    Account {
        buyer: &'a str,
        signer: &'a dyn NostrSigner,
    },
    Anonymous,
}

/// How one download attempt authenticates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateAuth {
    /// A buyer-scoped download token issued by this exact server.
    Token(String),
    /// No credentials: the current listing's public or active timed-access
    /// policy authorizes the request (ADP-01 §Anonymous Public or Timed
    /// Download Flow). Never touches the signer.
    Anonymous,
    /// NIP-98 proof of a durable credential, signed by the active account.
    Nip98,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadCandidate {
    pub server_url: String,
    pub auth: CandidateAuth,
}

/// Preserve established preference: valid tokens in signed server order, then
/// anonymous policy access on every signed server, then NIP-98 for a durable
/// credential. Tokens never move between servers.
///
/// Policy access needs no signature, so a slow or unreachable remote signer
/// cannot block a public or active timed-access download. NIP-98 remains the
/// fallback for durable credentials, which do not depend on the policy.
pub fn download_candidates(
    servers: &[String],
    tokens: &[(String, String)],
    policy_allows_anonymous: bool,
    nip98_eligible: bool,
) -> Vec<DownloadCandidate> {
    let mut tokened = std::collections::HashSet::new();
    let mut result = Vec::new();
    for server in servers {
        if let Some((_, token)) = tokens
            .iter()
            .find(|(s, _)| s.trim_end_matches('/') == server.trim_end_matches('/'))
        {
            if tokened.insert(server.trim_end_matches('/').to_string()) {
                result.push(DownloadCandidate {
                    server_url: server.clone(),
                    auth: CandidateAuth::Token(token.clone()),
                });
            }
        }
    }
    for (enabled, auth) in [
        (policy_allows_anonymous, CandidateAuth::Anonymous),
        (nip98_eligible, CandidateAuth::Nip98),
    ] {
        if !enabled {
            continue;
        }
        let mut selected = tokened.clone();
        for server in servers {
            if selected.insert(server.trim_end_matches('/').to_string()) {
                result.push(DownloadCandidate {
                    server_url: server.clone(),
                    auth: auth.clone(),
                });
            }
        }
    }
    result
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadFailure {
    #[error(transparent)]
    Adp(#[from] AdpClientError),
    #[error(transparent)]
    Package(#[from] ExtractionError),
}
pub struct VerifiedDownload {
    pub download: RetainedDownloadOutcome,
    pub package: VerifiedPackage,
}

fn retryable(error: &AdpClientError, auth: &CandidateAuth) -> bool {
    match error {
        // Policy may have ended between the local check and the server's
        // evaluation; a durable credential can still authorize via NIP-98.
        AdpClientError::DownloadProtocol(message)
            if *auth == CandidateAuth::Anonymous && message.starts_with("HTTP status 401") =>
        {
            true
        }
        AdpClientError::DownloadUnavailable(_) => true,
        AdpClientError::Http(HttpClientError::Request(_)) => true,
        AdpClientError::DownloadProtocol(message) => [
            "HTTP status 404",
            "HTTP status 408",
            "HTTP status 429",
            "HTTP status 500",
            "HTTP status 502",
            "HTTP status 504",
        ]
        .iter()
        .any(|s| message.starts_with(s)),
        _ => false,
    }
}
fn safe_error(error: AdpClientError) -> AdpClientError {
    match error {
        AdpClientError::DownloadOwnership(_) => AdpClientError::DownloadOwnership(
            "Ownership check failed; download stopped without trying other credentials".into(),
        ),
        AdpClientError::DownloadDistribution(_) => AdpClientError::DownloadDistribution(
            "Server distribution authorization failed; refresh the signed listing before retrying"
                .into(),
        ),
        AdpClientError::Http(HttpClientError::InsufficientStorage(message)) => {
            AdpClientError::Http(HttpClientError::InsufficientStorage(message))
        }
        AdpClientError::Http(HttpClientError::FilesystemFileSizeLimit(message)) => {
            AdpClientError::Http(HttpClientError::FilesystemFileSizeLimit(message))
        }
        AdpClientError::Http(HttpClientError::DownloadIo(_)) => AdpClientError::Http(
            HttpClientError::DownloadIo("could not write the private download candidate".into()),
        ),
        AdpClientError::Http(HttpClientError::Status(413))
        | AdpClientError::Http(HttpClientError::StatusWithBody { status: 413, .. }) => {
            AdpClientError::Http(HttpClientError::Status(413))
        }
        // A dropped, truncated or refused transfer is a transport failure, not
        // missing authorization evidence. Keep it distinct, without details.
        AdpClientError::Http(HttpClientError::Request(_)) => {
            AdpClientError::Http(HttpClientError::Request(
                "download transfer failed or the source was unreachable; details omitted".into(),
            ))
        }
        AdpClientError::DownloadProtocol(message) if message.starts_with("HTTP status 401") => {
            AdpClientError::DownloadProtocol(
                "HTTP status 401: download authentication rejected".into(),
            )
        }
        // Keep only the status code; response bodies are omitted.
        AdpClientError::DownloadProtocol(message) => match http_status_prefix(&message) {
            Some(status) => AdpClientError::DownloadProtocol(format!(
                "HTTP status {status}; response body omitted"
            )),
            None => AdpClientError::DownloadProtocol(
                "invalid download response; details omitted".into(),
            ),
        },
        AdpClientError::DownloadUnavailable(_) => AdpClientError::DownloadUnavailable(
            "server could not confirm current listing or ownership evidence; details omitted"
                .into(),
        ),
        // The local signer failed before any request was sent. This is not a
        // server authorization decision; keep it distinct without details.
        AdpClientError::Auth(_) => AdpClientError::DownloadSigner(
            "the active signer did not produce a download authentication proof".into(),
        ),
        AdpClientError::Http(HttpClientError::RedirectBlocked(status)) => {
            AdpClientError::Http(HttpClientError::RedirectBlocked(status))
        }
        _ => AdpClientError::DownloadUnavailable(
            "Authorized download source unavailable; credentials and response bodies omitted"
                .into(),
        ),
    }
}

/// `"HTTP status 404: body"` -> `Some(404)`.
fn http_status_prefix(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("HTTP status ")?;
    let digits = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|digits| digits.len() == 3)?;
    digits.parse().ok()
}

/// Each attempt starts at byte zero on the same private capability-owned file.
/// Every server is asked for the same artifact, selected by `digest`, and
/// verification pins that digest/format. No redirects, permission downgrades
/// or alternative-artifact selection are introduced.
pub async fn download_verified(
    http: Arc<dyn HttpClient>,
    coordinate: &str,
    identity: DownloadIdentity<'_>,
    candidates: Vec<DownloadCandidate>,
    mut file: File,
    digest: Sha256Digest,
    format: PackageFormat,
    mut preflight: impl FnMut(Option<u64>) -> Result<(), HttpClientError> + Send,
    mut progress: impl FnMut(u64, Option<u64>) + Send,
    mut verifying: impl FnMut(u64) + Send,
) -> Result<VerifiedDownload, DownloadFailure> {
    let mut last = DownloadFailure::Adp(AdpClientError::DownloadUnavailable(
        "No eligible authorized download source".into(),
    ));
    for candidate in candidates {
        let auth = match (candidate.auth.clone(), identity) {
            (CandidateAuth::Token(token), _) => DownloadAuth::Token(token),
            (CandidateAuth::Anonymous, _) => DownloadAuth::Anonymous,
            (CandidateAuth::Nip98, DownloadIdentity::Account { signer, .. }) => {
                DownloadAuth::Nip98 { signer }
            }
            // NIP-98 needs an account; never downgrade it to anonymous.
            (CandidateAuth::Nip98, DownloadIdentity::Anonymous) => continue,
        };
        // Buyer-scoped credentials are only presented for the account they
        // were issued to. Anonymous policy access involves no account.
        if let (false, DownloadIdentity::Account { buyer, signer }) =
            (candidate.auth == CandidateAuth::Anonymous, identity)
        {
            if signer
                .get_public_key()
                .await
                .map_err(|_| {
                    AdpClientError::DownloadSigner("Active download signer unavailable".into())
                })?
                .to_hex()
                != buyer
            {
                return Err(AdpClientError::DownloadProtocol(
                    "Active download account changed".into(),
                )
                .into());
            }
        }
        file.set_len(0)
            .and_then(|_| file.seek(SeekFrom::Start(0)))
            .map_err(|_| {
                AdpClientError::DownloadProtocol(
                    "Private download candidate could not be reset".into(),
                )
            })?;
        progress(0, None);
        let result = AdpClient::new(candidate.server_url, http.clone())
            .download_retained_to_open_file_with_preflight(
                coordinate,
                &digest,
                auth,
                file.try_clone().map_err(|_| {
                    AdpClientError::DownloadProtocol("Private download handle unavailable".into())
                })?,
                &mut preflight,
                &mut progress,
            )
            .await;
        let download = match result {
            Ok(download) => download,
            Err(error) => {
                let retry = retryable(&error, &candidate.auth);
                last = DownloadFailure::Adp(safe_error(error));
                if retry {
                    continue;
                } else {
                    return Err(last);
                }
            }
        };
        verifying(download.bytes_written);
        let handle = download.file.clone();
        let expected = digest.clone();
        let package_format = format.clone();
        let verified = tokio::task::spawn_blocking(move || {
            VerifiedPackage::verify(handle, expected, package_format)
        })
        .await
        .map_err(|_| AdpClientError::DownloadProtocol("Package verification task failed".into()))?;
        match verified {
            Ok(package) => return Ok(VerifiedDownload { download, package }),
            Err(error @ ExtractionError::DigestMismatch { .. }) => {
                last = DownloadFailure::Package(error)
            }
            Err(error) => return Err(DownloadFailure::Package(error)),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidates_preserve_signed_order_tokens_and_local_eligibility() {
        let servers = vec![
            "https://one.example".into(),
            "https://two.example/".into(),
            "https://three.example".into(),
            "https://two.example".into(),
        ];
        let tokens = vec![
            ("https://unauthorized.example".into(), "never-send".into()),
            ("https://two.example/".into(), "two-only".into()),
        ];
        let candidates = download_candidates(&servers, &tokens, false, true);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.server_url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://two.example/",
                "https://one.example",
                "https://three.example"
            ]
        );
        assert_eq!(candidates[0].auth, CandidateAuth::Token("two-only".into()));
        assert!(candidates[1..]
            .iter()
            .all(|c| c.auth == CandidateAuth::Nip98));
        assert_eq!(
            download_candidates(&servers, &tokens, false, false).len(),
            1
        );
        assert!(download_candidates(&servers, &[], false, false).is_empty());
    }

    #[test]
    fn policy_access_is_tried_anonymously_before_any_signature() {
        let servers = vec!["https://one.example".into(), "https://two.example".into()];
        let tokens = vec![("https://two.example".into(), "two-only".into())];
        let candidates = download_candidates(&servers, &tokens, true, true);
        assert_eq!(
            candidates
                .iter()
                .map(|c| (c.server_url.as_str(), c.auth.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "https://two.example",
                    CandidateAuth::Token("two-only".into())
                ),
                ("https://one.example", CandidateAuth::Anonymous),
                ("https://one.example", CandidateAuth::Nip98),
            ]
        );
        // Without a durable credential, policy access never needs a signer.
        assert!(download_candidates(&servers, &[], true, false)
            .iter()
            .all(|c| c.auth == CandidateAuth::Anonymous));
    }

    #[test]
    fn only_anonymous_401_falls_back_to_other_credentials() {
        let rejected = AdpClientError::DownloadProtocol("HTTP status 401: no".into());
        assert!(retryable(&rejected, &CandidateAuth::Anonymous));
        assert!(!retryable(&rejected, &CandidateAuth::Nip98));
        assert!(!retryable(&rejected, &CandidateAuth::Token("t".into())));
    }

    #[test]
    fn sanitized_errors_keep_their_category_without_bodies() {
        let not_found = safe_error(AdpClientError::DownloadProtocol(
            "HTTP status 404: secret body token=abc".into(),
        ));
        let AdpClientError::DownloadProtocol(message) = &not_found else {
            panic!("status must stay a protocol error: {not_found:?}");
        };
        assert!(message.starts_with("HTTP status 404"));
        assert!(!message.contains("secret") && !message.contains("abc"));

        let signer = safe_error(AdpClientError::Auth(
            crate::nip98_client::Nip98ClientError::Signer(
                crate::signers::SignerError::SigningFailed("bunker timeout".into()),
            ),
        ));
        assert!(
            matches!(signer, AdpClientError::DownloadSigner(_)),
            "a local signer failure is not server authorization: {signer:?}"
        );

        let redirect = safe_error(AdpClientError::Http(HttpClientError::RedirectBlocked(
            "302 Found".into(),
        )));
        assert!(matches!(
            redirect,
            AdpClientError::Http(HttpClientError::RedirectBlocked(_))
        ));
    }

    #[test]
    fn http_status_prefix_requires_three_digits() {
        assert_eq!(http_status_prefix("HTTP status 404: x"), Some(404));
        assert_eq!(http_status_prefix("HTTP status 500"), Some(500));
        assert_eq!(http_status_prefix("HTTP status 40"), None);
        assert_eq!(http_status_prefix("status 404"), None);
    }
    #[test]
    fn transport_failures_stay_transport_errors_without_details() {
        let error = safe_error(AdpClientError::Http(HttpClientError::Request(
            "connection reset reading body from http://10.0.0.1/?token=secret".into(),
        )));
        let AdpClientError::Http(HttpClientError::Request(message)) = &error else {
            panic!("transport failure must not become authorization evidence: {error:?}");
        };
        assert!(!message.contains("secret") && !message.contains("10.0.0.1"));
        assert!(!message.contains("auth"));
        // Server-reported evidence unavailability keeps its own classification.
        assert!(matches!(
            safe_error(AdpClientError::DownloadUnavailable("lookup".into())),
            AdpClientError::DownloadUnavailable(_)
        ));
    }
    #[test]
    fn entitlement_auth_and_local_failures_are_never_retryable() {
        for error in [
            AdpClientError::DownloadOwnership("denied".into()),
            AdpClientError::DownloadDistribution("denied".into()),
            AdpClientError::DownloadProtocol("HTTP status 401".into()),
            AdpClientError::Http(HttpClientError::InsufficientStorage("full".into())),
            AdpClientError::DownloadSigner("timeout".into()),
        ] {
            assert!(!retryable(&error, &CandidateAuth::Nip98));
        }
    }
}
